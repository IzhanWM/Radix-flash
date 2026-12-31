import Foundation
import Testing

@testable import RadixCore

struct FileTreeStoreTests {
    @Test
    func testRepairingMaterializedDirectoryTotalsSaturatesOverflow() {
        let first = makeFileNode(id: "/root/first.bin", name: "first.bin", size: .max)
        let second = makeFileNode(id: "/root/second.bin", name: "second.bin", size: 1)
        let staleRoot = makeDirectoryNode(id: "/root", name: "root", children: [])

        let store = FileTreeStore(
            rootID: staleRoot.id,
            nodesByID: [
                staleRoot.id: staleRoot,
                first.id: first,
                second.id: second,
            ],
            childIDsByID: [staleRoot.id: [first.id, second.id]]
        )

        #expect(store.root.allocatedSize == Int64.max)
        #expect(store.root.logicalSize == Int64.max)
        #expect(store.root.descendantFileCount == 2)
    }

    @Test
    func testComputedAggregateFileCountSaturatesOverflow() {
        let summarized = FileNodeRecord(
            id: "/root/summarized",
            url: URL(filePath: "/root/summarized", directoryHint: .isDirectory),
            name: "summarized",
            isDirectory: true,
            isSymbolicLink: false,
            allocatedSize: 0,
            logicalSize: 0,
            descendantFileCount: .max,
            lastModified: nil,
            isPackage: false,
            isAccessible: true,
            isSelfAccessible: true,
            isSynthetic: false,
            isAutoSummarized: true
        )
        let file = makeFileNode(id: "/root/file.bin", name: "file.bin", size: 1)
        let root = makeDirectoryNode(id: "/root", name: "root", children: [])
        let store = FileTreeStore(root: root, childrenByID: [root.id: [summarized, file]])

        #expect(store.aggregateStats.fileCount == Int.max)
    }

    @Test
    func testComputedAggregateCountsHybridPackageSummaryOnce() {
        let summarizedPackage = FileNodeRecord(
            id: "/root/Hybrid.pkg",
            url: URL(filePath: "/root/Hybrid.pkg", directoryHint: .isDirectory),
            name: "Hybrid.pkg",
            isDirectory: true,
            isSymbolicLink: false,
            allocatedSize: 100,
            logicalSize: 100,
            descendantFileCount: 7,
            lastModified: nil,
            isPackage: true,
            isAccessible: true,
            isSelfAccessible: true,
            isSynthetic: false,
            isAutoSummarized: true
        )

        let store = FileTreeStore(root: summarizedPackage)

        #expect(store.aggregateStats.fileCount == 7)
        #expect(store.aggregateStats.directoryCount == 1)

        let file = makeFileNode(id: "/root/Hybrid.pkg/file.bin", name: "file.bin", size: 10)
        let expandedStore = FileTreeStore(
            root: summarizedPackage,
            childrenByID: [summarizedPackage.id: [file]]
        )

        #expect(expandedStore.root.isPackage)
        #expect(expandedStore.root.isAutoSummarized)
        #expect(expandedStore.aggregateStats.fileCount == 1)
        #expect(expandedStore.aggregateStats.directoryCount == 1)
    }

    @Test
    func testPathAndAncestorLookup() {
        let leaf = makeFileNode(id: "/root/folder/file.txt", name: "file.txt", size: 12)
        let folder = makeDirectoryNode(id: "/root/folder", name: "folder", children: [leaf])
        let root = makeDirectoryNode(id: "/root", name: "root", children: [folder])
        let store = FileTreeStore(
            root: root,
            childrenByID: [
                root.id: [folder],
                folder.id: [leaf],
            ])

        #expect(store.path(to: leaf.id).map(\.name) == ["root", "folder", "file.txt"])
        #expect(store.isAncestor(root.id, of: leaf.id))
        #expect(store.isAncestor(folder.id, of: leaf.id))
        #expect(!(store.isAncestor(leaf.id, of: folder.id)))
        #expect(store.parent(of: leaf.id)?.id == folder.id)
    }

    @Test
    func testTopLevelNodeIDsDropsDescendantsOfQueuedParents() {
        let leaf = makeFileNode(id: "/root/folder/file.txt", name: "file.txt", size: 12)
        let folder = makeDirectoryNode(id: "/root/folder", name: "folder", children: [leaf])
        let sibling = makeFileNode(id: "/root/sibling.txt", name: "sibling.txt", size: 4)
        let root = makeDirectoryNode(id: "/root", name: "root", children: [folder, sibling])
        let store = FileTreeStore(
            root: root,
            childrenByID: [
                root.id: [folder, sibling],
                folder.id: [leaf],
            ])

        #expect(store.topLevelNodeIDs(from: [leaf.id, folder.id, sibling.id, folder.id]) == [folder.id, sibling.id])
    }

