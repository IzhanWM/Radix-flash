import Foundation

nonisolated extension RustTree {
    /// Compares two scans in Rust (`crates/radix-core/src/comparison`). This is
    /// the tree of the earlier one. The result is laid out as
    /// `crates/radix-ffi/src/comparison.rs` describes.
    func comparison(of before: ScanSnapshot, with after: ScanSnapshot) throws -> ScanComparison {
        let laterTree = after.treeStore.rustTree
        let request = RustMessage.Comparison(before: .init(before), after: .init(after))
        var comparison: ScanComparison?
        try call(.compare, JSONEncoder().encode(request), other: laterTree, { try Task.checkCancellation() }) {
            var reader = RustComparisonReader($0, before: self, after: laterTree)
            comparison = try reader.comparison(of: before, with: after)
        }
        guard let comparison else { throw RustScanTree.MalformedTree() }
        return comparison
    }
}

private nonisolated struct RustComparisonReader {
    private var reader: RustScanTree.Reader
    private let before: RustTree
    private let after: RustTree
    /// Most changed items are in the rows and in the change tree.
    private var beforeNodes: [UInt32: FileNodeRecord] = [:]
    private var afterNodes: [UInt32: FileNodeRecord] = [:]

    init(_ bytes: UnsafeRawBufferPointer, before: RustTree, after: RustTree) {
        reader = RustScanTree.Reader(bytes)
        self.before = before
        self.after = after
    }

    mutating func comparison(of before: ScanSnapshot, with after: ScanSnapshot) throws -> ScanComparison {
        let increased: Int64 = try reader.value()
        let reclaimed: Int64 = try reader.value()
        var rows: [ScanComparisonRow] = []
        for _ in try 0..<count() {
            try Task.checkCancellation()
            rows.append(try row())
        }
        let rootPaths = try paths()
        var nodesByPath: [String: ScanComparisonAggregateChange] = [:]
        for _ in try 0..<count() {
            try Task.checkCancellation()
            let node = try aggregateChange()
            nodesByPath[node.relativePath] = node
        }
        let rowCounts = Dictionary(grouping: rows, by: \.kind).mapValues(\.count)
        return ScanComparison(
            beforeSnapshot: before,
            afterSnapshot: after,
            rows: rows,
            summary: ScanComparisonSummary(
                before: before,
                after: after,
                addedCount: rowCounts[.added] ?? 0,
                removedCount: rowCounts[.removed] ?? 0,
                grewCount: rowCounts[.grew] ?? 0,
                shrankCount: rowCounts[.shrank] ?? 0,
                movedCount: rowCounts[.moved] ?? 0,
                grossIncreasedAllocatedSize: increased,
                grossReclaimedAllocatedSize: reclaimed
            ),
            changeTree: ScanComparisonChangeTree(rootPaths: rootPaths, nodesByPath: nodesByPath)
        )
    }

    private mutating func row() throws -> ScanComparisonRow {
        guard let kind = try kind() else { throw RustScanTree.MalformedTree() }
        let nodes = try nodes()
        let beforeSize: Int64 = try reader.value()
        let afterSize: Int64 = try reader.value()
        let relativePath = try reader.string()
        let previousPath = try reader.string()
        return ScanComparisonRow(
            relativePath: relativePath,
            kind: kind,
            beforeNode: nodes.before,
            afterNode: nodes.after,
            beforeAllocatedSize: beforeSize,
            afterAllocatedSize: afterSize,
            movedFromRelativePath: previousPath.isEmpty ? nil : previousPath
        )
    }

    private mutating func aggregateChange() throws -> ScanComparisonAggregateChange {
        let relativePath = try reader.string()
        let name = try reader.string()
        let parentPath = try reader.string()
        let childPaths = try paths()
        let directChangeKind = try kind()
        let nodes = try nodes()
        let increased: Int64 = try reader.value()
        let reclaimed: Int64 = try reader.value()
        var counts: [ScanComparisonChangeKind: Int] = [:]
        var increasedByKind: [ScanComparisonChangeKind: Int64] = [:]
        var reclaimedByKind: [ScanComparisonChangeKind: Int64] = [:]
        for kind in ScanComparisonChangeKind.allCases {
            counts[kind] = try count()
            let changes: UInt32 = try reader.value()
            let increase: Int64 = try reader.value()
            let decrease: Int64 = try reader.value()
            if changes & 1 != 0 { increasedByKind[kind] = increase }
            if changes & 2 != 0 { reclaimedByKind[kind] = decrease }
        }
        return ScanComparisonAggregateChange(
            id: relativePath,
            relativePath: relativePath,
            name: name,
            parentPath: parentPath.isEmpty ? nil : parentPath,
            childPaths: childPaths,
            directChangeKind: directChangeKind,
            beforeNode: nodes.before,
            afterNode: nodes.after,
            increasedAllocatedSize: increased,
            reclaimedAllocatedSize: reclaimed,
            addedCount: counts[.added] ?? 0,
            removedCount: counts[.removed] ?? 0,
            grewCount: counts[.grew] ?? 0,
            shrankCount: counts[.shrank] ?? 0,
            movedCount: counts[.moved] ?? 0,
            increasedAllocatedSizeByKind: increasedByKind,
            reclaimedAllocatedSizeByKind: reclaimedByKind
        )
    }

    private mutating func count() throws -> Int {
        let value: UInt64 = try reader.value()
        guard let count = Int(exactly: value) else { throw RustScanTree.MalformedTree() }
        return count
    }

    private mutating func paths() throws -> [String] {
        var paths: [String] = []
        for _ in try 0..<count() { paths.append(try reader.string()) }
        return paths
    }

    private mutating func kind() throws -> ScanComparisonChangeKind? {
        let position: UInt32 = try reader.value()
        guard position != .max else { return nil }
        let kinds = ScanComparisonChangeKind.allCases
        guard position < kinds.count else { throw RustScanTree.MalformedTree() }
        return kinds[Int(position)]
    }

    private mutating func nodes() throws -> (before: FileNodeRecord?, after: FileNodeRecord?) {
        let beforeIndex: UInt32 = try reader.value()
        let afterIndex: UInt32 = try reader.value()
        return (
            Self.node(beforeIndex, in: before, known: &beforeNodes),
            Self.node(afterIndex, in: after, known: &afterNodes)
        )
    }

    private static func node(
        _ index: UInt32, in tree: RustTree, known: inout [UInt32: FileNodeRecord]
    ) -> FileNodeRecord? {
        guard index != .max else { return nil }
        if let node = known[index] { return node }
        let node = tree.node(at: FileTreeNodeIndex(rawValue: index))
        known[index] = node
        return node
    }
}
