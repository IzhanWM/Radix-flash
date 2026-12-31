import Foundation

nonisolated struct ComparedSnapshotSummary: Equatable, Sendable {
    let id: UUID
    let displayName: String
    let rootPath: String
    let startedAt: Date
    let finishedAt: Date?
    let sourceURL: URL?

    init(snapshot: ScanSnapshot) {
        self.id = snapshot.id
        self.displayName = snapshot.target.displayName
        self.rootPath = snapshot.target.url.path
        self.startedAt = snapshot.startedAt
        self.finishedAt = snapshot.finishedAt
        if case .imported(let context) = snapshot.source {
            self.sourceURL = context.sourceURL
        } else {
            self.sourceURL = nil
        }
    }

    var comparisonDate: Date {
        finishedAt ?? startedAt
    }
}

nonisolated enum ScanComparisonChangeKind: String, CaseIterable, Hashable, Identifiable, Sendable {
    case added
    case removed
    case grew
    case shrank
    case moved

    var id: String { rawValue }

    var title: String {
        switch self {
        case .added:
            return String(localized: "Added", comment: "Comparison change type for an item present only in the later scan.")
        case .removed:
            return String(localized: "Removed", comment: "Comparison change type for an item present only in the earlier scan.")
        case .grew:
            return String(localized: "Grew", comment: "Comparison change type for an item whose size increased.")
        case .shrank:
            return String(localized: "Shrank", comment: "Comparison change type for an item whose size decreased.")
        case .moved:
            return String(localized: "Moved", comment: "Comparison change type for an item whose location changed.")
        }
    }

    var sortRank: Int {
        switch self {
        case .added:
            return 0
        case .removed:
            return 1
        case .grew:
            return 2
        case .shrank:
            return 3
        case .moved:
            return 4
        }
    }
}

nonisolated struct ScanComparisonSummary: Equatable, Sendable {
    let beforeAllocatedSize: Int64
    let afterAllocatedSize: Int64
    let beforeLogicalSize: Int64
    let afterLogicalSize: Int64
    let beforeFileCount: Int
    let afterFileCount: Int
    let beforeDirectoryCount: Int
    let afterDirectoryCount: Int
    let beforeWarningCount: Int
    let afterWarningCount: Int
    let addedCount: Int
    let removedCount: Int
    let grewCount: Int
    let shrankCount: Int
    let movedCount: Int
    /// Sum of positive allocated deltas represented by the final, non-overlapping rows.
    let grossIncreasedAllocatedSize: Int64
    /// Sum of reclaimed allocated bytes represented by the final, non-overlapping rows.
    let grossReclaimedAllocatedSize: Int64

    init(
        before: ScanSnapshot,
        after: ScanSnapshot,
        addedCount: Int,
        removedCount: Int,
        grewCount: Int,
        shrankCount: Int,
        movedCount: Int,
        grossIncreasedAllocatedSize: Int64,
        grossReclaimedAllocatedSize: Int64
    ) {
        self.beforeAllocatedSize = before.aggregateStats.totalAllocatedSize
        self.afterAllocatedSize = after.aggregateStats.totalAllocatedSize
        self.beforeLogicalSize = before.aggregateStats.totalLogicalSize
        self.afterLogicalSize = after.aggregateStats.totalLogicalSize
        self.beforeFileCount = before.aggregateStats.fileCount
        self.afterFileCount = after.aggregateStats.fileCount
        self.beforeDirectoryCount = before.aggregateStats.directoryCount
        self.afterDirectoryCount = after.aggregateStats.directoryCount
        self.beforeWarningCount = before.scanWarnings.count
        self.afterWarningCount = after.scanWarnings.count

        self.addedCount = addedCount
        self.removedCount = removedCount
        self.grewCount = grewCount
        self.shrankCount = shrankCount
        self.movedCount = movedCount
        self.grossIncreasedAllocatedSize = grossIncreasedAllocatedSize
        self.grossReclaimedAllocatedSize = grossReclaimedAllocatedSize
    }

    var allocatedDelta: Int64 {
        afterAllocatedSize - beforeAllocatedSize
    }

    var logicalDelta: Int64 {
        afterLogicalSize - beforeLogicalSize
    }

    var fileCountDelta: Int {
        afterFileCount - beforeFileCount
    }

    var directoryCountDelta: Int {
        afterDirectoryCount - beforeDirectoryCount
    }

    var warningCountDelta: Int {
        afterWarningCount - beforeWarningCount
    }

    /// Items at the same relative path in both scans whose tracked size changed.
    var changedCount: Int {
        grewCount + shrankCount
    }

}

