import Foundation
import Testing

@testable import RadixCore

/// The bridge to the engine, compared with what the app still does with trees
/// that Swift holds.
@Suite(.enabled(if: RustScanEngine.shared != nil))
struct RustScanEngineTests {
    private func snapshot(
        from stream: AsyncThrowingStream<ScanProgressEvent, Error>
    ) async throws -> ScanSnapshot {
        var result: ScanSnapshot?
        for try await event in stream {
            if case .finished(let snapshot) = event { result = snapshot }
        }
        return try #require(result)
    }

    private func summary(_ tree: FileTreeStore) -> [String] {
        tree.indexedNodeIndices().compactMap(tree.node(at:)).map { node in
            "\(node.id) \(node.allocatedSize) \(node.logicalSize) \(node.descendantFileCount) \(node.linkCount)"
        }
    }

    /// A scan of two folders, one of them changed afterwards.
    private func withChangedScan(
        _ body: (ScanSnapshot, FileSystemEventHistory) async throws -> Void
    ) async throws {
        let root = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: root) }
        for folder in ["kept", "changed"] {
            let url = root.appending(path: folder, directoryHint: .isDirectory)
            try FileManager.default.createDirectory(at: url, withIntermediateDirectories: true)
            try Data(repeating: 1, count: 50_000).write(to: url.appending(path: "file.dat"))
        }
        let engine = try #require(RustScanEngine.shared)
        let target = ScanTarget(url: root)
        let baseline = try await snapshot(from: engine.scan(
            target: target, options: ScanOptions(includeHiddenFiles: true), preservingBehaviorOf: target
        ))
        let since = ScanIncrementalCheckpoint(volumeUUID: "test", eventID: 1)
        let folder = root.appending(path: "changed")
        try FileManager.default.removeItem(at: folder.appending(path: "file.dat"))
        try Data(repeating: 1, count: 90_000).write(to: folder.appending(path: "new.dat"))
        let event = FileSystemEventRecord(
            path: target.id + "/changed/new.dat", eventID: 2, flags: [.itemCreated, .itemIsFile]
        )
        try await body(baseline, FileSystemEventHistory(
            since: since, through: ScanIncrementalCheckpoint(volumeUUID: "test", eventID: 3), events: [event]
        ))
    }

    @Test
    func testRescanMatchesFullScan() async throws {
        try await withChangedScan { baseline, history in
            let options = ScanOptions(includeHiddenFiles: true)
            let outcome = try await IncrementalRescan.outcome(
                baseline: baseline,
                options: options,
                history: history,
                relistingDirectoryPaths: [],
                filesOpenForWriting: nil,
                reportProgress: { _ in }
            )
            guard case .updated(let tree, _) = outcome else {
                Issue.record("Unexpected outcome: \(outcome)")
                return
            }
            let expected = try await self.snapshot(from: ScanEngine().scan(target: baseline.target, options: options))
            #expect(summary(tree) == summary(expected.treeStore))
        }
    }

    @Test
    func testCheckpointNamesTheVolume() throws {
        let engine = try #require(RustScanEngine.shared)
        let folder = FileManager.default.homeDirectoryForCurrentUser
        let checkpoint = try engine.checkpoint(for: folder)
        #expect(UUID(uuidString: checkpoint.volumeUUID) != nil)
        #expect(checkpoint.eventID > 0)
    }

    @Test
    func testExpandingAndReplacingAFolder() async throws {
        try await withChangedScan { baseline, _ in
            let folder = ScanTarget(
                scannedFolder: baseline.target.url.appending(path: "changed", directoryHint: .isDirectory)
            )
            let expanded = try await snapshot(from: ScanEngine().scan(
                target: folder,
                options: ScanOptions(includeHiddenFiles: true),
                preservingBehaviorOf: baseline.target,
                materialization: .expandFully
            ))
            let identity = try #require(expanded.root.fileIdentity)
            #expect(expanded.expandedDirectories[folder.id]?.contains(identity) == true)

            let path = baseline.target.id + "/changed"
            let updated = try #require(try baseline.replacingNode(
                id: path, with: expanded.treeStore, cancellation: ParallelCancellation()
            ))
            let expected = try await snapshot(from: ScanEngine().scan(
                target: baseline.target, options: ScanOptions(includeHiddenFiles: true)
            ))
            #expect(summary(updated.treeStore) == summary(expected.treeStore))
            #expect(try baseline.replacingNode(
                id: "/missing", with: expanded.treeStore, cancellation: ParallelCancellation()
            ) == nil)
        }
    }

    @Test
    func testMissingFolderFails() async throws {
        let engine = try #require(RustScanEngine.shared)
        let target = ScanTarget(url: URL(filePath: "/radix-missing-\(UUID().uuidString)", directoryHint: .isDirectory))
        await #expect(throws: (any Error).self) {
            _ = try await snapshot(
                from: engine.scan(target: target, options: ScanOptions(), preservingBehaviorOf: target)
            )
        }
    }
}
