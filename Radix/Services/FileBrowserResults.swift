import Foundation

enum FileBrowserResults {
    /// The nodes that match and aren't hidden, sorted in Rust
    /// (`crates/radix-core/src/browser`). They must be in the tree.
    nonisolated static func contents(
        _ nodes: [FileNodeRecord],
        query: FileBrowserQuery,
        sortOrder: [FileNodeTableComparator],
        hiddenNodeIDs: Set<FileNodeRecord.ID>,
        fileTreeStore: FileTreeStore?,
        cancellationCheck: () throws -> Void = {}
    ) throws -> FileNodeList {
        guard let fileTreeStore else { return FileNodeList([]) }
        let rows = try fileTreeStore.rustTree.contents(
            nodes, matching: query, sortOrder: sortOrder, hiddenNodeIDs: hiddenNodeIDs,
            cancellationCheck: cancellationCheck
        )
        return FileNodeList(rows, in: fileTreeStore)
    }
}
