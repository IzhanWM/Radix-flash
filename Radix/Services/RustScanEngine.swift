import Darwin
import Foundation
import OSLog

/// The Rust engine (`crates/radix-ffi`), a library in the app's Frameworks folder.
nonisolated final class RustScanEngine: @unchecked Sendable {
    /// Must match `ABI_VERSION` in `crates/radix-ffi/src/lib.rs`.
    private static let abiVersion: UInt32 = 6
    private static let libraryName = "libradix_engine.dylib"
    private static let logger = Logger(subsystem: "com.colinkim.Radix", category: "RustScanEngine")

    static let shared: RustScanEngine? = load()

    typealias EventCallback = @convention(c) (
        UnsafeMutableRawPointer?, UInt32, UnsafePointer<UInt8>?, Int
    ) -> Void
    private typealias VersionFunction = @convention(c) () -> UInt32
    private typealias NewCancellationFunction = @convention(c) () -> UnsafeMutableRawPointer?
    private typealias CancellationFunction = @convention(c) (UnsafeMutableRawPointer?) -> Void
    private typealias RescanFunction = @convention(c) (
        UnsafeRawPointer?, UnsafeRawPointer?, UnsafePointer<UInt8>?, Int, UnsafeMutableRawPointer?,
        UnsafeMutableRawPointer?, EventCallback
    ) -> Int32

    /// Also those of `crates/radix-ffi/src/archive.rs` that need no tree.
    typealias RequestFunction = @convention(c) (
        UnsafePointer<UInt8>?, Int, UnsafeMutableRawPointer?, UnsafeMutableRawPointer?, EventCallback
    ) -> Int32
    typealias TreeRequestFunction = @convention(c) (
        UnsafeRawPointer?, UnsafePointer<UInt8>?, Int, UnsafeMutableRawPointer?, UnsafeMutableRawPointer?,
        EventCallback
    ) -> Int32
    private typealias CheckpointFunction = @convention(c) (
        UnsafePointer<UInt8>?, Int, UnsafeMutableRawPointer?,
        @convention(c) (UnsafeMutableRawPointer?, Bool, UnsafePointer<UInt8>?, Int) -> Void
    ) -> Int32

    // The library is never unloaded, so these stay valid. They hold no state.
    private let newCancellation: NewCancellationFunction
    private let cancelCancellation: CancellationFunction
    private let freeCancellation: CancellationFunction
    private let runScan: TreeRequestFunction
    private let runRescan: RescanFunction
    private let readCheckpoint: CheckpointFunction
    let exportArchive: TreeRequestFunction
    let importArchive: RequestFunction
    let previewArchive: RequestFunction
    let treeFunctions: RustTree.Functions
    let deletion: RustDeletion
    private let startWatch: RustWatch.StartFunction
    private let stopWatch: RustWatch.StopFunction

    private init?(library: UnsafeMutableRawPointer) {
        guard let version = dlsym(library, "radix_engine_abi_version"),
              unsafeBitCast(version, to: VersionFunction.self)() == Self.abiVersion,
              let newCancellation = dlsym(library, "radix_engine_cancellation_new"),
              let cancelCancellation = dlsym(library, "radix_engine_cancellation_cancel"),
              let freeCancellation = dlsym(library, "radix_engine_cancellation_free"),
              let runScan = dlsym(library, "radix_engine_scan"),
              let runRescan = dlsym(library, "radix_engine_rescan"),
              let readCheckpoint = dlsym(library, "radix_engine_checkpoint"),
              let exportArchive = dlsym(library, "radix_archive_export"),
              let importArchive = dlsym(library, "radix_archive_import"),
              let previewArchive = dlsym(library, "radix_archive_preview"),
              let startWatch = dlsym(library, "radix_watch_start"),
              let stopWatch = dlsym(library, "radix_watch_stop"),
              let deletion = RustDeletion(library: library),
              let treeFunctions = RustTree.Functions(library: library) else { return nil }
        self.newCancellation = unsafeBitCast(newCancellation, to: NewCancellationFunction.self)
        self.cancelCancellation = unsafeBitCast(cancelCancellation, to: CancellationFunction.self)
        self.freeCancellation = unsafeBitCast(freeCancellation, to: CancellationFunction.self)
        self.runScan = unsafeBitCast(runScan, to: TreeRequestFunction.self)
        self.runRescan = unsafeBitCast(runRescan, to: RescanFunction.self)
        self.readCheckpoint = unsafeBitCast(readCheckpoint, to: CheckpointFunction.self)
        self.exportArchive = unsafeBitCast(exportArchive, to: TreeRequestFunction.self)
        self.importArchive = unsafeBitCast(importArchive, to: RequestFunction.self)
        self.previewArchive = unsafeBitCast(previewArchive, to: RequestFunction.self)
        self.startWatch = unsafeBitCast(startWatch, to: RustWatch.StartFunction.self)
        self.stopWatch = unsafeBitCast(stopWatch, to: RustWatch.StopFunction.self)
        self.deletion = deletion
        self.treeFunctions = treeFunctions
    }

    /// The engine, or an error that says why nothing can be scanned.
    static func loaded() throws -> RustScanEngine {
        guard let shared else { throw RustEngineError.notLoaded }
        return shared
    }

    private static func load() -> RustScanEngine? {
        guard let path = libraryPath() else {
            logger.error("This build has no engine. Build the app with `cargo xtask mac-app`.")
            return nil
        }
        guard let library = dlopen(path, RTLD_NOW | RTLD_LOCAL) else {
            let reason = dlerror().map { String(cString: $0) } ?? "unknown error"
            logger.error("The engine did not load: \(reason, privacy: .public)")
            return nil
        }
        guard let engine = RustScanEngine(library: library) else {
            logger.error("The engine has a different interface version.")
            return nil
        }
        return engine
    }

    private static func libraryPath() -> String? {
        var paths = [Bundle.main.privateFrameworksURL?.appending(path: libraryName).path]
        #if DEBUG
        // `swift test` and builds from Xcode have no Frameworks folder with the
        // library in it. `cargo xtask engine` puts it in the project.
        let project = URL(filePath: #filePath)
            .deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
        paths.append(project.appending(path: "target/mac/\(libraryName)").path)
        if let path = ProcessInfo.processInfo.environment["RADIX_ENGINE_LIBRARY"] { paths = [path] }
        #endif
        return paths.compactMap(\.self).first { FileManager.default.fileExists(atPath: $0) }
    }

    func tree(root: FileNodeRecord, childrenByID: [String: [FileNodeRecord]]) throws -> RustTree {
        try RustTree.make(root: root, childrenByID: childrenByID, functions: treeFunctions)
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

    /// Brings `baseline` up to date. `contents` is the new tree of the
    /// folder to replace, if that is the update. `nil` when there is no such folder.
    func rescan(
        _ baseline: ScanSnapshot,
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
        let (target, tree) = (baseline.target, baseline.treeStore.rustTree)
        return try await perform(request) { [self] in
            RustRescanReceiver(target: target, treeFunctions: treeFunctions, reportProgress: reportProgress)
        } call: { [self] bytes, count, cancellation, context, event in
            withExtendedLifetime((tree, contents)) {
                runRescan(tree.address, contents?.address, bytes, count, cancellation, context, event)
            }
        } result: { receiver in
            try receiver.outcome()
        }
    }

    /// Runs a call that reports through events on a thread of its own.
    func perform<Receiver: RustEventReceiver, Value: Sendable>(
        _ request: Data,
        receiver makeReceiver: @escaping @Sendable () -> Receiver,
        call: @escaping @Sendable (
            UnsafePointer<UInt8>?, Int, UnsafeMutableRawPointer?, UnsafeMutableRawPointer?, EventCallback
        ) -> Int32,
        result: @escaping @Sendable (Receiver) throws -> Value
    ) async throws -> Value {
        try Task.checkCancellation()
        let cancellation = Cancellation(engine: self)
        return try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Value, any Error>) in
                startThread {
                    let receiver = makeReceiver()
                    let status = withExtendedLifetime((receiver, cancellation)) {
                        request.withUnsafeBytes { bytes in
                            call(
                                bytes.bindMemory(to: UInt8.self).baseAddress,
                                bytes.count,
                                cancellation.handle,
                                Unmanaged<RustEventReceiver>.passUnretained(receiver).toOpaque(),
                                receiveRustEvent
                            )
                        }
                    }
                    let outcome: Result<Value, any Error> = Result {
                        // `Status` in `crates/radix-ffi/src/lib.rs`.
                        if status == 1 { throw CancellationError() }
                        if let error = receiver.error { throw error }
                        return try result(receiver)
                    }
                    continuation.resume(with: outcome)
                }
            }
        } onCancel: {
            cancellation.cancel()
        }
    }

    /// Puts what changes in the folder from now on in `buffer`.
    func watch(
        _ url: URL, since eventID: UInt64, latency: TimeInterval, into buffer: FSEventChangeBuffer
    ) -> RustWatch? {
        RustWatch(url, since: eventID, latency: latency, into: buffer, start: startWatch, stop: stopWatch)
    }

    /// The current position in the change log of the volume that holds `url`.
    func checkpoint(for url: URL) throws -> ScanIncrementalCheckpoint {
        let answer = RustAnswer()
        var path = url.path
        let status = withExtendedLifetime(answer) {
            path.withUTF8 { bytes in
                readCheckpoint(
                    bytes.baseAddress, bytes.count, Unmanaged.passUnretained(answer).toOpaque(), receiveRustAnswer
                )
            }
        }
        guard status == 0 else {
            throw RustEngineError.other(String(decoding: answer.data, as: UTF8.self))
        }
        let checkpoint = try JSONDecoder().decode(RustMessage.Checkpoint.self, from: answer.data)
        return ScanIncrementalCheckpoint(volumeUUID: checkpoint.volumeUuid, eventID: checkpoint.eventId)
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

/// The result of a call that has only one.
nonisolated final class RustAnswer {
    var data = Data()
}

nonisolated func receiveRustAnswer(
    context: UnsafeMutableRawPointer?, isFailure: Bool, bytes: UnsafePointer<UInt8>?, count: Int
) {
    guard let context else { return }
    Unmanaged<RustAnswer>.fromOpaque(context).takeUnretainedValue().data =
        Data(UnsafeRawBufferPointer(start: bytes, count: count))
}

private nonisolated func receiveRustEvent(
    context: UnsafeMutableRawPointer?, kind: UInt32, bytes: UnsafePointer<UInt8>?, count: Int
) {
    guard let context else { return }
    Unmanaged<RustEventReceiver>.fromOpaque(context).takeUnretainedValue()
        .receive(kind: kind, bytes: UnsafeRawBufferPointer(start: bytes, count: count))
}

/// Turns the engine's events into the app's. Only the calling thread uses it.
nonisolated class RustEventReceiver {
    /// `EventKind` in `crates/radix-ffi/src/lib.rs`.
    nonisolated enum Kind: UInt32 {
        case progress = 1, warning, tree, finished, failure, rescanProgress, rescanOutcome
        case archiveProgress, archiveManifest, archiveContents, archivePreview, archivePath
    }

    /// The target of a tree, which must be known before the tree arrives.
    final var target: ScanTarget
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
            reportProgress(try decoder.decode(IncrementalRescan.Progress.self, from: message))
        case .rescanOutcome:
            self.message = try decoder.decode(RustMessage.RescanOutcome.self, from: message)
        default:
            break
        }
    }

    func outcome() throws -> IncrementalRescan.Outcome? {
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
