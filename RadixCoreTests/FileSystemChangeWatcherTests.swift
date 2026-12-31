import CoreServices
import Foundation
import Testing

@testable import RadixCore

struct FileSystemChangeWatcherTests {
    /// macOS reports `/private/tmp` for a folder that was scanned as `/tmp`. A folder inside a
    /// scanned disk is already called `/private/tmp`.
    @Test(.timeLimit(.minutes(1)), arguments: ["/tmp", "/private/tmp"])
    func watcherReportsChangesBelowTmpWithThePathsOfTheScan(parent: String) async throws {
        let rootPath = "\(parent)/radix-watcher-\(UUID().uuidString)"
        let root = URL(filePath: rootPath, directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: false)
        defer { try? FileManager.default.removeItem(at: root) }
        let checkpoint = try DarwinFileSystemEventHistoryProvider().currentCheckpoint(for: root)
        try Data([1]).write(to: root.appending(path: "new.dat"))

        for try await batch in DarwinFileSystemChangeWatcher(latency: 0.01).changes(for: root, since: checkpoint) {
            #expect(batch.allSatisfy { $0.path.hasPrefix(rootPath) })
            if batch.contains(where: { $0.path == rootPath + "/new.dat" }) { return }
        }
        throw WatcherTestError.streamEnded
    }

    @Test
    func mailboxOverflowPreservesUncertaintyAndResumesNormalDelivery() async {
        let buffer = FSEventChangeBuffer(targetURL: URL(filePath: "/scan"), eventLimit: 2)
        buffer.receive([
            FileSystemEventRecord(path: "/scan/a", eventID: 11, flags: .itemModified),
            FileSystemEventRecord(path: "/scan/b", eventID: 12, flags: .itemModified),
        ])
        buffer.receive([FileSystemEventRecord(path: "/scan/c", eventID: 13, flags: .itemModified)])
        buffer.receive([FileSystemEventRecord(path: "/scan/d", eventID: 14, flags: .itemModified)])

        let overflow = await buffer.next()
        #expect(overflow == [FileSystemEventRecord(path: "/scan", eventID: 14, flags: [.mustScanSubdirectories, .userDropped])])

        let subsequent = FileSystemEventRecord(path: "/scan/e", eventID: 15, flags: .itemModified)
        buffer.receive([subsequent])
        #expect(await buffer.next() == [subsequent])
        buffer.cancel()
        #expect(await buffer.next() == nil)
    }

    @Test
    func mailboxCancellationDiscardsPendingChanges() async {
        let buffer = FSEventChangeBuffer(targetURL: URL(filePath: "/scan"))
        buffer.receive([FileSystemEventRecord(path: "/scan/file", eventID: 11, flags: .itemModified)])
        buffer.cancel()
        #expect(await buffer.next() == nil)
    }

    @Test
    func invalidVolumeCheckpointFailsBeforeWatching() async throws {
        let root = try makeWatcherTestDirectory()
        defer { try? FileManager.default.removeItem(at: root) }
        let checkpoint = ScanIncrementalCheckpoint(volumeUUID: "a-different-volume", eventID: 1)

        do {
            for try await _ in DarwinFileSystemChangeWatcher().changes(for: root, since: checkpoint) {}
            Issue.record("Watcher accepted a checkpoint from a different volume")
        } catch FileSystemEventHistoryError.volumeChanged {
            // The scan's journal identity must match before replay begins.
        }
    }

    @Test(.timeLimit(.minutes(1)))
    func watcherReplaysCheckpointAndKeepsDeliveringLiveEvents() async throws {
        let root = try makeWatcherTestDirectory()
        defer { try? FileManager.default.removeItem(at: root) }
        let checkpoint = try DarwinFileSystemEventHistoryProvider().currentCheckpoint(for: root)
        let historicalFile = root.appending(path: "before-watching.dat")
        let liveFile = root.appending(path: "while-watching.dat")
        try Data([1]).write(to: historicalFile)
        let stream = DarwinFileSystemChangeWatcher(latency: 0.01).changes(for: root, since: checkpoint)

        var foundHistoricalFile = false
        for try await batch in stream {
            if batch.contains(where: { $0.path == historicalFile.path && $0.flags.contains(.itemCreated) }) {
                if !foundHistoricalFile {
                    foundHistoricalFile = true
                    try Data([2]).write(to: liveFile)
                }
            }
            if foundHistoricalFile,
               batch.contains(where: { $0.path == liveFile.path && $0.flags.contains(.itemCreated) }) {
                return
            }
        }
        throw WatcherTestError.streamEnded
    }

    @Test
    @MainActor
    func cancellingActiveLiveIterationStopsWaiting() async throws {
        let root = try makeWatcherTestDirectory()
        defer { try? FileManager.default.removeItem(at: root) }
        let file = root.appending(path: "before-cancellation.dat")
        let stream = DarwinFileSystemChangeWatcher(latency: 0.01).changes(for: root, since: nil)
        var receivedFile = false
        var finished = false
        let consumer = Task {
            defer { finished = true }
            do {
                for try await batch in stream {
                    if batch.contains(where: { $0.path == file.path && $0.flags.contains(.itemCreated) }) {
                        receivedFile = true
                    }
                }
            } catch is CancellationError {
                // Both normal end-of-stream and cancellation are valid endings.
            }
        }
        defer { consumer.cancel() }
        try Data([1]).write(to: file)
        try await waitUntil("live iteration received a file event") { receivedFile || finished }
        if finished {
            try await consumer.value
            throw WatcherTestError.streamEnded
        }
        consumer.cancel()
        try await waitUntil("cancelled live iteration completes") { finished }
        try await consumer.value
    }
}

private enum WatcherTestError: Error {
    case streamEnded
}

private func makeWatcherTestDirectory() throws -> URL {
    let packageRoot = URL(filePath: #filePath).deletingLastPathComponent().deletingLastPathComponent()
    let root = packageRoot.appending(path: ".build/radix-watcher-\(UUID().uuidString)", directoryHint: .isDirectory)
    try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
    return root
}