    @Test
    func testPreparedNodeSetPreservesMissingSiblingAndNestedSemantics() {
        let leaf = makeFileNode(id: "/root/folder/file.txt", name: "file.txt", size: 12)
        let folder = makeDirectoryNode(id: "/root/folder", name: "folder", children: [leaf])
        let sibling = makeFileNode(id: "/root/sibling.txt", name: "sibling.txt", size: 4)
        let root = makeDirectoryNode(id: "/root", name: "root", children: [folder, sibling])
        let store = FileTreeStore(
            root: root,
            childrenByID: [
                root.id: [folder, sibling],
                folder.id: [leaf],
            ])

        let prepared = store.preparedNodeSet(for: [folder.id, "/missing"])

        #expect(store.isNodeOrDescendant(folder.id, of: prepared))
        #expect(store.isNodeOrDescendant(leaf.id, of: prepared))
        #expect(!(store.isNodeOrDescendant(root.id, of: prepared)))
        #expect(!(store.isNodeOrDescendant(sibling.id, of: prepared)))
        #expect(!(store.isNodeOrDescendant("/missing", of: prepared)))
    }

    @Test
    func testTopLevelNodeIDsHandlesLargeSiblingBatchWithoutDroppingNodes() {
        let siblings = (0..<10_000).map { index in
            makeFileNode(
                id: "/root/file-\(index).txt",
                name: "file-\(index).txt",
                size: Int64(index)
            )
        }
        let root = makeDirectoryNode(id: "/root", name: "root", children: siblings)
        let store = FileTreeStore(root: root, childrenByID: [root.id: siblings])

        let result = store.topLevelNodeIDs(from: siblings.map(\.id))

        #expect(result == siblings.map(\.id))
    }

    @Test
    func testRemovingSubtreesRemovesQueuedParentsAndRepairsTotals() throws {
        let leaf = makeFileNode(id: "/root/folder/file.txt", name: "file.txt", size: 12)
        let folder = makeDirectoryNode(id: "/root/folder", name: "folder", children: [leaf])
        let sibling = makeFileNode(id: "/root/sibling.txt", name: "sibling.txt", size: 4)
        let root = makeDirectoryNode(id: "/root", name: "root", children: [folder, sibling])
        let store = FileTreeStore(
            root: root,
            childrenByID: [
                root.id: [folder, sibling],
                folder.id: [leaf],
            ])

        let updatedStore = try store.removingSubtrees(rootedAt: [leaf.id, folder.id], cancellationCheck: {})

        #expect(updatedStore.node(id: folder.id) == nil)
        #expect(updatedStore.node(id: leaf.id) == nil)
        #expect(updatedStore.children(of: root.id).map(\.id) == [sibling.id])
        #expect(updatedStore.root.allocatedSize == sibling.allocatedSize)
        #expect(updatedStore.root.descendantFileCount == 1)
        #expect(updatedStore.aggregateStats.fileCount == 1)
        #expect(updatedStore.aggregateStats.directoryCount == 1)
    }

    @Test
    func testRemovingSubtreesRootReturnsEmptyRootStore() throws {
        let child = makeFileNode(id: "/root/child.txt", name: "child.txt", size: 12)
        let root = makeDirectoryNode(id: "/root", name: "root", children: [child])
        let store = FileTreeStore(root: root, childrenByID: [root.id: [child]])

        let updatedStore = try store.removingSubtrees(rootedAt: [root.id], cancellationCheck: {})

        #expect(updatedStore.root.id == root.id)
        #expect(updatedStore.root.allocatedSize == 0)
        #expect(updatedStore.root.descendantFileCount == 0)
        #expect(updatedStore.children(of: root.id).isEmpty)
        #expect(updatedStore.aggregateStats.fileCount == 0)
    }

    @Test
    func testRemovingSubtreesRepairsAndResortsSharedAncestors() throws {
        let retained = makeFileNode(id: "/root/folder/retained.bin", name: "retained.bin", size: 1)
        let removed = makeFileNode(id: "/root/folder/removed.bin", name: "removed.bin", size: 99)
        let folder = makeDirectoryNode(id: "/root/folder", name: "folder", children: [removed, retained])
        let sibling = makeFileNode(id: "/root/sibling.bin", name: "sibling.bin", size: 50)
        let unrelated = makeFileNode(id: "/root/unrelated.bin", name: "unrelated.bin", size: 4)
        let root = makeDirectoryNode(id: "/root", name: "root", children: [folder, sibling, unrelated])
        let store = FileTreeStore(
            root: root,
            childrenByID: [
                root.id: [folder, sibling, unrelated],
                folder.id: [removed, retained],
            ])

        let updatedStore = try store.removingSubtrees(rootedAt: [removed.id, unrelated.id], cancellationCheck: {})

        #expect(updatedStore.children(of: folder.id).map(\.id) == [retained.id])
        #expect(updatedStore.children(of: root.id).map(\.id) == [sibling.id, folder.id])
        #expect(updatedStore.indexedNodeIDs() == [root.id, sibling.id, folder.id, retained.id])
        #expect(updatedStore.node(id: folder.id)?.allocatedSize == 1)
        #expect(updatedStore.root.allocatedSize == 51)
        #expect(updatedStore.aggregateStats.totalAllocatedSize == 51)
        #expect(updatedStore.aggregateStats.fileCount == 2)
    }

