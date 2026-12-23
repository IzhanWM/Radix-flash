import Darwin
import Foundation
import OSLog

/// Scans with the Rust engine (`crates/radix-ffi`), a library in the app's
/// Frameworks folder. A build without it, such as `swift test`, scans with the
/// Swift engine, so the rest of the app never needs to know which one ran.
nonisolated final class RustScanEngine: @unchecked Sendable {
    /// Must match `ABI_VERSION` in `crates/radix-ffi/src/lib.rs`.
    private static let abiVersion: UInt32 = 3
    private static let libraryName = "libradix_engine.dylib"
    private static let logger = Logger(subsystem: "com.colinkim.Radix", category: "RustScanEngine")

    static let shared: RustScanEngine? = load()

    private typealias EventCallback = @convention(c) (
        UnsafeMutableRawPointer?, UInt32, UnsafePointer<UInt8>?, Int
    ) -> Void
    private typealias VersionFunction = @convention(c) () -> UInt32
    private typealias NewCancellationFunction = @convention(c) () -> UnsafeMutableRawPointer?
    private typealias CancellationFunction = @convention(c) (UnsafeMutableRawPointer?) -> Void
    private typealias ScanFunction = @convention(c) (
        UnsafeRawPointer?, UnsafePointer<UInt8>?, Int, UnsafeMutableRawPointer?, UnsafeMutableRawPointer?,
        EventCallback
    ) -> Int32
    private typealias RescanFunction = @convention(c) (
        UnsafeRawPointer?, UnsafeRawPointer?, UnsafePointer<UInt8>?, Int, UnsafeMutableRawPointer?,
        UnsafeMutableRawPointer?, EventCallback
    ) -> Int32

    // The library is never unloaded, so these stay valid. They hold no state.
    private let newCancellation: NewCancellationFunction
    private let cancelCancellation: CancellationFunction
    private let freeCancellation: CancellationFunction
    private let runScan: ScanFunction
    private let runRescan: RescanFunction
    private let treeFunctions: RustTree.Functions

    private init?(library: UnsafeMutableRawPointer) {
        guard let version = dlsym(library, "radix_engine_abi_version"),
              unsafeBitCast(version, to: VersionFunction.self)() == Self.abiVersion,
              let newCancellation = dlsym(library, "radix_engine_cancellation_new"),
              let cancelCancellation = dlsym(library, "radix_engine_cancellation_cancel"),
              let freeCancellation = dlsym(library, "radix_engine_cancellation_free"),
              let runScan = dlsym(library, "radix_engine_scan"),
              let runRescan = dlsym(library, "radix_engine_rescan"),
              let treeFunctions = RustTree.Functions(library: library) else { return nil }
        self.newCancellation = unsafeBitCast(newCancellation, to: NewCancellationFunction.self)
        self.cancelCancellation = unsafeBitCast(cancelCancellation, to: CancellationFunction.self)
        self.freeCancellation = unsafeBitCast(freeCancellation, to: CancellationFunction.self)
        self.runScan = unsafeBitCast(runScan, to: ScanFunction.self)
        self.runRescan = unsafeBitCast(runRescan, to: RescanFunction.self)
        self.treeFunctions = treeFunctions
    }

    private static func load() -> RustScanEngine? {
        var path = Bundle.main.privateFrameworksURL?.appending(path: libraryName).path
        // `cargo xtask compare` defines the flag to test optimized builds.
        #if DEBUG || RADIX_ENGINE_TESTING
        let environment = ProcessInfo.processInfo.environment
        if environment["RADIX_ENGINE"] == "swift" { return nil }
        path = environment["RADIX_ENGINE_LIBRARY"] ?? path
        #endif
        guard let path, FileManager.default.fileExists(atPath: path) else {
            logger.info("Scanning with the Swift engine: no Rust engine in this build.")
            return nil
        }
        guard let library = dlopen(path, RTLD_NOW | RTLD_LOCAL) else {
            let reason = dlerror().map { String(cString: $0) } ?? "unknown error"
            logger.error("The Rust engine did not load: \(reason, privacy: .public)")
            return nil
        }
        guard let engine = RustScanEngine(library: library) else {
            logger.error("The Rust engine has a different interface version.")
            return nil
        }
        logger.info("Scanning with the Rust engine.")
        return engine
    }

    /// Whether folders can stay as they were expanded: only Rust's own trees
    /// tell it which ones those are.
    static func supports(_ materialization: ScanDirectoryMaterialization) -> Bool {
        if case .preserving(let baseline) = materialization { return baseline.treeStore.rustTree != nil }
        return true
    }

    func scan(
        target: ScanTarget,
        options: ScanOptions,
        preservingBehaviorOf scanTarget: ScanTarget,
        materialization: ScanDirectoryMaterialization = .automatic
    ) -> AsyncThrowingStream<ScanProgressEvent, Error> {
        AsyncThrowingStream { continuation in
            let cancellation = Cancellation(engine: self)
            continuation.onTermination = { @Sendable _ in cancellation.cancel() }
            startThread { [self] in
                run(
                    target: target,
                    options: options,
                    scanTarget: scanTarget,
                    materialization: materialization,
                    cancellation: cancellation,
                    continuation: continuation
                )
            }
        }
    }

    /// Calls into the engine block until it is done, which must not take up one
    /// of the few threads that Swift tasks share.
    private func startThread(_ body: @escaping @Sendable () -> Void) {
        let thread = Thread(block: body)
        thread.name = "Radix Rust scan"
        thread.qualityOfService = .userInitiated
        thread.stackSize = 8 * 1_024 * 1_024
        thread.start()
    }

    private func run(
        target: ScanTarget,
        options: ScanOptions,
        scanTarget: ScanTarget,
        materialization: ScanDirectoryMaterialization,
        cancellation: Cancellation,
        continuation: AsyncThrowingStream<ScanProgressEvent, Error>.Continuation
    ) {
        var expandsFully = false
        var baseline: ScanSnapshot?
        switch materialization {
        case .automatic: break
        case .expandFully: expandsFully = true
        case .preserving(let snapshot): baseline = snapshot
        }
        let request: Data
        do {
            request = try JSONEncoder().encode(RustMessage.ScanRequest(
                target: .init(target),
                scanTarget: .init(scanTarget),
                options: options,
                expandsFully: expandsFully,
                expandedDirectories: baseline.map(RustMessage.expandedDirectories(of:)) ?? [:]
            ))
        } catch {
            continuation.finish(throwing: error)
            return
        }

        let receiver = RustScanReceiver(
            target: target, options: options, treeFunctions: treeFunctions, continuation: continuation
        )
        let tree = baseline?.treeStore.rustTree
        let status = withExtendedLifetime((receiver, tree, cancellation)) {
            request.withUnsafeBytes { bytes in
                runScan(
                    tree?.address,
                    bytes.bindMemory(to: UInt8.self).baseAddress,
                    bytes.count,
                    cancellation.handle,
                    Unmanaged<RustEventReceiver>.passUnretained(receiver).toOpaque(),
                    receiveRustEvent
                )
            }
        }
        receiver.finish(status: status)
    }

    /// Updates `tree`, which `baseline` holds. `contents` is the new tree of the
    /// folder to replace, if that is the update. `nil` when there is no such folder.
    func rescan(
        _ baseline: ScanSnapshot,
        tree: RustTree,
        contents: RustTree? = nil,
        options: ScanOptions,
        update: RustMessage.Update,
        reportProgress: @escaping @Sendable (IncrementalRescan.Progress) -> Void = { _ in }
    ) async throws -> IncrementalRescan.Outcome? {
        let request = try JSONEncoder().encode(RustMessage.RescanRequest(
            target: .init(baseline.target),
            options: options,
            warnings: baseline.scanWarnings.map(RustMessage.Warning.init),
            expandedDirectories: RustMessage.expandedDirectories(of: baseline),
            update: update
        ))
        let target = baseline.target
        let cancellation = Cancellation(engine: self)
        return try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                startThread { [self] in
                    let receiver = RustRescanReceiver(
                        target: target, treeFunctions: treeFunctions, reportProgress: reportProgress
                    )
                    let status = withExtendedLifetime((receiver, tree, contents, cancellation)) {
                        request.withUnsafeBytes { bytes in
                            runRescan(
                                tree.address,
                                contents?.address,
                                bytes.bindMemory(to: UInt8.self).baseAddress,
                                bytes.count,
                                cancellation.handle,
                                Unmanaged<RustEventReceiver>.passUnretained(receiver).toOpaque(),
                                receiveRustEvent
                            )
                        }
                    }
                    continuation.resume(with: Result { try receiver.outcome(status: status) })
                }
            }
        } onCancel: {
            cancellation.cancel()
        }
    }

    /// Stops the engine. Any thread may cancel.
    private nonisolated final class Cancellation: @unchecked Sendable {
        fileprivate let handle: UnsafeMutableRawPointer?
        private let engine: RustScanEngine

        init(engine: RustScanEngine) {
            self.engine = engine
            handle = engine.newCancellation()
        }

        deinit { engine.freeCancellation(handle) }

        func cancel() {
            engine.cancelCancellation(handle)
        }
    }
}

