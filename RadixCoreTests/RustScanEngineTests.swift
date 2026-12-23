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

    /// The same scan with its tree in Swift, as those that tests make.
    private func inSwift(_ snapshot: ScanSnapshot) throws -> ScanSnapshot {
        let tree = try snapshot.treeStore.materialized(cancellationCheck: {})
        return snapshot.replacingTree(with: tree, warnings: snapshot.scanWarnings)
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
            #expect(tree.rustTree != nil)
            let expected = try await self.snapshot(from: ScanEngine().scan(target: baseline.target, options: options))
            #expect(summary(tree) == summary(expected.treeStore))
        }
    }

    /// Only Rust can rescan, so a tree it does not hold needs a full scan.
    @Test
    func testRescanOfATreeInSwiftReadsEverything() async throws {
        try await withChangedScan { baseline, history in
            let outcome = try await IncrementalRescan.outcome(
                baseline: inSwift(baseline), options: ScanOptions(includeHiddenFiles: true), history: history,
                relistingDirectoryPaths: [], filesOpenForWriting: nil, reportProgress: { _ in }
            )
            guard case .needsFullScan = outcome else {
                Issue.record("Unexpected outcome: \(outcome)")
                return
            }
        }
    }

    @Test
    func testComparisonsMatch() async throws {
        try await withChangedScan { before, _ in
            let after = try await snapshot(from: ScanEngine().scan(
                target: before.target, options: ScanOptions(includeHiddenFiles: true)
            ))
            let rust = try await ScanComparisonService().compare(before: before, after: after)
            let swift = try await ScanComparisonService().compare(before: inSwift(before), after: inSwift(after))
            #expect(swift.rows.map(\.kind) == [.added, .removed])
            #expect(rust.rows == swift.rows)
            #expect(rust.summary == swift.summary)
            #expect(rust.changeTree == swift.changeTree)
        }
    }

    /// Each engine must open what the other saved.
    @Test
    func testSavedScansMatch() async throws {
        try await withChangedScan { baseline, _ in
            let folder = try makeTemporaryDirectory()
            defer { try? FileManager.default.removeItem(at: folder) }
            // Swift reads whatever has its phases measured.
            let swiftService = ScanArchiveService(importProfileReporter: { _, _ in })
            let swiftBaseline = try inSwift(baseline)
            for (name, snapshot) in [("Rust", baseline), ("Swift", swiftBaseline)] {
                let url = folder.appending(path: "\(name).radixscan", directoryHint: .isDirectory)
                _ = try await ScanArchiveService().export(
                    snapshot: snapshot, to: url, options: .init(appVersion: "Tests")
                )
                let rust = try await ScanArchiveService().importSnapshot(from: url).snapshot
                let swift = try await swiftService.importSnapshot(from: url).snapshot
                #expect(rust.treeStore.rustTree != nil && swift.treeStore.rustTree == nil)
                for imported in [rust, swift] {
                    #expect(imported.id == baseline.id && imported.target.id == baseline.target.id)
                    #expect(imported.scanOptions == baseline.scanOptions)
                    #expect(summary(imported.treeStore) == summary(baseline.treeStore))
                }
                let preview = try await ScanArchiveService().previewSnapshot(from: url)
                #expect(preview.nodeCount == baseline.treeStore.nodeCount)
                #expect(preview.appVersion == "Tests")
            }
        }
    }

    @Test
    func testCapacityEntriesMatch() async throws {
        try await withChangedScan { baseline, _ in
            let target = ScanTarget(
                id: baseline.target.id, url: baseline.target.url, displayName: "Disk", kind: .volume
            )
            var stores = (rust: baseline.treeStore, swift: try inSwift(baseline).treeStore)
            // Adds the entry, changes it and removes it again.
            for used in [2_000_000_000, 3_000_000_000, 0] as [Int64] {
                let capacity = VolumeCapacitySnapshot(totalCapacity: used, availableCapacity: 0)
                func reconciled(_ store: FileTreeStore) -> FileTreeStore {
                    VolumeCapacityAccounting.reconciledStore(
                        store, target: target, capacity: capacity, hasActiveExclusions: false
                    )
                }
                stores = (reconciled(stores.rust), reconciled(stores.swift))
                #expect(stores.rust.rustTree != nil && stores.swift.rustTree == nil)
                #expect(summary(stores.rust) == summary(stores.swift))
            }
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
            #expect(expanded.treeStore.rustTree != nil)
            let identity = try #require(expanded.root.fileIdentity)
            #expect(expanded.expandedDirectories[folder.id]?.contains(identity) == true)

            let path = baseline.target.id + "/changed"
            let rust = try #require(try baseline.replacingNode(
                id: path, with: expanded.treeStore, cancellation: ParallelCancellation()
            ))
            let swift = try #require(try inSwift(baseline).replacingNode(
                id: path, with: inSwift(expanded).treeStore, cancellation: ParallelCancellation()
            ))
            #expect(rust.treeStore.rustTree != nil && swift.treeStore.rustTree == nil)
            #expect(summary(rust.treeStore) == summary(swift.treeStore))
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