    @Test
    func testLogicalScopeRemovalRepairsOrderAndTraversal() throws {
        let retained = makeFileNode(id: "/root/folder/retained.bin", name: "retained.bin", size: 1)
        let removed = makeFileNode(id: "/root/folder/removed.bin", name: "removed.bin", size: 99)
        let folder = makeDirectoryNode(id: "/root/folder", name: "folder", children: [removed, retained])
        let sibling = makeFileNode(id: "/root/sibling.bin", name: "sibling.bin", size: 50)
        let root = makeDirectoryNode(id: "/root", name: "root", children: [folder, sibling])
        let store = FileTreeStore(
            root: root,
            childrenByID: [
                root.id: [folder, sibling],
                folder.id: [removed, retained],
            ])
        let scope = try #require(store.logicalScope(rootedAt: root.id))
        let materializedScope = scope.rebuilt()

        let expected = try materializedScope.removingSubtrees(rootedAt: [removed.id], cancellationCheck: {})
        let updatedStore = try scope.removingSubtrees(rootedAt: [removed.id], cancellationCheck: {})

        assertEquivalent(updatedStore, expected)
        #expect(updatedStore.childIDs(of: root.id) == [sibling.id, folder.id])
        #expect(updatedStore.indexedNodeIDs() == [root.id, sibling.id, folder.id, retained.id])
    }

    @Test
    func testRemovingSubtreesResortsMultipleChangedBranches() throws {
        let firstRetained = makeFileNode(
            id: "/root/first/retained.bin",
            name: "retained.bin",
            size: 10
        )
        let firstRemoved = makeFileNode(
            id: "/root/first/removed.bin",
            name: "removed.bin",
            size: 90
        )
        let secondRetained = makeFileNode(
            id: "/root/second/retained.bin",
            name: "retained.bin",
            size: 80
        )
        let secondRemoved = makeFileNode(
            id: "/root/second/removed.bin",
            name: "removed.bin",
            size: 10
        )
        let first = makeDirectoryNode(
            id: "/root/first",
            name: "first",
            children: [firstRemoved, firstRetained]
        )
        let second = makeDirectoryNode(
            id: "/root/second",
            name: "second",
            children: [secondRetained, secondRemoved]
        )
        let sibling = makeFileNode(id: "/root/sibling.bin", name: "sibling.bin", size: 50)
        let root = makeDirectoryNode(
            id: "/root",
            name: "root",
            children: [first, second, sibling]
        )
        let store = FileTreeStore(
            root: root,
            childrenByID: [
                root.id: [first, second, sibling],
                first.id: [firstRemoved, firstRetained],
                second.id: [secondRetained, secondRemoved],
            ])

        let updatedStore = try store.removingSubtrees(
            rootedAt: [firstRemoved.id, secondRemoved.id], cancellationCheck: {}
        )

        #expect(updatedStore.childIDs(of: root.id) == [second.id, sibling.id, first.id])
        #expect(updatedStore.root.allocatedSize == 140)
        #expect(updatedStore.aggregateStats.fileCount == 3)
    }

    @Test
    func testRemovingSubtreeSaturatesAncestorTotalsAndRepairsAccessibility() throws {
        let maximum = makeFileNode(id: "/root/maximum.bin", name: "maximum.bin", size: .max)
        let tiny = makeFileNode(id: "/root/tiny.bin", name: "tiny.bin", size: 1)
        let inaccessible = makeFileNode(
            id: "/root/inaccessible.bin",
            name: "inaccessible.bin",
            size: 10,
            isAccessible: false
        )
        let staleRoot = makeDirectoryNode(id: "/root", name: "root", children: [])
        let store = FileTreeStore(
            rootID: staleRoot.id,
            nodesByID: [
                staleRoot.id: staleRoot,
                maximum.id: maximum,
                tiny.id: tiny,
                inaccessible.id: inaccessible,
            ],
            childIDsByID: [staleRoot.id: [maximum.id, inaccessible.id, tiny.id]]
        )

        let updatedStore = try store.removingSubtrees(rootedAt: [inaccessible.id], cancellationCheck: {})

        #expect(updatedStore.root.allocatedSize == Int64.max)
        #expect(updatedStore.root.logicalSize == Int64.max)
        #expect(updatedStore.root.descendantFileCount == 2)
        #expect(updatedStore.root.isAccessible)
        #expect(updatedStore.aggregateStats.accessibleItemCount == 3)
        #expect(updatedStore.aggregateStats.inaccessibleItemCount == 0)
    }

