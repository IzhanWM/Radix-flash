import Foundation

/// Saves and opens scans in Rust (`crates/radix-archive`), which writes and
/// reads the same format as `ScanArchiveService`.
nonisolated extension RustScanEngine {
    private nonisolated struct ExportRequest: Encodable {
        let path: String
        let appVersion: String
        let formatVersion: Int
        let keepBoth: Bool
        let id: String
        let target: RustMessage.Target
        let startedAt: Double
        let finishedAt: Double?
        let isComplete: Bool
        let warnings: [RustMessage.Warning]
        let options: ScanOptions?
        let volumeCapacity: VolumeCapacitySnapshot?
    }

    private nonisolated struct PathRequest: Encodable {
        let path: String
    }

    func export(
        _ snapshot: ScanSnapshot,
        tree: RustTree,
        to destinationURL: URL,
        options: ScanArchiveExportOptions,
        appVersion: String
    ) async throws -> ScanArchiveExportResult {
        let request = ExportRequest(
            path: destinationURL.path,
            appVersion: appVersion,
            formatVersion: options.formatVersion,
            keepBoth: options.keepBoth,
            id: snapshot.id.uuidString,
            target: .init(snapshot.target),
            startedAt: snapshot.startedAt.timeIntervalSinceReferenceDate,
            finishedAt: snapshot.finishedAt?.timeIntervalSinceReferenceDate,
            isComplete: snapshot.isComplete,
            warnings: snapshot.scanWarnings.map(RustMessage.Warning.init),
            options: snapshot.scanOptions,
            volumeCapacity: snapshot.volumeCapacity
        )
        let path = try await perform(
            JSONEncoder().encode(request), receiver: archiveReceiver(snapshot.target, options.progressReporter)
        ) { [self] bytes, count, cancellation, context, event in
            withExtendedLifetime(tree) {
                exportArchive(tree.address, bytes, count, cancellation, context, event)
            }
        } result: { receiver in
            try receiver.required(receiver.path)
        }
        return ScanArchiveExportResult(
            archiveURL: path == destinationURL.path ? destinationURL : URL(filePath: path, directoryHint: .isDirectory)
        )
    }

    func importSnapshot(
        from sourceURL: URL, progressReporter: ScanArchiveProgressReporter?
    ) async throws -> ScanArchiveImportResult {
        return try await perform(
            JSONEncoder().encode(PathRequest(path: sourceURL.path)),
            // The manifest names the real target before the tree arrives.
            receiver: archiveReceiver(ScanTarget(url: sourceURL), progressReporter)
        ) { [self] bytes, count, cancellation, context, event in
            importArchive(bytes, count, cancellation, context, event)
        } result: { receiver in
            let manifest = try receiver.required(receiver.manifest)
            let summary = manifest.snapshot
            let snapshot = ScanSnapshot(
                id: summary.id,
                target: receiver.target,
                treeStore: try receiver.required(receiver.treeStore),
                startedAt: summary.startedAt,
                finishedAt: summary.finishedAt,
                scanWarnings: try receiver.required(receiver.warnings).map(\.scanWarning),
                isComplete: summary.isComplete,
                scanOptions: summary.scanOptions,
                volumeCapacity: summary.volumeCapacity,
                source: .imported(ImportedSnapshotContext(
                    sourceURL: sourceURL,
                    pathMode: summary.pathMode,
                    liveActionCapability: summary.pathMode == .absolute ? .pathValidation : .disabled
                ))
            )
            return ScanArchiveImportResult(archiveURL: sourceURL, snapshot: snapshot, manifest: manifest)
        }
    }

    func previewSnapshot(from sourceURL: URL) async throws -> ScanArchivePreview {
        return try await perform(
            JSONEncoder().encode(PathRequest(path: sourceURL.path)),
            receiver: archiveReceiver(ScanTarget(url: sourceURL), nil)
        ) { [self] bytes, count, cancellation, context, event in
            previewArchive(bytes, count, cancellation, context, event)
        } result: { receiver in
            let preview = try receiver.required(receiver.preview)
            return ScanArchivePreview(
                archiveURL: sourceURL,
                archiveSize: preview.size.archiveSize,
                manifest: try receiver.required(receiver.manifest),
                stats: preview.stats
            )
        }
    }

    private func archiveReceiver(
        _ target: ScanTarget, _ progressReporter: ScanArchiveProgressReporter?
    ) -> @Sendable () -> RustArchiveReceiver {
        let treeFunctions = treeFunctions
        return {
            RustArchiveReceiver(target: target, treeFunctions: treeFunctions, progressReporter: progressReporter)
        }
    }
}

