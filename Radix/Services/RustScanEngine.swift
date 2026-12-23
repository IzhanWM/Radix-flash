import Darwin
import Foundation
import OSLog

/// Scans with the Rust engine (`crates/radix-ffi`), a library in the app's
/// Frameworks folder. A build without it, such as `swift test`, scans with the
/// Swift engine, so the rest of the app never needs to know which one ran.
nonisolated final class RustScanEngine: @unchecked Sendable {
    /// Must match `ABI_VERSION` in `crates/radix-ffi/src/lib.rs`.
    private static let abiVersion: UInt32 = 2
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
        UnsafePointer<UInt8>?, Int, UnsafeMutableRawPointer?, UnsafeMutableRawPointer?, EventCallback
    ) -> Int32

    // The library is never unloaded, so these stay valid. They hold no state.
    private let newCancellation: NewCancellationFunction
    private let cancelCancellation: CancellationFunction
    private let freeCancellation: CancellationFunction
    private let runScan: ScanFunction
    private let treeFunctions: RustTree.Functions

    private init?(library: UnsafeMutableRawPointer) {
        guard let version = dlsym(library, "radix_engine_abi_version"),
              unsafeBitCast(version, to: VersionFunction.self)() == Self.abiVersion,
              let newCancellation = dlsym(library, "radix_engine_cancellation_new"),
              let cancelCancellation = dlsym(library, "radix_engine_cancellation_cancel"),
              let freeCancellation = dlsym(library, "radix_engine_cancellation_free"),
              let runScan = dlsym(library, "radix_engine_scan"),
              let treeFunctions = RustTree.Functions(library: library) else { return nil }
        self.newCancellation = unsafeBitCast(newCancellation, to: NewCancellationFunction.self)
        self.cancelCancellation = unsafeBitCast(cancelCancellation, to: CancellationFunction.self)
        self.freeCancellation = unsafeBitCast(freeCancellation, to: CancellationFunction.self)
        self.runScan = unsafeBitCast(runScan, to: ScanFunction.self)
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

    func scan(
        target: ScanTarget,
        options: ScanOptions,
        preservingBehaviorOf scanTarget: ScanTarget
    ) -> AsyncThrowingStream<ScanProgressEvent, Error> {
        AsyncThrowingStream { continuation in
            let cancellation = Cancellation(engine: self)
            continuation.onTermination = { @Sendable _ in cancellation.cancel() }
            // The call blocks until the scan ends, which must not take up one of
            // the few threads that Swift tasks share.
            let thread = Thread { [self] in
                run(
                    target: target,
                    options: options,
                    scanTarget: scanTarget,
                    cancellation: cancellation,
                    continuation: continuation
                )
            }
            thread.name = "Radix Rust scan"
            thread.qualityOfService = .userInitiated
            thread.stackSize = 8 * 1_024 * 1_024
            thread.start()
        }
    }

    private func run(
        target: ScanTarget,
        options: ScanOptions,
        scanTarget: ScanTarget,
        cancellation: Cancellation,
        continuation: AsyncThrowingStream<ScanProgressEvent, Error>.Continuation
    ) {
        let request: Data
        do {
            request = try JSONEncoder().encode(RustScanRequest(
                target: .init(target), scanTarget: .init(scanTarget), options: options
            ))
        } catch {
            continuation.finish(throwing: error)
            return
        }

        let receiver = RustScanReceiver(
            target: target, options: options, treeFunctions: treeFunctions, continuation: continuation
        )
        let status = withExtendedLifetime(receiver) {
            request.withUnsafeBytes { bytes in
                runScan(
                    bytes.bindMemory(to: UInt8.self).baseAddress,
                    bytes.count,
                    cancellation.handle,
                    Unmanaged.passUnretained(receiver).toOpaque(),
                    receiveRustScanEvent
                )
            }
        }
        withExtendedLifetime(cancellation) {}
        receiver.finish(status: status)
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

private nonisolated func receiveRustScanEvent(
    context: UnsafeMutableRawPointer?, kind: UInt32, bytes: UnsafePointer<UInt8>?, count: Int
) {
    guard let context else { return }
    Unmanaged<RustScanReceiver>.fromOpaque(context).takeUnretainedValue()
        .receive(kind: kind, bytes: UnsafeRawBufferPointer(start: bytes, count: count))
}

private nonisolated struct RustScanRequest: Encodable {
    nonisolated struct Target: Encodable {
        let id: String
        let path: String
        let displayName: String
        let isVolume: Bool

        init(_ target: ScanTarget) {
            id = target.id
            path = target.url.path
            displayName = target.displayName
            isVolume = target.kind == .volume
        }
    }

    let target: Target
    let scanTarget: Target
    let options: ScanOptions
}

/// Turns the engine's events into the app's. Only the scan's thread uses it.
private nonisolated final class RustScanReceiver {
    private nonisolated struct Metrics: Decodable {
        let filesVisited: Int
        let directoriesVisited: Int
        let bytesDiscovered: Int64
        let currentPath: String
        let discoveredItems: Int
        let completedItems: Int
        let estimatedTotalBytes: Int64
        let volumeCapacity: VolumeCapacitySnapshot?
        let finalizationFraction: Double
        let enumeratedDirectoryCount: Int
        let pendingDirectoryCount: Int
        let discoveredDirectoryCount: Int
        let progressFraction: Double
        let isFinalizing: Bool

        var scanMetrics: ScanMetrics {
            var metrics = ScanMetrics()
            metrics.filesVisited = filesVisited
            metrics.directoriesVisited = directoriesVisited
            metrics.bytesDiscovered = bytesDiscovered
            metrics.currentPath = currentPath == "Summarizing results…"
                ? String(
                    localized: "Summarizing results…",
                    comment: "Progress text shown while a scan is finalizing."
                )
                : currentPath
            metrics.discoveredItems = discoveredItems
            metrics.completedItems = completedItems
            metrics.estimatedTotalBytes = estimatedTotalBytes
            metrics.volumeCapacity = volumeCapacity
            metrics.finalizationFraction = finalizationFraction
            metrics.enumeratedDirectoryCount = enumeratedDirectoryCount
            metrics.pendingDirectoryCount = pendingDirectoryCount
            metrics.discoveredDirectoryCount = discoveredDirectoryCount
            metrics.progressFraction = progressFraction
            metrics.isFinalizing = isFinalizing
            return metrics
        }
    }

    private nonisolated struct Warning: Decodable {
        let path: String
        let message: String
        let category: String
        let affectsCoverage: Bool

        var scanWarning: ScanWarning {
            ScanWarning(
                path: path,
                message: message,
                category: ScanWarningCategory(rawValue: category) ?? .fileSystem,
                affectsCoverage: affectsCoverage
            )
        }
    }

    private nonisolated struct Finished: Decodable {
        let startedAt: Double
        let finishedAt: Double?
        let isComplete: Bool
        let warnings: [Warning]
        let volumeCapacity: VolumeCapacitySnapshot?
    }

    private nonisolated struct Failure: Decodable {
        let kind: String
        let code: Int?
        let message: String?
    }

    private nonisolated enum EngineError: LocalizedError {
        case cloudOnlyRoot
        case missingRootNode
        case other(String)

        var errorDescription: String? {
            switch self {
            case .cloudOnlyRoot:
                String(localized: "The selected item is stored only in cloud storage and has no on-disk data to scan.", comment: "Error shown when the user tries to scan a cloud-only placeholder.")
            case .missingRootNode:
                String(localized: "The scan could not assemble a root node.", comment: "Error shown when a completed scan has no root node.")
            case .other(let message):
                message
            }
        }
    }

    private let target: ScanTarget
    private let options: ScanOptions
    private let treeFunctions: RustTree.Functions
    private let continuation: AsyncThrowingStream<ScanProgressEvent, Error>.Continuation
    private let decoder = JSONDecoder()
    private var treeStore: FileTreeStore?
    private var finished: Finished?
    private var error: (any Error)?

    init(
        target: ScanTarget,
        options: ScanOptions,
        treeFunctions: RustTree.Functions,
        continuation: AsyncThrowingStream<ScanProgressEvent, Error>.Continuation
    ) {
        self.target = target
        self.options = options
        self.treeFunctions = treeFunctions
        self.continuation = continuation
    }

    /// `bytes` is only valid during the call. The kinds are `EventKind` in
    /// `crates/radix-ffi/src/lib.rs`.
    func receive(kind: UInt32, bytes: UnsafeRawBufferPointer) {
        // Take the tree even after an error: nothing else would free it.
        let tree = kind == 3 ? RustTree(address: bytes, target: target, functions: treeFunctions) : nil
        guard error == nil else { return }
        do {
            switch kind {
            case 1:
                continuation.yield(.progress(try decoder.decode(Metrics.self, from: Data(bytes)).scanMetrics))
            case 2:
                continuation.yield(.warning(try decoder.decode(Warning.self, from: Data(bytes)).scanWarning))
            case 3:
                guard let tree else { throw RustScanTree.MalformedTree() }
                treeStore = try FileTreeStore(rustTree: tree)
            case 4:
                finished = try decoder.decode(Finished.self, from: Data(bytes))
            case 5:
                let failure = try decoder.decode(Failure.self, from: Data(bytes))
                switch failure.kind {
                case "cloudOnlyRoot":
                    self.error = EngineError.cloudOnlyRoot
                case "missingRootNode":
                    self.error = EngineError.missingRootNode
                case "posix":
                    self.error = NSError(
                        domain: NSPOSIXErrorDomain,
                        code: failure.code ?? 0,
                        userInfo: [NSURLErrorKey: target.url]
                    )
                default:
                    self.error = EngineError.other(failure.message ?? failure.kind)
                }
            default:
                break
            }
        } catch {
            self.error = error
        }
    }

    /// `status` is `Status` in `crates/radix-ffi/src/lib.rs`.
    func finish(status: Int32) {
        if status == 1 || error is CancellationError {
            continuation.finish()
        } else if let error {
            continuation.finish(throwing: error)
        } else if status == 0, let treeStore, let finished {
            continuation.yield(.finished(ScanSnapshot(
                target: target,
                treeStore: treeStore,
                startedAt: Date(timeIntervalSinceReferenceDate: finished.startedAt),
                finishedAt: finished.finishedAt.map(Date.init(timeIntervalSinceReferenceDate:)),
                scanWarnings: finished.warnings.map(\.scanWarning),
                isComplete: finished.isComplete,
                scanOptions: options,
                volumeCapacity: finished.volumeCapacity
            )))
            continuation.finish()
        } else {
            continuation.finish(throwing: EngineError.missingRootNode)
        }
    }
}