private nonisolated func receiveRustEvent(
    context: UnsafeMutableRawPointer?, kind: UInt32, bytes: UnsafePointer<UInt8>?, count: Int
) {
    guard let context else { return }
    Unmanaged<RustEventReceiver>.fromOpaque(context).takeUnretainedValue()
        .receive(kind: kind, bytes: UnsafeRawBufferPointer(start: bytes, count: count))
}

/// Turns the engine's events into the app's. Only the calling thread uses it.
private nonisolated class RustEventReceiver {
    /// `EventKind` in `crates/radix-ffi/src/lib.rs`.
    nonisolated enum Kind: UInt32 {
        case progress = 1, warning, tree, finished, failure, rescanProgress, rescanOutcome
    }

    let target: ScanTarget
    private(set) var treeStore: FileTreeStore?
    private(set) var error: (any Error)?
    private let treeFunctions: RustTree.Functions
    private let decoder = JSONDecoder()

    init(target: ScanTarget, treeFunctions: RustTree.Functions) {
        self.target = target
        self.treeFunctions = treeFunctions
    }

    /// `bytes` is only valid during the call.
    final func receive(kind: UInt32, bytes: UnsafeRawBufferPointer) {
        guard let kind = Kind(rawValue: kind) else { return }
        // Take the tree even after an error: nothing else would free it.
        let tree = kind == .tree ? RustTree(address: bytes, target: target, functions: treeFunctions) : nil
        guard error == nil else { return }
        do {
            switch kind {
            case .tree:
                guard let tree else { throw RustScanTree.MalformedTree() }
                treeStore = try FileTreeStore(rustTree: tree)
            case .failure:
                error = try decoder.decode(RustMessage.Failure.self, from: Data(bytes)).error(for: target)
            default:
                try receive(kind, message: Data(bytes), decoder: decoder)
            }
        } catch {
            self.error = error
        }
    }

    func receive(_ kind: Kind, message: Data, decoder: JSONDecoder) throws {}
}

