import Foundation

nonisolated protocol ScanArchiveServicing: Sendable {
    func export(
        snapshot: ScanSnapshot,
        to destinationURL: URL,
        options: ScanArchiveExportOptions
    ) async throws -> ScanArchiveExportResult

    func previewSnapshot(from sourceURL: URL) async throws -> ScanArchivePreview

    func importSnapshot(
        from sourceURL: URL,
        progressReporter: ScanArchiveProgressReporter?
    ) async throws -> ScanArchiveImportResult
}

extension ScanArchiveServicing {
    func importSnapshot(from sourceURL: URL) async throws -> ScanArchiveImportResult {
        try await importSnapshot(from: sourceURL, progressReporter: nil)
    }
}

nonisolated struct ScanArchiveExportOptions: Sendable {
    var pathMode: ScanArchivePathMode
    var appVersion: String?
    var progressReporter: ScanArchiveProgressReporter?
    var keepBoth: Bool

    nonisolated init(
        pathMode: ScanArchivePathMode = .absolute,
        appVersion: String? = nil,
        progressReporter: ScanArchiveProgressReporter? = nil,
        keepBoth: Bool = false
    ) {
        self.pathMode = pathMode
        self.appVersion = appVersion
        self.progressReporter = progressReporter
        self.keepBoth = keepBoth
    }
}

nonisolated struct ScanArchiveExportResult: Sendable {
    let archiveURL: URL
}

nonisolated struct ScanArchiveImportResult: Sendable {
    let archiveURL: URL
    let snapshot: ScanSnapshot
    let manifest: ScanArchiveDocument
}

nonisolated enum ScanArchiveProgressPhase: String, Sendable {
    case preparing
    case writingNodes
    case writingMetadata
    case readingManifest
    case readingNodes
    case readingTopology
    case validatingTopology
    case readingMetadata
    case rebuildingSnapshot
    case openingSnapshot
}

nonisolated struct ScanArchiveProgress: Equatable, Sendable {
    let phase: ScanArchiveProgressPhase
    let completedUnitCount: Int
    let totalUnitCount: Int?
    let message: String

    nonisolated init(
        phase: ScanArchiveProgressPhase,
        completedUnitCount: Int = 0,
        totalUnitCount: Int? = nil,
        message: String
    ) {
        self.phase = phase
        self.completedUnitCount = completedUnitCount
        self.totalUnitCount = totalUnitCount
        self.message = message
    }

    var fractionCompleted: Double? {
        guard let totalUnitCount, totalUnitCount > 0 else { return nil }
        return min(1, max(0, Double(completedUnitCount) / Double(totalUnitCount)))
    }
}

nonisolated final class ScanArchiveProgressReporter: Sendable {
    let updates: AsyncStream<ScanArchiveProgress>
    private let continuation: AsyncStream<ScanArchiveProgress>.Continuation
    private let observer: (@Sendable (ScanArchiveProgress) -> Void)?

    /// - Parameter observer: Called synchronously with every report, including
    ///   the ones `updates` drops for a slow consumer.
    nonisolated init(observer: (@Sendable (ScanArchiveProgress) -> Void)? = nil) {
        self.observer = observer
        let streamPair = AsyncStream.makeStream(
            of: ScanArchiveProgress.self,
            bufferingPolicy: .bufferingNewest(1)
        )
        self.updates = streamPair.stream
        self.continuation = streamPair.continuation
    }

    func report(_ progress: ScanArchiveProgress) {
        observer?(progress)
        continuation.yield(progress)
    }

    func finish() {
        continuation.finish()
    }
}

