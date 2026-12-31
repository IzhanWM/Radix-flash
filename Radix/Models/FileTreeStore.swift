import Foundation
import os

nonisolated struct FileTreeNodeIndex: RawRepresentable, Hashable, Sendable {
    let rawValue: UInt32
}

nonisolated struct PreparedFileTreeNodeSet: Sendable {
    fileprivate let indices: Set<FileTreeNodeIndex>
}

/// The last two large sets of nodes that were prepared. Views ask for the selected nodes and
/// for the ones in the Discard Pile repeatedly.
nonisolated private final class PreparedFileTreeNodeSetCache: Sendable {
    private let recent = OSAllocatedUnfairLock<[(nodeIDs: Set<String>, prepared: PreparedFileTreeNodeSet)]>(
        initialState: []
    )

    func preparedNodeSet(
        for nodeIDs: Set<String>, prepare: () -> PreparedFileTreeNodeSet
    ) -> PreparedFileTreeNodeSet {
        if let match = recent.withLock({ $0 }).first(where: { $0.nodeIDs == nodeIDs }) { return match.prepared }
        let prepared = prepare()
        recent.withLock { $0 = [(nodeIDs, prepared)] + $0.prefix(1) }
        return prepared
    }
}

/// Nodes along with their places in a tree, which saves looking them up by ID again.
nonisolated struct FileTreeNodeSelection: Sendable {
    let nodes: [FileNodeRecord]
    /// Whether the largest nodes come first.
    let isInDisplayOrder: Bool
    fileprivate let indices: [FileTreeNodeIndex]
    fileprivate let treeContentID: UUID?

    fileprivate init(
        nodes: [FileNodeRecord], isInDisplayOrder: Bool, indices: [FileTreeNodeIndex], treeContentID: UUID
    ) {
        self.nodes = nodes
        self.isInDisplayOrder = isInDisplayOrder
        self.indices = indices
        self.treeContentID = treeContentID
    }

    /// Nodes that any tree has to look up.
    init(nodes: [FileNodeRecord]) {
        self.nodes = nodes
        isInDisplayOrder = false
        indices = []
        treeContentID = nil
    }
}