nonisolated struct ScanComparisonRow: Identifiable, Equatable, Sendable {
    let id: String
    let relativePath: String
    let name: String
    let kind: ScanComparisonChangeKind
    let beforeNode: FileNodeRecord?
    let afterNode: FileNodeRecord?
    let beforeAllocatedSize: Int64?
    let afterAllocatedSize: Int64?
    let beforeLogicalSize: Int64?
    let afterLogicalSize: Int64?
    let isDirectory: Bool
    let itemKind: String
    let beforeDescendantFileCount: Int?
    let afterDescendantFileCount: Int?
    let lastModified: Date?
    /// The former relative path for an unambiguous file move or rename.
    ///
    /// A non-`nil` value is only produced when the same `FileIdentity` appears exactly once
    /// among the visible removed paths and exactly once among the visible added paths.
    let movedFromRelativePath: String?

    init(
        relativePath: String,
        kind: ScanComparisonChangeKind,
        beforeNode: FileNodeRecord?,
        afterNode: FileNodeRecord?,
        beforeAllocatedSize: Int64? = nil,
        afterAllocatedSize: Int64? = nil,
        itemKind: String? = nil,
        movedFromRelativePath: String? = nil
    ) {
        let displayNode = afterNode ?? beforeNode
        self.id = "\(kind.rawValue):\(relativePath)"
        self.relativePath = relativePath
        self.name = displayNode?.name ?? URL(filePath: relativePath).lastPathComponent
        self.kind = kind
        self.beforeNode = beforeNode
        self.afterNode = afterNode
        self.beforeAllocatedSize = beforeNode.map { beforeAllocatedSize ?? $0.allocatedSize }
        self.afterAllocatedSize = afterNode.map { afterAllocatedSize ?? $0.allocatedSize }
        self.beforeLogicalSize = beforeNode?.logicalSize
        self.afterLogicalSize = afterNode?.logicalSize
        self.isDirectory = displayNode?.isDirectory ?? false
        self.itemKind = itemKind ?? displayNode?.itemKind ?? String(localized: "Item")
        self.beforeDescendantFileCount = beforeNode?.descendantFileCount
        self.afterDescendantFileCount = afterNode?.descendantFileCount
        self.lastModified = afterNode?.lastModified ?? beforeNode?.lastModified
        self.movedFromRelativePath = movedFromRelativePath
    }

    var allocatedDelta: Int64 {
        (afterAllocatedSize ?? 0) - (beforeAllocatedSize ?? 0)
    }

    var logicalDelta: Int64 {
        (afterLogicalSize ?? 0) - (beforeLogicalSize ?? 0)
    }

    var absoluteAllocatedDelta: Int64 {
        abs(allocatedDelta)
    }

    /// The filesystem location this row points at — the after node when present (added, grew,
    /// shrank), otherwise the before node (removed). Used for Finder reveal and path copy.
    var fileURL: URL? {
        (afterNode ?? beforeNode)?.url
    }
}

