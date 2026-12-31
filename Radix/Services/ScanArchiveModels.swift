import Foundation

/// What the app reads of a snapshot's manifest. Rust writes and checks all of it
/// (`crates/radix-archive/src/models.rs`).
nonisolated struct ScanArchiveDocument: Decodable, Sendable {
    let formatVersion: Int
    let createdBy: ScanArchiveCreatedBy
    let exportedAt: Date
    let snapshot: ScanArchiveSnapshotSummary
}

nonisolated struct ScanArchiveCreatedBy: Decodable, Sendable {
    let appVersion: String
}

nonisolated struct ScanArchiveSnapshotSummary: Decodable, Sendable {
    let id: UUID
    let startedAt: Date
    let finishedAt: Date?
    let isComplete: Bool
    let target: ScanArchiveTargetV1
    let rootID: String
    let nodeCount: Int
    let warningCount: Int
    let pathMode: ScanArchivePathMode
    let scanOptions: ScanOptions?
    let volumeCapacity: VolumeCapacitySnapshot?
}

nonisolated struct ScanArchiveTargetV1: Decodable, Sendable {
    let path: String
    let displayName: String
    let kind: ScanTargetKind

    func modelTarget() -> ScanTarget {
        ScanTarget(
            id: path,
            url: URL(filePath: path, directoryHint: .isDirectory),
            displayName: displayName,
            kind: kind
        )
    }
}

nonisolated struct ScanArchiveStatsV1: Decodable, Sendable {
    let totalAllocatedSize: Int64
    let totalLogicalSize: Int64
    let fileCount: Int
    let directoryCount: Int
    let accessibleItemCount: Int
    let inaccessibleItemCount: Int
}
