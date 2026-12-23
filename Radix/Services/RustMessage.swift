import Foundation

/// The JSON that goes to and from the Rust engine. The names are those in
/// `crates/radix-ffi/src/message.rs`.
nonisolated enum RustMessage {
    nonisolated struct Target: Encodable {
        let id: String
        let path: String
        let displayName: String
        let isVolume: Bool

        init(_ target: ScanTarget) {
            id = target.id
            path = target.url.path
            displayName = target.displayName
            isVolume = target.kind == .volume
        }
    }

    typealias ExpandedDirectories = [String: [Identity]]

    nonisolated struct ScanRequest: Encodable {
        let target: Target
        let scanTarget: Target
        let options: ScanOptions
        let expandsFully: Bool
        let expandedDirectories: ExpandedDirectories
    }

    nonisolated struct RescanRequest: Encodable {
        let target: Target
        let options: ScanOptions
        let warnings: [Warning]
        let expandedDirectories: ExpandedDirectories
        let update: Update
    }

    /// Has one of the two.
    nonisolated struct Update: Encodable, Sendable {
        nonisolated struct Changes: Encodable, Sendable {
            nonisolated struct Event: Encodable, Sendable {
                let path: String
                let flags: UInt32
                let fileId: UInt64?
            }

            /// Where to start and stop reading the change log. Without it, the
            /// events and open files are those found here.
            nonisolated struct History: Encodable, Sendable {
                let since: Checkpoint
                let through: Checkpoint
            }

            let since: Double
            var history: History?
            let events: [Event]
            let relistedFolders: [String]
            let filesOpenForWriting: [String]
        }

        nonisolated struct Folder: Encodable, Sendable {
            let path: String
            let warnings: [Warning]
        }

        var changes: Changes?
        var folder: Folder?
    }

    nonisolated struct Checkpoint: Codable, Sendable {
        let volumeUuid: String
        let eventId: UInt64
    }

    nonisolated struct Identity: Codable {
        let device: UInt64?
        let inode: UInt64?
        let volumeToken: UInt64?
        let identifier: [UInt8]?
        let birthTimeBits: UInt64?

        init(_ identity: FileIdentity) {
            birthTimeBits = identity.birthTime?.timeIntervalSinceReferenceDate.bitPattern
            switch identity {
            case .resourceIdentifier(let data, let scanDevice, _):
                device = scanDevice
                inode = nil
                volumeToken = nil
                identifier = Array(data)
            case .fileSystem(let device, let inode, let evidence, _):
                self.device = device
                self.inode = inode
                switch evidence {
                case .volumeToken(let token):
                    volumeToken = token
                    identifier = nil
                case .identifier(let data):
                    volumeToken = nil
                    identifier = Array(data)
                case nil:
                    volumeToken = nil
                    identifier = nil
                }
            }
        }

        var fileIdentity: FileIdentity {
            let birthTime = birthTimeBits.map {
                Date(timeIntervalSinceReferenceDate: Double(bitPattern: $0))
            }
            guard let inode else {
                return .resourceIdentifier(Data(identifier ?? []), scanDevice: device, birthTime: birthTime)
            }
            let evidence: FileIdentity.NativeResourceEvidence? = if let volumeToken {
                .volumeToken(volumeToken)
            } else {
                identifier.map { FileIdentity.NativeResourceEvidence.identifier(Data($0)) }
            }
            return .fileSystem(
                device: device ?? 0, inode: inode, resourceEvidence: evidence, birthTime: birthTime
            )
        }
    }

    nonisolated struct Warning: Codable, Sendable {
        let path: String
        let message: String
        let category: String
        let affectsCoverage: Bool

        init(_ warning: ScanWarning) {
            path = warning.path
            message = warning.message
            category = warning.category.rawValue
            affectsCoverage = warning.affectsCoverage
        }

        var scanWarning: ScanWarning {
            ScanWarning(
                path: path,
                message: message,
                category: ScanWarningCategory(rawValue: category) ?? .fileSystem,
                affectsCoverage: affectsCoverage
            )
        }
    }

    nonisolated struct Metrics: Decodable {
        let filesVisited: Int
        let directoriesVisited: Int
        let bytesDiscovered: Int64
        let currentPath: String
        let discoveredItems: Int
        let completedItems: Int
        let estimatedTotalBytes: Int64
        let volumeCapacity: VolumeCapacitySnapshot?
        let finalizationFraction: Double
        let enumeratedDirectoryCount: Int
        let pendingDirectoryCount: Int
        let discoveredDirectoryCount: Int
        let progressFraction: Double
        let isFinalizing: Bool

        var scanMetrics: ScanMetrics {
            var metrics = ScanMetrics()
            metrics.filesVisited = filesVisited
            metrics.directoriesVisited = directoriesVisited
            metrics.bytesDiscovered = bytesDiscovered
            metrics.currentPath = currentPath == "Summarizing results…"
                ? String(
                    localized: "Summarizing results…",
                    comment: "Progress text shown while a scan is finalizing."
                )
                : currentPath
            metrics.discoveredItems = discoveredItems
            metrics.completedItems = completedItems
            metrics.estimatedTotalBytes = estimatedTotalBytes
            metrics.volumeCapacity = volumeCapacity
            metrics.finalizationFraction = finalizationFraction
            metrics.enumeratedDirectoryCount = enumeratedDirectoryCount
            metrics.pendingDirectoryCount = pendingDirectoryCount
            metrics.discoveredDirectoryCount = discoveredDirectoryCount
            metrics.progressFraction = progressFraction
            metrics.isFinalizing = isFinalizing
            return metrics
        }
    }

    nonisolated struct Finished: Decodable {
        let startedAt: Double
        let finishedAt: Double?
        let isComplete: Bool
        let warnings: [Warning]
        let volumeCapacity: VolumeCapacitySnapshot?
        let expandedDirectories: ExpandedDirectories
    }

    nonisolated struct RescanProgress: Decodable {
        let kind: String
        let path: String?
        let completed: Int?
        let total: Int?
        let readFolderCount: Int?

        var progress: IncrementalRescan.Progress {
            if kind == "reading" {
                .reading(path: path ?? "", completed: completed ?? 0, total: total ?? 0)
            } else {
                .updatingTree(readFolderCount: readFolderCount ?? 0)
            }
        }
    }

    nonisolated struct RescanOutcome: Decodable {
        let kind: String
        let warnings: [Warning]?
        let reason: String?
        let diagnostic: String?
    }

    nonisolated struct Failure: Decodable {
        let kind: String
        let code: Int?
        let message: String?
        let `case`: String?
        let detail: String?

        private var archiveError: ScanArchiveError {
            let detail = detail ?? ""
            return switch `case` ?? "" {
            case "incompleteSnapshot": .incompleteSnapshot
            case "invalidArchivePackage": .invalidArchivePackage(detail)
            case "unsupportedFormat": .unsupportedFormat(detail)
            case "unsupportedVersion": .unsupportedVersion(Int(detail) ?? 0)
            case "topology": .topology(detail)
            case "integrity": .integrity(detail)
            case "stats": .stats(detail)
            case "nodes": .nodes(detail)
            default: .manifest(detail)
            }
        }

        func error(for target: ScanTarget) -> any Error {
            switch kind {
            case "cloudOnlyRoot":
                RustEngineError.cloudOnlyRoot
            case "missingRootNode":
                RustEngineError.missingRootNode
            case "archive":
                archiveError
            case "posix":
                NSError(domain: NSPOSIXErrorDomain, code: code ?? 0, userInfo: [NSURLErrorKey: target.url])
            default:
                RustEngineError.other(message ?? kind)
            }
        }
    }

    nonisolated struct Comparison: Encodable {
        nonisolated struct Scan: Encodable {
            let target: Target
            let warnings: [Warning]

            init(_ snapshot: ScanSnapshot) {
                target = Target(snapshot.target)
                warnings = snapshot.scanWarnings.map(Warning.init)
            }
        }

        let before: Scan
        let after: Scan
    }

    nonisolated struct Reconciliation: Encodable {
        let target: Target
        let capacity: VolumeCapacitySnapshot
        let hasActiveExclusions: Bool
    }

    nonisolated struct FreeSpace: Encodable {
        let bytes: Int64
        let name: String

        init(_ node: FileNodeRecord) {
            bytes = node.allocatedSize
            name = node.name
        }
    }

    nonisolated struct Marks: Encodable {
        let renderedNodeIds: Set<String>
        let aggregateContainerNodeIds: Set<String>
        let queuedRootNodeIds: Set<String>
        let movingRootNodeIds: Set<String>
        let freeSpace: FreeSpace?
    }

    nonisolated struct MarkedNodes: Decodable {
        let queued: Set<String>
        let queuedRoots: Set<String>
        let containingQueued: Set<String>
        let moving: Set<String>
        let movingRoots: Set<String>
        let containingMoving: Set<String>
        let aggregateRoles: [String: String]

        var roleByContainerID: [String: DiscardPileVisualizationOverlayRole] {
            aggregateRoles.compactMapValues { role in
                switch role {
                case "queuedRoot": .queuedRoot
                case "queuedDescendant": .queuedDescendant
                case "containsQueuedItem": .containsQueuedItem
                case "movingToTrashRoot": .movingToTrashRoot
                case "movingToTrashDescendant": .movingToTrashDescendant
                case "containsMovingToTrashItem": .containsMovingToTrashItem
                default: nil
                }
            }
        }
    }

    static func expandedDirectories(of snapshot: ScanSnapshot) -> ExpandedDirectories {
        snapshot.expandedDirectories.mapValues { $0.map(Identity.init) }
    }
}

nonisolated enum RustEngineError: LocalizedError {
    case cloudOnlyRoot
    case missingRootNode
    /// The build has no engine, or one that does not fit.
    case notLoaded
    case other(String)

    var errorDescription: String? {
        switch self {
        case .cloudOnlyRoot:
            String(localized: "The selected item is stored only in cloud storage and has no on-disk data to scan.", comment: "Error shown when the user tries to scan a cloud-only placeholder.")
        case .missingRootNode:
            String(localized: "The scan could not assemble a root node.", comment: "Error shown when a completed scan has no root node.")
        case .notLoaded:
            String(localized: "The scan engine is missing. Install the app again.", comment: "Error shown when the app's scan engine library is missing or damaged.")
        case .other(let message):
            message
        }
    }
}