private nonisolated final class RustScanReceiver: RustEventReceiver {
    private let options: ScanOptions
    private let continuation: AsyncThrowingStream<ScanProgressEvent, Error>.Continuation
    private var finished: RustMessage.Finished?

    init(
        target: ScanTarget,
        options: ScanOptions,
        treeFunctions: RustTree.Functions,
        continuation: AsyncThrowingStream<ScanProgressEvent, Error>.Continuation
    ) {
        self.options = options
        self.continuation = continuation
        super.init(target: target, treeFunctions: treeFunctions)
    }

    override func receive(_ kind: Kind, message: Data, decoder: JSONDecoder) throws {
        switch kind {
        case .progress:
            continuation.yield(.progress(try decoder.decode(RustMessage.Metrics.self, from: message).scanMetrics))
        case .warning:
            continuation.yield(.warning(try decoder.decode(RustMessage.Warning.self, from: message).scanWarning))
        case .finished:
            finished = try decoder.decode(RustMessage.Finished.self, from: message)
        default:
            break
        }
    }

    /// `status` is `Status` in `crates/radix-ffi/src/lib.rs`.
    func finish(status: Int32) {
        if status == 1 || error is CancellationError {
            continuation.finish()
        } else if let error {
            continuation.finish(throwing: error)
        } else if status == 0, let treeStore, let finished {
            var snapshot = ScanSnapshot(
                target: target,
                treeStore: treeStore,
                startedAt: Date(timeIntervalSinceReferenceDate: finished.startedAt),
                finishedAt: finished.finishedAt.map(Date.init(timeIntervalSinceReferenceDate:)),
                scanWarnings: finished.warnings.map(\.scanWarning),
                isComplete: finished.isComplete,
                scanOptions: options,
                volumeCapacity: finished.volumeCapacity
            )
            snapshot.expandedDirectories = finished.expandedDirectories.mapValues {
                Set($0.map(\.fileIdentity))
            }
            continuation.yield(.finished(snapshot))
            continuation.finish()
        } else {
            continuation.finish(throwing: RustEngineError.missingRootNode)
        }
    }
}

private nonisolated final class RustRescanReceiver: RustEventReceiver {
    private let reportProgress: @Sendable (IncrementalRescan.Progress) -> Void
    private var message: RustMessage.RescanOutcome?

    init(
        target: ScanTarget,
        treeFunctions: RustTree.Functions,
        reportProgress: @escaping @Sendable (IncrementalRescan.Progress) -> Void
    ) {
        self.reportProgress = reportProgress
        super.init(target: target, treeFunctions: treeFunctions)
    }

    override func receive(_ kind: Kind, message: Data, decoder: JSONDecoder) throws {
        switch kind {
        case .rescanProgress:
            reportProgress(try decoder.decode(RustMessage.RescanProgress.self, from: message).progress)
        case .rescanOutcome:
            self.message = try decoder.decode(RustMessage.RescanOutcome.self, from: message)
        default:
            break
        }
    }

    func outcome(status: Int32) throws -> IncrementalRescan.Outcome? {
        if status == 1 { throw CancellationError() }
        if let error { throw error }
        guard let message else { throw RustEngineError.other("The Rust engine sent no result.") }
        switch message.kind {
        case "missingFolder":
            return nil
        case "unchanged":
            return .unchanged
        case "needsFullScan":
            return .needsFullScan(
                message.reason.flatMap(IncrementalRescanFallbackReason.init(rawValue:)) ?? .treeUpdateFailed,
                diagnostic: message.diagnostic
            )
        case "updated":
            guard let treeStore else { throw RustScanTree.MalformedTree() }
            return .updated(treeStore, warnings: message.warnings?.map(\.scanWarning) ?? [])
        default:
            throw RustEngineError.other(message.kind)
        }
    }
}