/// Inclusive change totals for one path in the comparison hierarchy.
///
/// Every final, non-overlapping evidence row contributes to each of its path ancestors. Growth
/// and reclamation remain separate so a high-churn, zero-net folder cannot disappear.
nonisolated struct ScanComparisonAggregateChange: Identifiable, Equatable, Sendable {
    let id: String
    let relativePath: String
    let name: String
    let parentPath: String?
    let childPaths: [String]
    let directChangeKind: ScanComparisonChangeKind?
    let beforeNode: FileNodeRecord?
    let afterNode: FileNodeRecord?
    let increasedAllocatedSize: Int64
    let reclaimedAllocatedSize: Int64
    let addedCount: Int
    let removedCount: Int
    let grewCount: Int
    let shrankCount: Int
    let movedCount: Int
    let increasedAllocatedSizeByKind: [ScanComparisonChangeKind: Int64]
    let reclaimedAllocatedSizeByKind: [ScanComparisonChangeKind: Int64]

    var allocatedDelta: Int64 {
        increasedAllocatedSize - reclaimedAllocatedSize
    }

    var grossChangedAllocatedSize: Int64 {
        ScanIntegerMath.saturatingAdd(increasedAllocatedSize, reclaimedAllocatedSize)
    }

    var affectedCount: Int {
        addedCount + removedCount + grewCount + shrankCount + movedCount
    }

    var isDirectory: Bool {
        (afterNode ?? beforeNode)?.isDirectory ?? !childPaths.isEmpty
    }

    var fileURL: URL? {
        (afterNode ?? beforeNode)?.url
    }

    func changeCount(for kind: ScanComparisonChangeKind) -> Int {
        switch kind {
        case .added: addedCount
        case .removed: removedCount
        case .grew: grewCount
        case .shrank: shrankCount
        case .moved: movedCount
        }
    }

    func includes(any changeKinds: Set<ScanComparisonChangeKind>) -> Bool {
        changeKinds.contains { changeCount(for: $0) > 0 }
    }

    func increasedAllocatedSize(for changeKinds: Set<ScanComparisonChangeKind>) -> Int64 {
        changeKinds.reduce(0) {
            ScanIntegerMath.saturatingAdd(
                $0,
                increasedAllocatedSizeByKind[$1, default: 0]
            )
        }
    }

    func reclaimedAllocatedSize(for changeKinds: Set<ScanComparisonChangeKind>) -> Int64 {
        changeKinds.reduce(0) {
            ScanIntegerMath.saturatingAdd(
                $0,
                reclaimedAllocatedSizeByKind[$1, default: 0]
            )
        }
    }

    func impact(for kind: ScanComparisonChangeKind) -> Int64 {
        if kind == .moved {
            return Int64(movedCount)
        }
        return ScanIntegerMath.saturatingAdd(
            increasedAllocatedSizeByKind[kind, default: 0],
            reclaimedAllocatedSizeByKind[kind, default: 0]
        )
    }

    func impact(for changeKinds: Set<ScanComparisonChangeKind>) -> Int64 {
        var storageImpact: Int64 = 0
        var hasStorageKind = false
        for kind in changeKinds where kind != .moved {
            hasStorageKind = true
            storageImpact = ScanIntegerMath.saturatingAdd(storageImpact, impact(for: kind))
        }
        if hasStorageKind { return storageImpact }
        return changeKinds.contains(.moved) ? Int64(movedCount) : 0
    }
}


nonisolated enum ScanComparisonConfidence: String, Equatable, Sendable {
    /// Both scans are complete, target the same root, use matching known options, and report
    /// no scan warnings.
    case high
    /// The comparison is usable, but warning coverage or unknown scan options limit certainty.
    case limited
    /// A fundamental mismatch means the result should be treated as forensic, not a baseline.
    case low
}

nonisolated enum ScanComparisonCoverageIssue: Hashable, Sendable {
    case differentTargets
    case differentScanOptions
    case unknownScanOptions
    case beforeIncomplete
    case afterIncomplete
    case beforeWarnings(Int)
    case afterWarnings(Int)
}