    @Test
    func testLogicalScopeRemovalRepairsAggregateAccessibility() throws {
        let accessible = makeFileNode(
            id: "/root/accessible.bin",
            name: "accessible.bin",
            size: 1
        )
        let inaccessible = makeFileNode(
            id: "/root/folder/inaccessible.bin",
            name: "inaccessible.bin",
            size: 1,
            isAccessible: false
        )
        let folder = makeDirectoryNode(
            id: "/root/folder",
            name: "folder",
            children: [inaccessible],
            isAccessible: false,
            isSelfAccessible: true
        )
        let root = makeDirectoryNode(
            id: "/root",
            name: "root",
            children: [folder, accessible],
            isAccessible: false,
            isSelfAccessible: true
        )
        let store = FileTreeStore(
            root: root,
            childrenByID: [
                root.id: [folder, accessible],
                folder.id: [inaccessible],
            ])
        let scope = try #require(store.logicalScope(rootedAt: root.id))
        let materializedScope = scope.rebuilt()

        let expected = try materializedScope.removingSubtrees(rootedAt: [inaccessible.id], cancellationCheck: {})
        let updatedStore = try scope.removingSubtrees(rootedAt: [inaccessible.id], cancellationCheck: {})

        assertEquivalent(updatedStore, expected)
        #expect(updatedStore.root.isAccessible)
        #expect(try #require(updatedStore.node(id: folder.id)).isAccessible)
        #expect(updatedStore.aggregateStats.accessibleItemCount == 3)
        #expect(updatedStore.aggregateStats.inaccessibleItemCount == 0)
        #expect(
            updatedStore.aggregateStats.accessibleItemCount + updatedStore.aggregateStats.inaccessibleItemCount
                == updatedStore.nodeCount)
    }

    private enum SubtreeOperation: CaseIterable {
        case remove, scope
    }

    @Test(arguments: SubtreeOperation.allCases)
    private func testWideSubtreeWorkRemainsCancellable(operation: SubtreeOperation) throws {
        let folderID = "/root/folder"
        func store(childCount: Int) -> FileTreeStore {
            let children = (0..<childCount).map { index in
                makeFileNode(id: "\(folderID)/item-\(index).bin", name: "item-\(index).bin", size: 1)
            }
            let folder = makeDirectoryNode(id: folderID, name: "folder", children: children)
            let root = makeDirectoryNode(id: "/root", name: "root", children: [folder])
            return FileTreeStore(root: root, childrenByID: [root.id: [folder], folderID: children])
        }
        func perform(on tree: FileTreeStore, probe: CancellationProbe) throws -> FileTreeStore? {
            switch operation {
            case .remove: try tree.removingSubtrees(rootedAt: [folderID], cancellationCheck: probe.check)
            case .scope: try tree.logicalScope(rootedAt: folderID, cancellationCheck: probe.check)
            }
        }

        let baseline = CancellationProbe(throwOnCheck: .max)
        _ = try #require(try perform(on: store(childCount: 1), probe: baseline))
        let wide = store(childCount: 1_024)
        let cancellation = CancellationProbe(throwOnCheck: baseline.checkCount + 1)
        #expect(throws: CancellationError.self) {
            try perform(on: wide, probe: cancellation)
        }
        #expect(wide.childIDs(of: folderID).count == 1_024)
    }

    @Test(arguments: [false, true])
    func testWideRemovalHonorsCancellationWithoutChangingSource(scoped: Bool) throws {
        let children = (0..<1_025).map { index in
            makeFileNode(
                id: "/root/item-\(index).bin",
                name: "item-\(index).bin",
                size: 1
            )
        }
        let root = makeDirectoryNode(id: "/root", name: "root", children: children)
        let store = FileTreeStore(root: root, childrenByID: [root.id: children])
        let scope = try #require(scoped ? store.logicalScope(rootedAt: root.id) : store)
        let completed = CancellationProbe(throwOnCheck: .max)
        let removed = try scope.removingSubtrees(rootedAt: [children[512].id], cancellationCheck: completed.check)
        #expect(removed.nodeCount == children.count)
        #expect(removed.childIDs(of: root.id) == children.filter { $0.id != children[512].id }.map(\.id))
        for poll in [1, max(1, completed.checkCount / 2), max(1, completed.checkCount)] {
            let cancelled = CancellationProbe(throwOnCheck: poll)
            #expect(throws: CancellationError.self) {
                try scope.removingSubtrees(rootedAt: [children[512].id], cancellationCheck: cancelled.check)
            }
            #expect(scope.childIDs(of: root.id) == children.map(\.id))
            #expect(scope.nodeCount == children.count + 1)
            #expect(scope.root.allocatedSize == root.allocatedSize)
            #expect(store.childIDs(of: root.id) == children.map(\.id))
        }
    }

    @Test
    func testWideTreeChildMapDoesNotReserveOneEntryPerChild() {
        let children = (0..<1_024).map { index in
            makeFileNode(
                id: "/root/item-\(index).txt",
                name: "item-\(index).txt",
                size: 1
            )
        }
        let root = makeDirectoryNode(id: "/root", name: "root", children: children)
        let store = FileTreeStore(root: root, childrenByID: [root.id: children])

        let childMap = store.childIDsByID

        #expect(childMap[root.id] == children.map(\.id))
        #expect(childMap.count == 1)
        #expect(childMap.capacity < children.count)
    }

    @Test
    func testEmptyStoreFallsBackToRootPath() {
        let root = makeDirectoryNode(id: "/root", name: "root", children: [])
        let store = FileTreeStore(root: root)

        #expect(store.path(to: nil).map(\.id) == [root.id])
        #expect(store.children(of: nil).count == 0)
    }

    @Test
    func testUnknownNodeFallsBackToRootPath() {
        let child = makeFileNode(id: "/root/child.txt", name: "child.txt", size: 12)
        let root = makeDirectoryNode(id: "/root", name: "root", children: [child])
        let store = FileTreeStore(root: root, childrenByID: [root.id: [child]])

        #expect(store.path(to: "/root/missing").map(\.id) == [root.id])
        #expect(store.node(id: "/root/missing") == nil)
        #expect(store.parent(of: "/root/missing") == nil)
    }

    @Test
    func testChildrenPrefixPreservesOrderAndLimit() {
        let children = (0..<6).map { index in
            makeFileNode(id: "/root/item-\(index).txt", name: "item-\(index).txt", size: Int64(10 - index))
        }
        let root = makeDirectoryNode(id: "/root", name: "root", children: children)
        let store = FileTreeStore(root: root, childrenByID: [root.id: children])

        #expect(store.childrenPrefix(of: root.id, maxCount: 3).map(\.id) == children.prefix(3).map(\.id))
        #expect(store.childrenPrefix(of: root.id, maxCount: 99).count == children.count)
        #expect(store.childrenPrefix(of: root.id, maxCount: 0).isEmpty)
    }

    @Test
    func testChildrenByIDInitializerDropsLaterDuplicateNodeIDs() {
        let kept = makeFileNode(id: "/root/duplicate.txt", name: "kept.txt", size: 5)
        let dropped = makeFileNode(id: kept.id, name: "dropped.txt", size: 50)
        let root = makeDirectoryNode(id: "/root", name: "root", children: [kept, dropped])
        let store = FileTreeStore(
            root: root,
            childrenByID: [
                root.id: [kept, dropped]
            ])

        #expect(store.children(of: root.id).map(\.name) == ["kept.txt"])
        #expect(store.node(id: kept.id)?.name == "kept.txt")
        #expect(store.parent(of: kept.id)?.id == root.id)
        #expect(store.indexedNodeIDs() == [root.id, kept.id])
        #expect(store.root.allocatedSize == kept.allocatedSize)
        #expect(store.root.logicalSize == kept.logicalSize)
        #expect(store.root.descendantFileCount == 1)
        #expect(store.aggregateStats.totalAllocatedSize == kept.allocatedSize)
        #expect(store.aggregateStats.fileCount == 1)
    }

    @Test
    func testChildrenByIDInitializerRepairsNestedDuplicateTotals() {
        let shared = makeFileNode(id: "/root/shared.txt", name: "shared.txt", size: 12)
        let folder = makeDirectoryNode(id: "/root/folder", name: "folder", children: [shared])
        let root = makeDirectoryNode(id: "/root", name: "root", children: [shared, folder])

        let store = FileTreeStore(
            root: root,
            childrenByID: [
                root.id: [shared, folder],
                folder.id: [shared],
            ])

        #expect(Set(store.children(of: root.id).map(\.id)) == Set([shared.id, folder.id]))
        #expect(store.children(of: folder.id).isEmpty)
        #expect(store.node(id: folder.id)?.allocatedSize == 0)
        #expect(store.node(id: folder.id)?.logicalSize == 0)
        #expect(store.node(id: folder.id)?.descendantFileCount == 0)
        #expect(store.root.allocatedSize == shared.allocatedSize)
        #expect(store.root.logicalSize == shared.logicalSize)
        #expect(store.root.descendantFileCount == 1)
        #expect(store.aggregateStats.totalAllocatedSize == shared.allocatedSize)
        #expect(store.aggregateStats.fileCount == 1)
    }

    @Test
    func testChildrenByIDInitializerRepairsAccessibilityAfterDroppingDuplicates() {
        let kept = makeFileNode(id: "/root/duplicate.txt", name: "kept.txt", size: 5)
        let dropped = makeFileNode(id: kept.id, name: "dropped.txt", size: 50, isAccessible: false)
        let root = makeDirectoryNode(
            id: "/root",
            name: "root",
            children: [kept, dropped],
            isAccessible: false,
            isSelfAccessible: true
        )

        let store = FileTreeStore(
            root: root,
            childrenByID: [
                root.id: [kept, dropped]
            ])

        #expect(store.root.isAccessible)
        #expect(store.aggregateStats.accessibleItemCount == 2)
        #expect(store.aggregateStats.inaccessibleItemCount == 0)
    }

    @Test
    func testChildrenByIDInitializerPreservesSelfInaccessibleDirectoryAfterDroppingDuplicates() {
        let kept = makeFileNode(id: "/root/duplicate.txt", name: "kept.txt", size: 5)
        let dropped = makeFileNode(id: kept.id, name: "dropped.txt", size: 50, isAccessible: false)
        let root = makeDirectoryNode(id: "/root", name: "root", children: [kept, dropped], isAccessible: false)

        let store = FileTreeStore(
            root: root,
            childrenByID: [
                root.id: [kept, dropped]
            ])

        #expect(!(store.root.isAccessible))
        #expect(store.aggregateStats.accessibleItemCount == 1)
        #expect(store.aggregateStats.inaccessibleItemCount == 1)
    }

    @Test
    func testChildrenByIDInitializerOrdersByKeptChildrenWhenDuplicateIsLarger() {
        let kept = makeFileNode(id: "/root/a.txt", name: "a.txt", size: 1)
        let sibling = makeFileNode(id: "/root/b.txt", name: "b.txt", size: 50)
        let dropped = makeFileNode(id: kept.id, name: "dropped-a.txt", size: 100)
        let root = makeDirectoryNode(id: "/root", name: "root", children: [kept, sibling, dropped])

        let store = FileTreeStore(
            root: root,
            childrenByID: [
                root.id: [kept, sibling, dropped]
            ])

        #expect(store.children(of: root.id).map(\.id) == [sibling.id, kept.id])
        #expect(store.root.allocatedSize == sibling.allocatedSize + kept.allocatedSize)
    }

    @Test
    func testFlatInitializerPreservesInaccessibleEmptyMaterializedDirectory() {
        let root = makeDirectoryNode(id: "/root", name: "root", children: [], isAccessible: false)

        let store = FileTreeStore(
            rootID: root.id,
            nodesByID: [root.id: root],
            childIDsByID: [root.id: []]
        )

        #expect(!(store.root.isAccessible))
        #expect(store.aggregateStats.accessibleItemCount == 0)
        #expect(store.aggregateStats.inaccessibleItemCount == 1)
    }

    @Test
    func testDeepTreeIndexingAndAggregateStatsAvoidRecursiveTraversal() throws {
        let depth = 5_000
        let leafID = "/root/file.txt"
        let leaf = makeFileNode(id: leafID, name: "file.txt", size: 12)
        var nodesByID = [leaf.id: leaf]
        var childIDsByID: [String: [String]] = [:]
        var childID = leaf.id

        for level in stride(from: depth, through: 1, by: -1) {
            let nodeID = "/root/level-\(level)"
            let directory = makeDirectoryNode(
                id: nodeID,
                name: "level-\(level)",
                children: [nodesByID[childID]!]
            )
            nodesByID[nodeID] = directory
            childIDsByID[nodeID] = [childID]
            childID = nodeID
        }

        let root = makeDirectoryNode(id: "/root", name: "root", children: [nodesByID[childID]!])
        nodesByID[root.id] = root
        childIDsByID[root.id] = [childID]

        let store = FileTreeStore(
            rootID: root.id,
            nodesByID: nodesByID,
            childIDsByID: childIDsByID
        )

        #expect(store.path(to: leafID).count == depth + 2)
        #expect(store.aggregateStats.directoryCount == depth + 1)
        #expect(store.aggregateStats.fileCount == 1)

        let updatedStore = try store.removingSubtrees(rootedAt: [leafID], cancellationCheck: {})

        #expect(updatedStore.nodeCount == depth + 1)
        #expect(updatedStore.root.allocatedSize == 0)
        #expect(updatedStore.aggregateStats.directoryCount == depth + 1)
        #expect(updatedStore.aggregateStats.fileCount == 0)
    }

    @Test
    func testVolumeReconciliationUpdatesAndReordersExistingRemainderWithoutChangingTopology() throws {
        let mebibyte: Int64 = 1_024 * 1_024
        let nested = makeFileNode(id: "/root/folder/nested.bin", name: "nested.bin", size: 300 * mebibyte)
        let folder = makeDirectoryNode(id: "/root/folder", name: "folder", children: [nested])
        let payload = makeFileNode(id: "/root/payload.bin", name: "payload.bin", size: 200 * mebibyte)
        let remainder = FileNodeRecord(
            id: "/root#system-unattributed",
            url: URL(filePath: "/root", directoryHint: .isDirectory),
            name: "System & Unattributed",
            isDirectory: false,
            isSymbolicLink: false,
            allocatedSize: 32 * mebibyte,
            logicalSize: 0,
            descendantFileCount: 0,
            lastModified: nil,
            isPackage: false,
            isAccessible: true,
            isSelfAccessible: true,
            isSynthetic: true,
            isAutoSummarized: false
        )
        let root = makeDirectoryNode(id: "/root", name: "root", children: [folder, payload, remainder])
        let store = FileTreeStore(
            root: root,
            childrenByID: [
                root.id: [folder, payload, remainder],
                folder.id: [nested],
            ])
        let originalStats = store.aggregateStats
        let target = ScanTarget(
            url: URL(filePath: root.id, directoryHint: .isDirectory),
            kind: .volume
        )

        let grown = VolumeCapacityAccounting.reconciledStore(
            store,
            target: target,
            capacity: VolumeCapacitySnapshot(
                totalCapacity: 1_200 * mebibyte,
                availableCapacity: 0
            ),
            hasActiveExclusions: false
        )
        let grownRemainder = try #require(grown.node(id: remainder.id))

        #expect(grown.contentID != store.contentID)
        #expect(grown.backingStorageID != store.backingStorageID)
        #expect(grown.root.allocatedSize == 1_200 * mebibyte)
        #expect(grownRemainder.allocatedSize == 700 * mebibyte)
        #expect(grownRemainder.name == "System & Unattributed")
        #expect(grownRemainder.isSynthetic)
        #expect(grownRemainder.isAccessible)
        #expect(grownRemainder.logicalSize == 0)
        #expect(grown.childIDs(of: root.id) == [remainder.id, folder.id, payload.id])
        #expect(grown.indexedNodeIDs() == [root.id, remainder.id, folder.id, nested.id, payload.id])
        #expect(grown.parentID(of: remainder.id) == root.id)
        #expect(grown.parentID(of: nested.id) == folder.id)
        #expect(grown.aggregateStats.fileCount == originalStats.fileCount)
        #expect(grown.aggregateStats.directoryCount == originalStats.directoryCount)
        #expect(grown.aggregateStats.accessibleItemCount == originalStats.accessibleItemCount)
        #expect(grown.aggregateStats.inaccessibleItemCount == originalStats.inaccessibleItemCount)

        let shrunk = VolumeCapacityAccounting.reconciledStore(
            grown,
            target: target,
            capacity: VolumeCapacitySnapshot(
                totalCapacity: 532 * mebibyte,
                availableCapacity: 0
            ),
            hasActiveExclusions: true
        )
        let shrunkRemainder = try #require(shrunk.node(id: remainder.id))

        #expect(shrunk.contentID != grown.contentID)
        #expect(shrunk.root.allocatedSize == 532 * mebibyte)
        #expect(shrunkRemainder.allocatedSize == 32 * mebibyte)
        #expect(shrunkRemainder.name == "Excluded & Unattributed")
        #expect(shrunk.childIDs(of: root.id) == [folder.id, payload.id, remainder.id])
        #expect(shrunk.indexedNodeIDs() == [root.id, folder.id, nested.id, payload.id, remainder.id])
        #expect(shrunk.aggregateStats.fileCount == originalStats.fileCount)
        #expect(shrunk.aggregateStats.directoryCount == originalStats.directoryCount)
        #expect(shrunk.aggregateStats.accessibleItemCount == originalStats.accessibleItemCount)
        #expect(shrunk.aggregateStats.inaccessibleItemCount == originalStats.inaccessibleItemCount)
    }

    @Test
    func testVolumeReconciliationAddsAndRemovesRemainder() throws {
        let mebibyte: Int64 = 1_024 * 1_024
        let nested = makeFileNode(id: "/root/folder/nested.bin", name: "nested.bin", size: 100 * mebibyte)
        let folder = makeDirectoryNode(id: "/root/folder", name: "folder", children: [nested])
        let payload = makeFileNode(id: "/root/payload.bin", name: "payload.bin", size: 100 * mebibyte)
        let root = makeDirectoryNode(id: "/root", name: "root", children: [folder, payload])
        let store = FileTreeStore(
            root: root,
            childrenByID: [
                root.id: [folder, payload],
                folder.id: [nested],
            ])
        let originalStats = store.aggregateStats
        let target = ScanTarget(
            url: URL(filePath: root.id, directoryHint: .isDirectory),
            kind: .volume
        )

        let grown = VolumeCapacityAccounting.reconciledStore(
            store,
            target: target,
            capacity: VolumeCapacitySnapshot(
                totalCapacity: 400 * mebibyte,
                availableCapacity: 0
            ),
            hasActiveExclusions: false
        )
        let remainder = grown.children(of: root.id).first(where: \.isSynthetic)
        let remainderID = try #require(remainder?.id)

        #expect(grown.nodeCount == store.nodeCount + 1)
        #expect(grown.node(id: remainderID)?.allocatedSize == 200 * mebibyte)
        #expect(grown.parentID(of: nested.id) == folder.id)
        #expect(grown.aggregateStats.accessibleItemCount == originalStats.accessibleItemCount + 1)

        let restored = VolumeCapacityAccounting.reconciledStore(
            grown,
            target: target,
            capacity: VolumeCapacitySnapshot(
                totalCapacity: 200 * mebibyte,
                availableCapacity: 0
            ),
            hasActiveExclusions: false
        )

        #expect(restored.nodeCount == store.nodeCount)
        #expect(restored.node(id: remainderID) == nil)
        #expect(restored.indexedNodeIDs() == store.indexedNodeIDs())
        #expect(restored.parentID(of: nested.id) == folder.id)
        #expect(restored.aggregateStats.totalAllocatedSize == originalStats.totalAllocatedSize)
        #expect(restored.aggregateStats.totalLogicalSize == originalStats.totalLogicalSize)
        #expect(restored.aggregateStats.fileCount == originalStats.fileCount)
        #expect(restored.aggregateStats.directoryCount == originalStats.directoryCount)
        #expect(restored.aggregateStats.accessibleItemCount == originalStats.accessibleItemCount)
        #expect(restored.aggregateStats.inaccessibleItemCount == originalStats.inaccessibleItemCount)
    }
}