/// A scan tree. Rust holds it (`crates/radix-core/src/store.rs`) and does all
/// the work on whole trees; this reads single nodes and answers questions about
/// a selection. A tree never changes: what changes one makes another.
nonisolated struct FileTreeStore: Sendable {
    let contentID: UUID
    /// Shared by logical scopes that keep the memory of the same full tree.
    let backingStorageID: UUID
    let root: FileNodeRecord
    let rustTree: RustTree
    private let preparedNodeSetCache = PreparedFileTreeNodeSetCache()

    /// Pass the storage ID of the tree it is a scope of.
    init(rustTree: RustTree, backingStorageID: UUID? = nil) throws {
        guard let root = rustTree.node(at: rustTree.rootIndex) else { throw RustScanTree.MalformedTree() }
        self.contentID = UUID()
        self.backingStorageID = backingStorageID ?? contentID
        self.root = root
        self.rustTree = rustTree
    }

    /// Makes a tree of nodes that no scan found. Children are put in display order,
    /// and folders get the totals of their children.
    init(madeOf root: FileNodeRecord, childrenByID: [String: [FileNodeRecord]]) throws {
        try self.init(rustTree: RustScanEngine.loaded().tree(root: root, childrenByID: childrenByID))
    }

    var rootID: String { root.id }
    var aggregateStats: ScanAggregateStats { rustTree.aggregateStats }
    var nodeCount: Int { rustTree.nodeCount }

    /// Every node index is below this. A logical scope keeps its parent's indices,
    /// so this can exceed `nodeCount`.
    var backingNodeCapacity: Int { rustTree.nodeIndexUpperBound }

    // MARK: - Nodes

    /// All nodes, each folder before its children, which are in display order.
    func indexedNodeIndices() -> [FileTreeNodeIndex] { rustTree.orderedNodeIndices }

    func nodeIndex(id: String?) -> FileTreeNodeIndex? { id.flatMap(rustTree.nodeIndex(id:)) }

    func node(id: String?) -> FileNodeRecord? { nodeIndex(id: id).flatMap(rustTree.node(at:)) }

    func node(at index: FileTreeNodeIndex) -> FileNodeRecord? { rustTree.node(at: index) }

    func childIndices(of index: FileTreeNodeIndex) -> [FileTreeNodeIndex] { rustTree.childIndices(of: index) }

    func parentIndex(of index: FileTreeNodeIndex) -> FileTreeNodeIndex? { rustTree.parentIndex(of: index) }

    func parentID(of id: String?) -> String? {
        guard let index = nodeIndex(id: id),
              let parentIndex = parentIndex(of: index) else {
            return nil
        }
        return node(at: parentIndex)?.id
    }

    func childIDs(of id: String?) -> [String] {
        let resolvedID = id ?? rootID
        guard let parentIndex = nodeIndex(id: resolvedID) else { return [] }
        return childIndices(of: parentIndex).compactMap { node(at: $0)?.id }
    }

    func parent(of id: String?) -> FileNodeRecord? {
        guard let index = nodeIndex(id: id),
              let parentIndex = parentIndex(of: index) else {
            return nil
        }
        return node(at: parentIndex)
    }

    func children(of id: String?) -> [FileNodeRecord] {
        childrenPrefix(of: id, maxCount: .max)
    }

    func children(
        of id: String?,
        cancellationCheck: () throws -> Void
    ) rethrows -> [FileNodeRecord] {
        try childrenPrefix(of: id, maxCount: .max, cancellationCheck: cancellationCheck)
    }

    func childrenPrefix(of id: String?, maxCount: Int) -> [FileNodeRecord] {
        childrenPrefix(of: id, maxCount: maxCount, cancellationCheck: {})
    }

    private func childrenPrefix(
        of id: String?,
        maxCount: Int,
        cancellationCheck: () throws -> Void
    ) rethrows -> [FileNodeRecord] {
        guard maxCount > 0, let parentIndex = nodeIndex(id: id ?? rootID) else { return [] }
        var children: [FileNodeRecord] = []
        for index in childIndices(of: parentIndex).prefix(maxCount) {
            try cancellationCheck()
            if let child = node(at: index) { children.append(child) }
        }
        return children
    }

    func containsChildren(id: String?) -> Bool {
        let resolvedID = id ?? rootID
        guard let index = nodeIndex(id: resolvedID) else { return false }
        return rustTree.childCount(of: index) > 0
    }

    func childCount(of id: String?) -> Int {
        let resolvedID = id ?? rootID
        guard let index = nodeIndex(id: resolvedID) else { return 0 }
        return rustTree.childCount(of: index)
    }

    func path(to id: String?) -> [FileNodeRecord] {
        guard let index = nodeIndex(id: id), let record = node(at: index) else {
            return [root]
        }

        var result: [FileNodeRecord] = [record]
        var cursor = index
        while let parentIndex = parentIndex(of: cursor),
              let parent = self.node(at: parentIndex) {
            result.append(parent)
            cursor = parentIndex
        }
        return result.reversed()
    }

    func isAncestor(_ ancestorID: String, of descendantID: String?) -> Bool {
        guard let ancestorIndex = nodeIndex(id: ancestorID),
              let descendantIndex = nodeIndex(id: descendantID) else {
            return false
        }
        var cursor = descendantIndex
        while true {
            if cursor == ancestorIndex {
                return true
            }
            guard let parentIndex = parentIndex(of: cursor) else { return false }
            cursor = parentIndex
        }
    }

    func preparedNodeSet(for nodeIDs: Set<String>) -> PreparedFileTreeNodeSet {
        let prepare = {
            PreparedFileTreeNodeSet(indices: Set(nodeIDs.compactMap { nodeIndex(id: $0) }))
        }
        return nodeIDs.count < 100
            ? prepare()
            : preparedNodeSetCache.preparedNodeSet(for: nodeIDs, prepare: prepare)
    }

    func containsAll(_ nodeIDs: Set<String>) -> Bool {
        preparedNodeSet(for: nodeIDs).indices.count == nodeIDs.count
    }

    /// Whether any of `nodes` is in `others`, below one of them or above one of them.
    func overlap(_ nodes: [FileNodeRecord], _ others: PreparedFileTreeNodeSet) -> Bool {
        guard !others.indices.isEmpty else { return false }
        let indices = Set(nodes.compactMap { nodeIndex(id: $0.id) })
        return isAny(of: indices, inOrBelow: others.indices)
            || isAny(of: others.indices, inOrBelow: indices)
    }

    /// Whether any of `nodes` is below or above another of them that is also in `changed`.
    func areNested(
        _ nodes: PreparedFileTreeNodeSet, changed: PreparedFileTreeNodeSet
    ) -> Bool {
        let changed = changed.indices.intersection(nodes.indices)
        return changed.contains { hasAncestor(in: nodes.indices, of: $0) }
            || isAny(of: nodes.indices.lazy.compactMap { parentIndex(of: $0) }, inOrBelow: changed)
    }

    private func isAny(
        of indices: some Sequence<FileTreeNodeIndex>, inOrBelow ancestors: Set<FileTreeNodeIndex>
    ) -> Bool {
        guard !ancestors.isEmpty else { return false }
        var visited: Set<FileTreeNodeIndex> = []
        for index in indices {
            var cursor: FileTreeNodeIndex? = index
            while let current = cursor, visited.insert(current).inserted {
                if ancestors.contains(current) { return true }
                cursor = parentIndex(of: current)
            }
        }
        return false
    }

    func hasAncestor(
        in ancestorNodes: PreparedFileTreeNodeSet,
        of nodeID: String
    ) -> Bool {
        guard let nodeIndex = nodeIndex(id: nodeID) else { return false }
        return hasAncestor(in: ancestorNodes.indices, of: nodeIndex)
    }

    func hasAncestor(
        in ancestorIndices: Set<FileTreeNodeIndex>,
        of nodeIndex: FileTreeNodeIndex
    ) -> Bool {
        var cursor = nodeIndex
        while let parentIndex = parentIndex(of: cursor) {
            if ancestorIndices.contains(parentIndex) {
                return true
            }
            cursor = parentIndex
        }
        return false
    }

    func isNodeOrDescendant(
        _ nodeID: String,
        of ancestorNodes: PreparedFileTreeNodeSet
    ) -> Bool {
        guard !ancestorNodes.indices.isEmpty, let nodeIndex = nodeIndex(id: nodeID) else { return false }
        return ancestorNodes.indices.contains(nodeIndex)
            || hasAncestor(in: ancestorNodes.indices, of: nodeIndex)
    }

    /// The nodes with these IDs: first the children of `directoryID` in display order, then
    /// the others by ID.
    func selection(
        of nodeIDs: Set<String>, listing directoryID: String?
    ) -> FileTreeNodeSelection {
        // One node has no order to look up among what can be a million others.
        if nodeIDs.count <= 1 {
            let index = nodeIDs.first.flatMap { nodeIndex(id: $0) }
            return FileTreeNodeSelection(
                nodes: index.flatMap { node(at: $0) }.map { [$0] } ?? [], isInDisplayOrder: true,
                indices: index.map { [$0] } ?? [], treeContentID: contentID
            )
        }
        let selected = preparedNodeSet(for: nodeIDs).indices
        let directory = directoryID.flatMap { nodeIndex(id: $0) }
        var indices: [FileTreeNodeIndex] = []
        indices.reserveCapacity(selected.count)
        if let directory {
            for child in childIndices(of: directory) where selected.contains(child) {
                indices.append(child)
            }
        }
        let areSiblings = indices.count == selected.count
        if !areSiblings {
            indices += selected.lazy
                .filter { directory == nil || parentIndex(of: $0) != directory }
                .compactMap { index in node(at: index).map { (id: $0.id, index: index) } }
                .sorted { $0.id < $1.id }
                .map(\.index)
        }
        return FileTreeNodeSelection(
            nodes: indices.compactMap { node(at: $0) }, isInDisplayOrder: areSiblings,
            indices: indices, treeContentID: contentID
        )
    }

    /// Which selected nodes are in this tree, and which of those are in none of the others.
    func presence(of selection: FileTreeNodeSelection) -> (count: Int, topLevelOffsets: [Int]) {
        let indices: [FileTreeNodeIndex?] = selection.treeContentID == contentID
            ? selection.indices
            : selection.nodes.map { nodeIndex(id: $0.id) }
        let selected = Set(indices.compactMap { $0 })
        var topLevelOffsets: [Int] = []
        topLevelOffsets.reserveCapacity(selected.count)
        // Siblings have the same ancestors.
        var folder: (index: FileTreeNodeIndex, isSelected: Bool)?
        for (offset, index) in indices.enumerated() {
            guard let index else { continue }
            guard let parent = parentIndex(of: index) else {
                topLevelOffsets.append(offset)
                continue
            }
            if folder?.index != parent {
                folder = (parent, selected.contains(parent) || hasAncestor(in: selected, of: parent))
            }
            if folder?.isSelected == false { topLevelOffsets.append(offset) }
        }
        return (selected.count, topLevelOffsets)
    }

    func topLevelNodeIDs(from nodeIDs: [String]) -> [String] {
        let candidateIDs = Set(nodeIDs.filter { nodeIndex(id: $0) != nil })
        let candidateNodes = preparedNodeSet(for: candidateIDs)
        var emittedIDs = Set<String>()
        var result: [String] = []
        result.reserveCapacity(nodeIDs.count)

        for nodeID in nodeIDs where candidateIDs.contains(nodeID) && !emittedIDs.contains(nodeID) {
            guard !hasAncestor(in: candidateNodes, of: nodeID) else {
                continue
            }
            emittedIDs.insert(nodeID)
            result.append(nodeID)
        }

        return result
    }

    // MARK: - Other trees

    func removingSubtrees(
        rootedAt nodeIDs: [String],
        cancellationCheck: () throws -> Void
    ) throws -> FileTreeStore {
        try FileTreeStore(
            rustTree: rustTree.removingSubtrees(rootedAt: nodeIDs, cancellationCheck: cancellationCheck)
        )
    }

    /// The tree with `contents` in place of one node, or `nil` when there is no such node.
    func replacingNode(
        id nodeID: String, with contents: FileTreeStore, cancellationCheck: () throws -> Void
    ) throws -> FileTreeStore? {
        try rustTree.replacingNode(id: nodeID, with: contents.rustTree, cancellationCheck: cancellationCheck)
            .map { try FileTreeStore(rustTree: $0) }
    }

    /// A folder of this tree as a tree that shares its memory.
    func logicalScope(
        rootedAt targetID: String,
        cancellationCheck: () throws -> Void
    ) throws -> FileTreeStore? {
        try rustTree.logicalScope(rootedAt: targetID, cancellationCheck: cancellationCheck)
            .map { try FileTreeStore(rustTree: $0, backingStorageID: backingStorageID) }
    }

    /// Whether `contents`, a new scan of one of this tree's folders, found the same
    /// there. Sizes that depend on files elsewhere don't count.
    func hasUnchangedFolder(_ contents: FileTreeStore, cancellationCheck: () throws -> Void) throws -> Bool {
        try rustTree.hasUnchangedFolder(contents.rustTree, cancellationCheck: cancellationCheck)
    }
}