/// Facts about whether two snapshots cover comparable filesystem state.
///
/// This is deliberately descriptive rather than blocking: callers can reserve low-confidence
/// comparisons for an advanced workflow while still explaining why the result is uncertain.
nonisolated struct ScanComparisonCoverage: Equatable, Sendable {
    let confidence: ScanComparisonConfidence
    let issues: [ScanComparisonCoverageIssue]
    let beforeWarningCount: Int
    let afterWarningCount: Int
    let targetsMatch: Bool
    let scanOptionsMatch: Bool?
    let beforeIsComplete: Bool
    let afterIsComplete: Bool

    init(before: ScanSnapshot, after: ScanSnapshot) {
        self.beforeWarningCount = before.scanWarnings.count
        self.afterWarningCount = after.scanWarnings.count
        self.targetsMatch = before.target.id == after.target.id
        self.beforeIsComplete = before.isComplete
        self.afterIsComplete = after.isComplete

        switch (before.scanOptions, after.scanOptions) {
        case let (beforeOptions?, afterOptions?):
            self.scanOptionsMatch = beforeOptions == afterOptions
        default:
            self.scanOptionsMatch = nil
        }

        var issues: [ScanComparisonCoverageIssue] = []
        if !targetsMatch {
            issues.append(.differentTargets)
        }
        if scanOptionsMatch == false {
            issues.append(.differentScanOptions)
        } else if scanOptionsMatch == nil {
            issues.append(.unknownScanOptions)
        }
        if !beforeIsComplete {
            issues.append(.beforeIncomplete)
        }
        if !afterIsComplete {
            issues.append(.afterIncomplete)
        }
        if beforeWarningCount > 0 {
            issues.append(.beforeWarnings(beforeWarningCount))
        }
        if afterWarningCount > 0 {
            issues.append(.afterWarnings(afterWarningCount))
        }
        self.issues = issues

        if !targetsMatch || scanOptionsMatch == false || !beforeIsComplete || !afterIsComplete {
            self.confidence = .low
        } else if !issues.isEmpty {
            self.confidence = .limited
        } else {
            self.confidence = .high
        }
    }
}

nonisolated struct ScanComparison: Identifiable, Equatable, Sendable {
    let id: UUID
    let before: ComparedSnapshotSummary
    let after: ComparedSnapshotSummary
    let summary: ScanComparisonSummary
    let coverage: ScanComparisonCoverage
    let rows: [ScanComparisonRow]
    /// Inclusive path rollups built from the final, non-overlapping evidence rows.
    let changeTree: ScanComparisonChangeTree

    init(
        beforeSnapshot: ScanSnapshot,
        afterSnapshot: ScanSnapshot,
        rows: [ScanComparisonRow],
        summary: ScanComparisonSummary,
        changeTree: ScanComparisonChangeTree
    ) {
        self.id = UUID()
        self.before = ComparedSnapshotSummary(snapshot: beforeSnapshot)
        self.after = ComparedSnapshotSummary(snapshot: afterSnapshot)
        self.rows = rows
        self.summary = summary
        self.coverage = ScanComparisonCoverage(before: beforeSnapshot, after: afterSnapshot)
        self.changeTree = changeTree
    }
}

/// Compares scans in Rust (`crates/radix-core/src/comparison`).
nonisolated struct ScanComparisonService: Sendable {
    @concurrent
    func compare(before: ScanSnapshot, after: ScanSnapshot) async throws -> ScanComparison {
        try Task.checkCancellation()
        return try before.treeStore.rustTree.comparison(of: before, with: after)
    }
}

nonisolated extension String {
    /// The parts between slashes. A slash followed by a combining mark forms one
    /// `Character`, so splitting by character would join such a name to its parent.
    var pathComponents: [Substring] {
        utf8.split(separator: UInt8(ascii: "/")).map { Substring($0) }
    }
}
