import Foundation

nonisolated protocol FileSearching: Sendable {
    /// Returns matching nodes with at most one row per node ID.
    func search(
        snapshotID: UUID,
        treeStore: FileTreeStore,
        query: FileBrowserQuery,
        sortOrder: [FileNodeTableComparator],
        excludingSubtreesRootedAt hiddenNodeIDs: Set<FileNodeRecord.ID>
    ) async throws -> FileNodeList

    /// Drops everything that no search in this tree needs.
    func pruneIndexes(keeping treeStore: FileTreeStore?) async
}

actor FileBrowserDisplayService {
    func children(in treeStore: FileTreeStore, directoryID: String) throws -> [FileNodeRecord] {
        try treeStore.children(of: directoryID, cancellationCheck: { try Task.checkCancellation() })
    }

    func currentContentsProjection(
        _ nodes: [FileNodeRecord],
        query: FileBrowserQuery,
        sortOrder: [FileNodeTableComparator],
        hiddenNodeIDs: Set<FileNodeRecord.ID>,
        fileTreeStore: FileTreeStore?,
        debounceDuration: Duration
    ) async throws -> FileBrowserDisplayProjection {
        try await Task.sleep(for: debounceDuration)
        let cancellation = ParallelCancellation()
        return try await withTaskCancellationHandler {
            try FileBrowserDisplayProjection(
                nodes: FileBrowserResults.contents(
                    nodes, query: query, sortOrder: sortOrder, hiddenNodeIDs: hiddenNodeIDs,
                    fileTreeStore: fileTreeStore, cancellationCheck: cancellation.check
                ),
                cancellationCheck: cancellation.check
            )
        } onCancel: {
            cancellation.cancel()
        }
    }
}

actor FileSearchService: FileSearching {
    /// The last tree searched. Rust keeps an index with it.
    private var searchedTree: RustTree?

    func search(
        snapshotID: UUID,
        treeStore: FileTreeStore,
        query: FileBrowserQuery,
        sortOrder: [FileNodeTableComparator],
        excludingSubtreesRootedAt hiddenNodeIDs: Set<FileNodeRecord.ID> = []
    ) async throws -> FileNodeList {
        guard query.isActive else { return FileNodeList([]) }
        try Task.checkCancellation()
        keepIndex(of: treeStore.rustTree)
        let rows = try treeStore.rustTree.search(
            query, sortOrder: sortOrder, hiddenNodeIDs: hiddenNodeIDs,
            cancellationCheck: Task.checkCancellation
        )
        return FileNodeList(rows, in: treeStore)
    }

    func pruneIndexes(keeping treeStore: FileTreeStore?) {
        if searchedTree !== treeStore?.rustTree { keepIndex(of: nil) }
    }

    private func keepIndex(of tree: RustTree?) {
        if searchedTree !== tree { searchedTree?.dropSearchIndex() }
        searchedTree = tree
    }
}