nonisolated struct ScanArchivePreview: Identifiable, Sendable {
    let archiveURL: URL
    let archiveSize: Int64
    let exportedAt: Date
    let appVersion: String
    let target: ScanArchiveTargetV1
    let startedAt: Date
    let finishedAt: Date?
    let isComplete: Bool
    let nodeCount: Int
    let warningCount: Int
    let totalAllocatedSize: Int64
    let totalLogicalSize: Int64
    let fileCount: Int
    let directoryCount: Int
    let accessibleItemCount: Int
    let inaccessibleItemCount: Int
    let scanOptions: ScanOptions?

    var id: URL {
        archiveURL
    }

    init(
        archiveURL: URL,
        archiveSize: Int64,
        manifest: ScanArchiveDocument,
        stats: ScanArchiveStatsV1
    ) {
        self.archiveURL = archiveURL
        self.archiveSize = archiveSize
        self.exportedAt = manifest.exportedAt
        self.appVersion = manifest.createdBy.appVersion
        self.target = manifest.snapshot.target
        self.startedAt = manifest.snapshot.startedAt
        self.finishedAt = manifest.snapshot.finishedAt
        self.isComplete = manifest.snapshot.isComplete
        self.nodeCount = manifest.snapshot.nodeCount
        self.warningCount = manifest.snapshot.warningCount
        self.totalAllocatedSize = stats.totalAllocatedSize
        self.totalLogicalSize = stats.totalLogicalSize
        self.fileCount = stats.fileCount
        self.directoryCount = stats.directoryCount
        self.accessibleItemCount = stats.accessibleItemCount
        self.inaccessibleItemCount = stats.inaccessibleItemCount
        self.scanOptions = manifest.snapshot.scanOptions
    }
}

nonisolated enum ScanArchiveError: LocalizedError, Equatable {
    case incompleteSnapshot
    case invalidArchivePackage(String)
    case unsupportedFormat(String)
    case unsupportedVersion(Int)
    case manifest(String)
    case nodes(String)
    case topology(String)
    case integrity(String)
    case stats(String)

    var errorDescription: String? {
        switch self {
        case .incompleteSnapshot:
            return String(localized: "Only complete scans can be exported.", comment: "Error shown when exporting a scan that is still in progress.")
        case .invalidArchivePackage(let detail):
            return String(localized: "The Radix scan snapshot package is invalid: \(detail)", comment: "Error shown when an imported snapshot package is malformed.")
        case .unsupportedFormat(let format):
            return String(localized: "Unsupported Radix scan snapshot format: \(format).", comment: "Error shown when an imported snapshot uses an unknown format.")
        case .unsupportedVersion(let version):
            return String(localized: "Unsupported Radix scan snapshot version: \(version).", comment: "Error shown when an imported snapshot uses an unsupported version.")
        case .manifest(let detail):
            return String(localized: "Radix could not read the scan snapshot manifest: \(detail)", comment: "Error shown when an imported snapshot manifest cannot be read.")
        case .nodes(let detail):
            return String(localized: "Radix could not read the scan snapshot node payload: \(detail)", comment: "Error shown when imported snapshot node data cannot be read.")
        case .topology(let detail):
            return String(localized: "Radix could not read the scan snapshot topology: \(detail)", comment: "Error shown when imported snapshot tree topology cannot be read.")
        case .integrity(let detail):
            return String(localized: "Radix scan snapshot integrity check failed: \(detail)", comment: "Error shown when an imported snapshot fails its integrity check.")
        case .stats(let detail):
            return String(localized: "Radix could not read the scan snapshot stats: \(detail)", comment: "Error shown when imported snapshot statistics cannot be read.")
        }
    }
}

/// Saves and opens scans in Rust (`crates/radix-archive`).
nonisolated struct ScanArchiveService: ScanArchiveServicing {
    nonisolated static let fileExtension = "radixscan"
    nonisolated static let formatIdentifier = "dev.colinkim.radix.scan"

    func export(
        snapshot: ScanSnapshot,
        to destinationURL: URL,
        options: ScanArchiveExportOptions = ScanArchiveExportOptions()
    ) async throws -> ScanArchiveExportResult {
        try await RustScanEngine.loaded().export(
            snapshot, to: destinationURL, options: options,
            appVersion: options.appVersion ?? Self.currentAppVersion()
        )
    }

    func previewSnapshot(from sourceURL: URL) async throws -> ScanArchivePreview {
        try await RustScanEngine.loaded().previewSnapshot(from: sourceURL)
    }

    func importSnapshot(
        from sourceURL: URL,
        progressReporter: ScanArchiveProgressReporter? = nil
    ) async throws -> ScanArchiveImportResult {
        try await RustScanEngine.loaded().importSnapshot(from: sourceURL, progressReporter: progressReporter)
    }

    static func makeJSONDecoder() -> JSONDecoder {
        let decoder = JSONDecoder()
        decoder.dateDecodingStrategy = .iso8601
        return decoder
    }

    private static func currentAppVersion() -> String {
        Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "unknown"
    }
}