private func assertEquivalent(
    _ actual: FileTreeStore,
    _ expected: FileTreeStore,
    sourceLocation: SourceLocation = #_sourceLocation
) {
    let expectedNodeIDs = expected.indexedNodeIDs()
    #expect(actual.indexedNodeIDs() == expectedNodeIDs, sourceLocation: sourceLocation)
    #expect(actual.nodesByID == expected.nodesByID, sourceLocation: sourceLocation)
    #expect(actual.childIDsByID == expected.childIDsByID, sourceLocation: sourceLocation)
    for id in expectedNodeIDs {
        #expect(actual.parentID(of: id) == expected.parentID(of: id), sourceLocation: sourceLocation)
    }
    #expect(
        actual.aggregateStats.totalAllocatedSize == expected.aggregateStats.totalAllocatedSize,
        sourceLocation: sourceLocation)
    #expect(
        actual.aggregateStats.totalLogicalSize == expected.aggregateStats.totalLogicalSize,
        sourceLocation: sourceLocation)
    #expect(actual.aggregateStats.fileCount == expected.aggregateStats.fileCount, sourceLocation: sourceLocation)
    #expect(
        actual.aggregateStats.directoryCount == expected.aggregateStats.directoryCount, sourceLocation: sourceLocation)
    #expect(
        actual.aggregateStats.accessibleItemCount == expected.aggregateStats.accessibleItemCount,
        sourceLocation: sourceLocation)
    #expect(
        actual.aggregateStats.inaccessibleItemCount == expected.aggregateStats.inaccessibleItemCount,
        sourceLocation: sourceLocation)
}

