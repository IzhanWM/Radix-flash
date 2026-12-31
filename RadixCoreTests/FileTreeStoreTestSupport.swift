import Foundation

@testable import RadixCore

/// Trees for tests. Rust makes them, too, so these fail without the engine: run
/// `cargo xtask engine` first.
nonisolated extension FileTreeStore {
    init(root: FileNodeRecord) {
        self.init(root: root, childrenByID: [:])
    }

    init(root: FileNodeRecord, childrenByID: [String: [FileNodeRecord]]) {
        do {
            try self.init(madeOf: root, childrenByID: childrenByID)
        } catch {
            fatalError("The Rust engine made no tree: \(error)")
        }
    }

    init(rootID: String, nodesByID: [String: FileNodeRecord], childIDsByID: [String: [String]]) {
        self.init(root: nodesByID[rootID]!, childrenByID: childIDsByID.mapValues { $0.compactMap { nodesByID[$0] } })
    }

    /// The first node is the root. The others are named by their offsets.
    init(nodes: [FileNodeRecord], childIndicesByIndex: [[FileTreeNodeIndex]]) {
        var childrenByID: [String: [FileNodeRecord]] = [:]
        for (node, children) in zip(nodes, childIndicesByIndex) where !children.isEmpty {
            childrenByID[node.id] = children.map { nodes[Int($0.rawValue)] }
        }
        self.init(root: nodes[0], childrenByID: childrenByID)
    }

    var nodesByID: [String: FileNodeRecord] {
        Dictionary(uniqueKeysWithValues: indexedNodeIndices().compactMap { node(at: $0) }.map { ($0.id, $0) })
    }

    var childIDsByID: [String: [String]] {
        nodesByID.keys.reduce(into: [:]) { result, id in
            if containsChildren(id: id) { result[id] = childIDs(of: id) }
        }
    }

    func indexedNodeIDs() -> [String] {
        indexedNodeIndices().compactMap { node(at: $0)?.id }
    }

    func logicalScope(rootedAt targetID: String) -> FileTreeStore? {
        try? logicalScope(rootedAt: targetID, cancellationCheck: {})
    }

    /// The same nodes in a tree of their own.
    func rebuilt() -> FileTreeStore {
        FileTreeStore(root: root, childrenByID: nodesByID.keys.reduce(into: [:]) { result, id in
            if containsChildren(id: id) { result[id] = children(of: id) }
        })
    }

    func subtree(rootedAt targetID: String) -> FileTreeStore? {
        logicalScope(rootedAt: targetID)?.rebuilt()
    }
}

nonisolated extension TreemapLayout {
    static func segments(
        in treeStore: FileTreeStore, rootID: String, depthLimit: Int, size: CGSize, minimumTileArea: CGFloat = 120
    ) -> [TreemapSegment] {
        segments(
            in: DiskMapTreeStore(treeStore), rootID: rootID, depthLimit: depthLimit, size: size,
            minimumTileArea: minimumTileArea
        )
    }
}

nonisolated extension SunburstLayout {
    static func segments(
        in treeStore: FileTreeStore, rootID: String, depthLimit: Int, minimumAngle: Double = .pi / 90
    ) -> [SunburstSegment] {
        segments(
            in: DiskMapTreeStore(treeStore), rootID: rootID, depthLimit: depthLimit, minimumAngle: minimumAngle
        )
    }
}

nonisolated extension ScanArchiveDocument {
    /// The manifest of a snapshot that nothing saved.
    init(describing snapshot: ScanSnapshot) {
        self.init(
            formatVersion: 6,
            createdBy: ScanArchiveCreatedBy(appVersion: "Tests"),
            exportedAt: Date(timeIntervalSince1970: 3),
            snapshot: ScanArchiveSnapshotSummary(
                id: snapshot.id,
                startedAt: snapshot.startedAt,
                finishedAt: snapshot.finishedAt,
                isComplete: snapshot.isComplete,
                target: ScanArchiveTargetV1(
                    path: snapshot.target.url.path, displayName: snapshot.target.displayName, kind: snapshot.target.kind
                ),
                rootID: snapshot.treeStore.rootID,
                nodeCount: snapshot.treeStore.nodeCount,
                warningCount: snapshot.scanWarnings.count,
                pathMode: .absolute,
                scanOptions: snapshot.scanOptions,
                volumeCapacity: snapshot.volumeCapacity
            )
        )
    }
}

nonisolated extension ScanArchiveStatsV1 {
    init(_ stats: ScanAggregateStats) {
        self.init(
            totalAllocatedSize: stats.totalAllocatedSize,
            totalLogicalSize: stats.totalLogicalSize,
            fileCount: stats.fileCount,
            directoryCount: stats.directoryCount,
            accessibleItemCount: stats.accessibleItemCount,
            inaccessibleItemCount: stats.inaccessibleItemCount
        )
    }
}

extension FileBrowserResults {
    /// What the table shows of these nodes. Without a tree, they become one of their own.
    nonisolated static func filteredAndSortedCurrentContents(
        _ nodes: [FileNodeRecord],
        query: FileBrowserQuery,
        sortOrder: [FileNodeTableComparator],
        fileTreeStore: FileTreeStore? = nil,
        cancellation: ParallelCancellation = ParallelCancellation()
    ) throws -> [FileNodeRecord] {
        let root = makeTestDirectoryNode(id: "/made-for-sorting", name: "root", children: nodes)
        return try Array(contents(
            nodes, query: query, sortOrder: sortOrder, hiddenNodeIDs: [],
            fileTreeStore: fileTreeStore ?? FileTreeStore(root: root, childrenByID: [root.id: nodes]),
            cancellationCheck: cancellation.check
        ))
    }

    nonisolated static func sorted(
        _ nodes: [FileNodeRecord],
        sortOrder: [FileNodeTableComparator],
        fileTreeStore: FileTreeStore? = nil,
        cancellation: ParallelCancellation = ParallelCancellation()
    ) throws -> [FileNodeRecord] {
        try filteredAndSortedCurrentContents(
            nodes, query: FileBrowserQuery(), sortOrder: sortOrder, fileTreeStore: fileTreeStore,
            cancellation: cancellation
        )
    }
}
