import Foundation

/// Brings a scan up to date in Rust (`crates/radix-scan/src/rescan`) by reading
/// only the folders that changed since. Whenever the result could differ from that
/// of a full scan, it asks for one instead.
nonisolated enum IncrementalRescan {
    typealias OpenFileProvider = @Sendable (ParallelCancellation) throws -> Set<String>

    enum Outcome: Sendable {
        case unchanged
        case updated(FileTreeStore, warnings: [ScanWarning])
        case needsFullScan(IncrementalRescanFallbackReason, diagnostic: String? = nil)
    }

    struct Progress: Decodable, Sendable {
        let path: String
        let filesRead: Int
        let foldersRead: Int
        /// Updating the tree of a whole disk takes about as long as reading its changed folders.
        let fraction: Double
        let isUpdatingTree: Bool
    }

    /// Reads the folders that changed since the scan. `filesOpenForWriting` is only
    /// for a history that was read already: Rust looks for them when it reads one.
    static func outcome(
        baseline: ScanSnapshot,
        options: ScanOptions,
        history: FileSystemEventHistory,
        relistingDirectoryPaths: [String],
        filesOpenForWriting: OpenFileProvider?,
        reportProgress: @escaping @Sendable (Progress) -> Void
    ) async throws -> Outcome {
        let cancellation = ParallelCancellation()
        let openFiles = try await withTaskCancellationHandler {
            try history.isUnread ? [] : filesOpenForWriting?(cancellation) ?? []
        } onCancel: {
            cancellation.cancel()
        }
        let changes = RustMessage.Update.Changes(
            since: history.since.capturedAt.timeIntervalSinceReferenceDate,
            history: history.isUnread ? RustMessage.Update.Changes.History(
                since: .init(volumeUuid: history.since.volumeUUID, eventId: history.since.eventID),
                through: .init(volumeUuid: history.through.volumeUUID, eventId: history.through.eventID)
            ) : nil,
            events: history.events.map {
                .init(path: $0.path, flags: $0.flags.rawValue, fileId: $0.fileID)
            },
            relistedFolders: relistingDirectoryPaths,
            filesOpenForWriting: Array(openFiles)
        )
        let outcome = try await RustScanEngine.loaded().rescan(
            baseline, options: options, update: .init(changes: changes), reportProgress: reportProgress
        )
        return outcome ?? .needsFullScan(.changedSubtreeUnavailable)
    }

    /// Puts a new scan of the folder at `path` in its place, or returns `nil`
    /// when there is no such folder.
    static func outcome(
        baseline: ScanSnapshot,
        options: ScanOptions,
        replacingFolderAt path: String,
        with contents: RustTree,
        warnings: [ScanWarning]
    ) async throws -> Outcome? {
        let folder = RustMessage.Update.Folder(path: path, warnings: warnings.map(RustMessage.Warning.init))
        return try await RustScanEngine.loaded().rescan(
            baseline, contents: contents, options: options, update: .init(folder: folder)
        )
    }
}
