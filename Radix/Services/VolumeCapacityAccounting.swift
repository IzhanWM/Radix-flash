import Foundation

nonisolated enum VolumeCapacityAccounting {
    private static let unattributedSuffix = "#system-unattributed"
    private static let excludedRemainderName = "Excluded & Unattributed"
    private static let minimumNewRemainder: Int64 = 64 * 1_024 * 1_024

    static func overlappingAllocatedBytes(
        in treeStore: FileTreeStore,
        capacity: VolumeCapacitySnapshot?
    ) -> Int64? {
        guard let capacity else { return nil }
        let overlap = treeStore.root.allocatedSize - capacity.usedCapacity
        return overlap >= minimumNewRemainder ? overlap : nil
    }

    /// Replaces the warning about overlapping allocations, which depends on both the tree
    /// and the capacity. One about access to the root itself is kept.
    static func updatedWarnings(
        _ warnings: [ScanWarning],
        in treeStore: FileTreeStore,
        target: ScanTarget,
        capacity: VolumeCapacitySnapshot?
    ) -> [ScanWarning] {
        guard target.kind == .volume else { return warnings }
        var warnings = warnings.filter { $0.path != target.id || $0.affectsCoverage }
        if let overlappingBytes = overlappingAllocatedBytes(in: treeStore, capacity: capacity) {
            warnings.append(ScanWarningFactory.makeAllocationOverlapWarning(
                for: target.url, overlappingBytes: overlappingBytes
            ))
        }
        return warnings
    }

    static func reconciledStore(
        _ treeStore: FileTreeStore,
        target: ScanTarget,
        capacity: VolumeCapacitySnapshot?,
        hasActiveExclusions: Bool
    ) -> FileTreeStore {
        guard target.kind == .volume, let capacity else { return treeStore }
        let updated = try? treeStore.rustTree.reconcilingCapacity(
            capacity, of: target, hasActiveExclusions: hasActiveExclusions
        )
        return updated.flatMap { try? FileTreeStore(rustTree: $0) } ?? treeStore
    }

    static func remainderName(hasActiveExclusions: Bool) -> String {
        hasActiveExclusions ? excludedRemainderName : "System & Unattributed"
    }

    static func hasActiveExclusions(in treeStore: FileTreeStore) -> Bool {
        treeStore.children(of: treeStore.rootID).contains {
            isUnattributedNode($0) && $0.name == excludedRemainderName
        }
    }

    static func hasUnattributedRemainder(in treeStore: FileTreeStore) -> Bool {
        treeStore.children(of: treeStore.rootID).contains(where: isUnattributedNode)
    }

    private static func isUnattributedNode(_ node: FileNodeRecord) -> Bool {
        node.isSynthetic && node.id.hasSuffix(unattributedSuffix)
    }
}