private nonisolated final class RustArchiveReceiver: RustEventReceiver {
    nonisolated struct PreviewSize: Decodable {
        let archiveSize: Int64
    }

    private nonisolated struct Progress: Decodable {
        let phase: String
        let completed: Int
        let total: Int?
    }

    private nonisolated struct Contents: Decodable {
        let warnings: [RustMessage.Warning]
    }

    private nonisolated struct Path: Decodable {
        let path: String
    }

    private(set) var manifest: ScanArchiveDocument?
    private(set) var warnings: [RustMessage.Warning]?
    private(set) var preview: (size: PreviewSize, stats: ScanArchiveStatsV1)?
    private(set) var path: String?
    private let progressReporter: ScanArchiveProgressReporter?

    init(
        target: ScanTarget, treeFunctions: RustTree.Functions, progressReporter: ScanArchiveProgressReporter?
    ) {
        self.progressReporter = progressReporter
        super.init(target: target, treeFunctions: treeFunctions)
    }

    override func receive(_ kind: Kind, message: Data, decoder: JSONDecoder) throws {
        switch kind {
        case .archiveProgress:
            guard let progressReporter else { return }
            let progress = try decoder.decode(Progress.self, from: message)
            guard let phase = ScanArchiveProgressPhase(rawValue: progress.phase) else { return }
            progressReporter.report(ScanArchiveProgress(
                phase: phase,
                completedUnitCount: progress.completed,
                totalUnitCount: progress.total,
                message: Self.message(for: phase)
            ))
        case .archiveManifest:
            let manifest = try ScanArchiveService.makeJSONDecoder().decode(ScanArchiveDocument.self, from: message)
            target = manifest.snapshot.target.modelTarget()
            self.manifest = manifest
        case .archiveContents:
            warnings = try decoder.decode(Contents.self, from: message).warnings
        case .archivePreview:
            preview = (
                try decoder.decode(PreviewSize.self, from: message),
                try decoder.decode(ScanArchiveStatsV1.self, from: message)
            )
        case .archivePath:
            path = try decoder.decode(Path.self, from: message).path
        default:
            break
        }
    }

    func required<Value>(_ value: Value?) throws -> Value {
        guard let value else { throw RustEngineError.other("The Rust engine sent no result.") }
        return value
    }

    private static func message(for phase: ScanArchiveProgressPhase) -> String {
        switch phase {
        case .preparing:
            String(localized: "Preparing archive", comment: "Progress message while preparing a scan archive.")
        case .writingNodes:
            String(localized: "Writing node records", comment: "Progress message during scan archive processing.")
        case .writingTopology:
            String(localized: "Writing topology", comment: "Progress message while writing scan tree topology.")
        case .writingMetadata:
            String(localized: "Writing metadata", comment: "Progress message while writing scan metadata.")
        case .readingManifest:
            String(localized: "Reading manifest", comment: "Progress message while reading a scan archive manifest.")
        case .readingNodes:
            String(localized: "Reading node records", comment: "Progress message during scan archive processing.")
        case .readingTopology:
            String(localized: "Reading topology", comment: "Progress message while reading scan tree topology.")
        case .validatingTopology:
            String(localized: "Validating topology", comment: "Progress message during scan archive processing.")
        case .readingMetadata:
            String(localized: "Reading metadata", comment: "Progress message while reading scan metadata.")
        case .rebuildingSnapshot, .openingSnapshot:
            String(localized: "Rebuilding snapshot", comment: "Progress message while rebuilding an imported snapshot.")
        }
    }
}
