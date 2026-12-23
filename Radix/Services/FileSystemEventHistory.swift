import Foundation

nonisolated protocol FileSystemEventHistoryProviding: Sendable {
    /// Captures a boundary before scanning begins. A snapshot built after this
    /// call can safely replay changes after the returned event ID.
    func currentCheckpoint(for targetURL: URL) throws -> ScanIncrementalCheckpoint

    /// Returns events in `(since.eventID, through.eventID]` and any notifications
    /// that invalidate the history regardless of their event ID.
    func history(
        for targetURL: URL,
        since: ScanIncrementalCheckpoint,
        through: ScanIncrementalCheckpoint
    ) async throws -> FileSystemEventHistory
}

/// The change log of macOS. Rust reads it (`crates/radix-platform/src/fsevents.rs`)
/// as part of a rescan, so the history here only tells which part to read.
nonisolated struct DarwinFileSystemEventHistoryProvider: FileSystemEventHistoryProviding {
    func currentCheckpoint(for targetURL: URL) throws -> ScanIncrementalCheckpoint {
        try RustScanEngine.loaded().checkpoint(for: targetURL)
    }

    func history(
        for targetURL: URL,
        since: ScanIncrementalCheckpoint,
        through: ScanIncrementalCheckpoint
    ) async throws -> FileSystemEventHistory {
        FileSystemEventHistory(since: since, through: through, events: [], isUnread: true)
    }
}
