//
//  FileSystemChangeWatcher.swift
//  Radix
//

import Foundation

nonisolated protocol FileSystemChangeWatching: Sendable {
    /// Replays changes after the scan's boundary, then continues observing.
    /// Cancellation or releasing the stream stops its underlying observer.
    func changes(
        for targetURL: URL,
        since checkpoint: ScanIncrementalCheckpoint?
    ) -> AsyncThrowingStream<[FileSystemEventRecord], Error>
}

/// Rust watches the folder (`crates/radix-ffi/src/watch.rs`).
nonisolated struct DarwinFileSystemChangeWatcher: FileSystemChangeWatching {
    private let latency: TimeInterval

    init(latency: TimeInterval = 0.6) {
        self.latency = max(latency, 0)
    }

    func changes(
        for targetURL: URL,
        since checkpoint: ScanIncrementalCheckpoint?
    ) -> AsyncThrowingStream<[FileSystemEventRecord], Error> {
        do {
            let engine = try RustScanEngine.loaded()
            let current = try engine.checkpoint(for: targetURL)
            if let checkpoint {
                guard checkpoint.volumeUUID.caseInsensitiveCompare(current.volumeUUID) == .orderedSame else {
                    throw FileSystemEventHistoryError.volumeChanged
                }
                guard checkpoint.eventID > 0 else {
                    throw FileSystemEventHistoryError.invalidCheckpointRange
                }
                guard checkpoint.eventID <= current.eventID else {
                    throw FileSystemEventHistoryError.eventIDRolledBack
                }
            }

            let buffer = FSEventChangeBuffer(targetURL: targetURL)
            guard let watch = engine.watch(
                targetURL, since: checkpoint?.eventID ?? current.eventID, latency: latency, into: buffer
            ) else {
                throw FileSystemEventHistoryError.streamCreationFailed
            }
            return watch.changes(from: buffer)
        } catch {
            return AsyncThrowingStream { $0.finish(throwing: error) }
        }
    }
}

/// A bounded mailbox, independent of AsyncThrowingStream's continuation
/// storage. Overflow keeps an explicit uncertainty event instead of silently
/// losing changes or retaining an unbounded filesystem journal in memory.
nonisolated final class FSEventChangeBuffer: @unchecked Sendable {
    static let defaultEventLimit = 4_096
    private let lock = NSLock()
    private let targetPath: String
    private let eventLimit: Int
    private var pending: [FileSystemEventRecord] = []
    private var overflowed = false
    private var cancelled = false
    private var continuation: CheckedContinuation<[FileSystemEventRecord]?, Never>?

    init(targetURL: URL, eventLimit: Int = defaultEventLimit) {
        // Events have to use the paths of the scan, and those of a folder in it can start with
        // `/private`, which standardizing removes.
        self.targetPath = targetURL.path
        self.eventLimit = max(eventLimit, 1)
    }

    func receive(_ records: [FileSystemEventRecord]) {
        guard !records.isEmpty else { return }
        lock.lock()
        guard !cancelled else {
            lock.unlock()
            return
        }
        if let continuation {
            self.continuation = nil
            lock.unlock()
            continuation.resume(returning: records)
            return
        }
        if overflowed || pending.count + records.count > eventLimit {
            let eventID = max(pending.map(\.eventID).max() ?? 0, records.map(\.eventID).max() ?? 0)
            pending = [overflowRecord(eventID: eventID)]
            overflowed = true
        } else {
            pending.append(contentsOf: records)
        }
        lock.unlock()
    }

    func next() async -> [FileSystemEventRecord]? {
        await withCheckedContinuation { continuation in
            lock.lock()
            if cancelled {
                lock.unlock()
                continuation.resume(returning: nil)
            } else if !pending.isEmpty {
                let records = pending
                pending.removeAll(keepingCapacity: true)
                overflowed = false
                lock.unlock()
                continuation.resume(returning: records)
            } else {
                self.continuation = continuation
                lock.unlock()
            }
        }
    }

    func cancel() {
        lock.lock()
        cancelled = true
        pending.removeAll()
        let continuation = continuation
        self.continuation = nil
        lock.unlock()
        continuation?.resume(returning: nil)
    }

    func overflowRecord(eventID: UInt64) -> FileSystemEventRecord {
        FileSystemEventRecord(path: targetPath, eventID: eventID, flags: [.mustScanSubdirectories, .userDropped])
    }
}
