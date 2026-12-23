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

            let since: Double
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

        func error(for target: ScanTarget) -> any Error {
            switch kind {
            case "cloudOnlyRoot":
                RustEngineError.cloudOnlyRoot
            case "missingRootNode":
                RustEngineError.missingRootNode
            case "posix":
                NSError(domain: NSPOSIXErrorDomain, code: code ?? 0, userInfo: [NSURLErrorKey: target.url])
            default:
                RustEngineError.other(message ?? kind)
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
    case other(String)

    var errorDescription: String? {
        switch self {
        case .cloudOnlyRoot:
            String(localized: "The selected item is stored only in cloud storage and has no on-disk data to scan.", comment: "Error shown when the user tries to scan a cloud-only placeholder.")
        case .missingRootNode:
            String(localized: "The scan could not assemble a root node.", comment: "Error shown when a completed scan has no root node.")
        case .other(let message):
            message
        }
    }
}