private func makeFileNode(
    id: String,
    name: String,
    size: Int64,
    isAccessible: Bool = true
) -> FileNodeRecord {
    FileNodeRecord(
        id: id,
        url: URL(filePath: id),
        name: name,
        isDirectory: false,
        isSymbolicLink: false,
        allocatedSize: size,
        logicalSize: size,
        descendantFileCount: 1,
        lastModified: nil,
        isPackage: false,
        isAccessible: isAccessible,
        isSelfAccessible: isAccessible,
        isSynthetic: false,
        isAutoSummarized: false
    )
}

private func makeDirectoryNode(
    id: String,
    name: String,
    children: [FileNodeRecord],
    isAccessible: Bool = true,
    isSelfAccessible: Bool? = nil
) -> FileNodeRecord {
    FileNodeRecord(
        id: id,
        url: URL(filePath: id, directoryHint: .isDirectory),
        name: name,
        isDirectory: true,
        isSymbolicLink: false,
        allocatedSize: children.reduce(0) { $0 + $1.allocatedSize },
        logicalSize: children.reduce(0) { $0 + $1.logicalSize },
        descendantFileCount: children.reduce(0) { $0 + ($1.isDirectory ? $1.descendantFileCount : 1) },
        lastModified: nil,
        isPackage: false,
        isAccessible: isAccessible,
        isSelfAccessible: isSelfAccessible ?? isAccessible,
        isSynthetic: false,
        isAutoSummarized: false
    )
}
