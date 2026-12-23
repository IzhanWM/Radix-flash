import Foundation

/// Rescans in Rust (`crates/radix-scan/src/rescan`) when it holds the tree, and
/// with `IncrementalRescan` otherwise. The two work the same way.
nonisolated extension IncrementalRescan {
    /// Whether the real change log can go straight to Rust's rescan.
    static func readsHistoryInRust(
        from baseline: ScanSnapshot, insteadOf provider: any FileSystemEventHistoryProviding
    ) -> Bool {
        provider is DarwinFileSystemEventHistoryProvider
            && RustScanEngine.shared != nil && baseline.treeStore.rustTree != nil
    }

    /// Reads the folders that changed since the scan.
    static func outcome(
        engine: ScanEngine,
        baseline: ScanSnapshot,
        options: ScanOptions,
        history: FileSystemEventHistory,
        relistingDirectoryPaths: [String],
        filesOpenForWriting: @escaping OpenFileProvider,
        reportProgress: @escaping @Sendable (Progress) -> Void
    ) async throws -> Outcome {
        guard let rustEngine = RustScanEngine.shared, let tree = baseline.treeStore.rustTree else {
            return try await IncrementalRescan(
                engine: engine,
                baseline: baseline,
                options: options,
                filesOpenForWriting: filesOpenForWriting,
                reportProgress: reportProgress
            ).run(history: history, relistingDirectoryPaths: relistingDirectoryPaths)
        }
        let cancellation = ParallelCancellation()
        // Rust also looks for open files when it reads the history.
        let openFiles = try await withTaskCancellationHandler {
            try history.isUnread ? [] : filesOpenForWriting(cancellation)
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
        let outcome = try await rustEngine.rescan(
            baseline, tree: tree, options: options, update: .init(changes: changes), reportProgress: reportProgress
        )
        return outcome ?? .needsFullScan(.changedSubtreeUnavailable)
    }

    /// Puts a new scan of the folder at `path` in its place, or returns `nil`
    /// when there is no such folder.
    static func outcome(
        engine: ScanEngine,
        baseline: ScanSnapshot,
        options: ScanOptions,
        replacingFolderAt path: String,
        with contents: FileTreeStore,
        warnings: [ScanWarning]
    ) async throws -> Outcome? {
        if let rustEngine = RustScanEngine.shared, let tree = baseline.treeStore.rustTree,
           let contents = contents.rustTree {
            let folder = RustMessage.Update.Folder(
                path: path, warnings: warnings.map(RustMessage.Warning.init)
            )
            return try await rustEngine.rescan(
                baseline, tree: tree, contents: contents, options: options, update: .init(folder: folder)
            )
        }
        let rescan = try IncrementalRescan(engine: engine, baseline: baseline, options: options)
        guard let folder = rescan.folder(at: path) else { return nil }
        return try await rescan.replaceFolder(folder, with: contents, warnings: warnings)
    }
}
