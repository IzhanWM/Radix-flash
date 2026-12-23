import CoreGraphics
import Foundation
import SwiftUI
import Testing

@testable import RadixCore

/// Compares a tree that Rust holds with a Swift copy of it, whose operations
/// all run in Swift. Needs the Rust library, as `RustScanEngineTests` does.
@Suite(.enabled(if: RustScanEngine.shared != nil))
struct RustTreeTests {
    /// Runs `body` with the root's path, the Rust tree and its Swift copy.
    private func withTrees(_ body: (String, FileTreeStore, FileTreeStore) async throws -> Void) async throws {
        let root = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: root) }
        for folder in ["a/deep/er", "b", "Sample.app/Contents"] {
            try FileManager.default.createDirectory(
                at: root.appending(path: folder), withIntermediateDirectories: true
            )
        }
        for (offset, path) in [
            "a/file10.dat", "a/file2.dat", "a/deep/Résumé.pdf", "a/deep/er/notes.txt", "b/video.mov",
            "Sample.app/Contents/binary", "top.txt"
        ].enumerated() {
            try Data(repeating: 1, count: (offset + 1) * 40_000).write(to: root.appending(path: path))
        }
        // Every other file is empty: the treemap groups those, while a disk block is enough for a tile.
        for offset in 0..<200 {
            try Data(repeating: 1, count: offset % 2).write(to: root.appending(path: "b/tiny\(offset)"))
        }
        // One file with two names: removing or leaving out one moves its size.
        try FileManager.default.linkItem(
            at: root.appending(path: "a/file2.dat"), to: root.appending(path: "b/linked.dat")
        )

        let engine = try #require(RustScanEngine.shared)
        let target = ScanTarget(url: root)
        var snapshot: ScanSnapshot?
        for try await event in engine.scan(
            target: target, options: ScanOptions(includeHiddenFiles: true), preservingBehaviorOf: target
        ) {
            if case .finished(let finished) = event { snapshot = finished }
        }
        let rust = try #require(snapshot?.treeStore)
        try #require(rust.rustTree != nil)
        let swift = try rust.materialized(cancellationCheck: {})
        try #require(swift.rustTree == nil)
        try await body(target.id, rust, swift)
    }

    private func expectSame(_ rust: FileTreeStore, _ swift: FileTreeStore) throws {
        #expect(rust.rustTree != nil && swift.rustTree == nil)
        #expect(rust.rootID == swift.rootID)
        #expect(rust.nodeCount == swift.nodeCount)
        let order = swift.indexedNodeIndices().compactMap { swift.node(at: $0)?.id }
        #expect(rust.indexedNodeIndices().compactMap { rust.node(at: $0)?.id } == order)
        for id in order {
            #expect(rust.node(id: id) == swift.node(id: id))
            #expect(rust.childIDs(of: id) == swift.childIDs(of: id))
            #expect(rust.parentID(of: id) == swift.parentID(of: id))
            #expect(rust.path(to: id).map(\.id) == swift.path(to: id).map(\.id))
        }
        #expect(rust.aggregateStats.totalAllocatedSize == swift.aggregateStats.totalAllocatedSize)
        #expect(rust.aggregateStats.totalLogicalSize == swift.aggregateStats.totalLogicalSize)
        #expect(rust.aggregateStats.fileCount == swift.aggregateStats.fileCount)
        #expect(rust.aggregateStats.directoryCount == swift.aggregateStats.directoryCount)
        #expect(rust.summarizedAllocations == swift.summarizedAllocations)
    }

    @Test
    func testReading() async throws {
        try await withTrees { _, rust, swift in
            try expectSame(rust, swift)
            #expect(rust.node(id: "/missing") == nil)
        }
    }

    @Test
    func testRemovingAndScoping() async throws {
        try await withTrees { root, rust, swift in
            let removed = [root + "/a/file2.dat", root + "/a/deep"]
            try expectSame(
                rust.removingSubtrees(rootedAt: removed, cancellationCheck: {}),
                swift.removingSubtrees(rootedAt: removed, cancellationCheck: {})
            )
            let folder = root + "/b"
            let rustScope = try #require(try rust.logicalScope(rootedAt: folder, cancellationCheck: {}))
            let swiftScope = try #require(try swift.logicalScope(rootedAt: folder, cancellationCheck: {}))
            #expect(rustScope.backingStorageID == rust.backingStorageID)
            try expectSame(rustScope, swiftScope)
            try expectSame(
                try #require(try rust.subtree(rootedAt: folder, cancellationCheck: {})),
                try #require(try swift.subtree(rootedAt: folder, cancellationCheck: {}))
            )
        }
    }

    @Test
    func testCancelling() async throws {
        try await withTrees { root, rust, _ in
            #expect(throws: CancellationError.self) {
                _ = try rust.logicalScope(rootedAt: root + "/b") { throw CancellationError() }
            }
        }
    }

    @Test
    func testSearching() async throws {
        let bigFiles = FileBrowserQuery(
            itemKind: .file, allocatedSize: FileBrowserAllocatedSizeFilter(relation: .atLeast, bytes: 100_000)
        )
        try await withTrees { root, rust, swift in
            for query in [
                FileBrowserQuery(text: "FILE"), FileBrowserQuery(text: "resume"),
                FileBrowserQuery(text: "a/deep"), bigFiles
            ] {
                for field in [
                    FileNodeTableComparator.Field.name, .allocatedSize, .itemKind, .descendantFileCount, .lastModified
                ] {
                    let sortOrder = [FileNodeTableComparator(field: field, order: .reverse)]
                    let hidden: Set<String> = [root + "/a/deep/er"]
                    let found = try await FileSearchService().search(
                        snapshotID: UUID(), treeStore: rust, query: query, sortOrder: sortOrder,
                        excludingSubtreesRootedAt: hidden
                    )
                    let expected = try await FileSearchService().search(
                        snapshotID: UUID(), treeStore: swift, query: query, sortOrder: sortOrder,
                        excludingSubtreesRootedAt: hidden
                    )
                    #expect(!expected.isEmpty)
                    #expect(found.map(\.id) == expected.map(\.id))
                }
            }
        }
    }

    @Test
    func testDiscardPileMarks() async throws {
        try await withTrees { root, rust, swift in
            func overlay(_ store: FileTreeStore) -> DiscardPileVisualizationOverlay {
                DiscardPileVisualizationOverlay(
                    renderedNodeIDs: [root, root + "/a", root + "/a/deep", root + "/b"],
                    renderedAggregateContainerNodeIDs: [root + "/b"],
                    queuedRootNodeIDs: [root + "/a/deep", root + "/b/tiny1"],
                    movingToTrashRootNodeIDs: [root + "/a/file2.dat"],
                    treeStore: DiskMapTreeStore(store)
                )
            }
            #expect(overlay(rust) == overlay(swift))
            #expect(!overlay(swift).queuedNodeIDs.isEmpty)
        }
    }

    @Test
    func testCharts() async throws {
        func isClose(_ lhs: Double, _ rhs: Double) -> Bool { abs(lhs - rhs) < 1e-9 }
        try await withTrees { root, rust, swift in
            let (rustStore, swiftStore) = (DiskMapTreeStore(rust), DiskMapTreeStore(swift))
            let size = CGSize(width: 900, height: 600)

            let tiles = try #require(try RustTree.treemapSegments(
                in: rustStore, rootID: root, depthLimit: 4, size: size, cancellationCheck: {}
            ))
            let expectedTiles = TreemapLayout.segments(in: swiftStore, rootID: root, depthLimit: 4, size: size)
            #expect(tiles.map(\.id) == expectedTiles.map(\.id))
            #expect(tiles.contains { $0.isAggregate })
            for (tile, expected) in zip(tiles, expectedTiles) {
                #expect(isClose(tile.rect.minX, expected.rect.minX) && isClose(tile.rect.minY, expected.rect.minY))
                #expect(isClose(tile.rect.width, expected.rect.width) && isClose(tile.rect.height, expected.rect.height))
                #expect(tile.colorToken == expected.colorToken)
                #expect(tile.nodeID == expected.nodeID && tile.label == expected.label)
                #expect(tile.totalSize == expected.totalSize && tile.depth == expected.depth)
                #expect(tile.containerNodeID == expected.containerNodeID)
                #expect(tile.groupedItemCount == expected.groupedItemCount)
                #expect(tile.showsContainerHeader == expected.showsContainerHeader)
            }

            let arcs = try #require(try RustTree.sunburstSegments(
                in: rustStore, rootID: root, depthLimit: 4, cancellationCheck: {}
            ))
            let expectedArcs = SunburstLayout.segments(in: swiftStore, rootID: root, depthLimit: 4)
            #expect(arcs.map(\.id) == expectedArcs.map(\.id))
            for (arc, expected) in zip(arcs, expectedArcs) {
                #expect(isClose(arc.startAngle.radians, expected.startAngle.radians))
                #expect(isClose(arc.endAngle.radians, expected.endAngle.radians))
                #expect(isClose(arc.innerRadius, expected.innerRadius) && isClose(arc.outerRadius, expected.outerRadius))
                #expect(arc.colorToken == expected.colorToken)
                #expect(arc.nodeID == expected.nodeID && arc.label == expected.label)
                #expect(arc.totalSize == expected.totalSize)
            }
        }
    }
}
