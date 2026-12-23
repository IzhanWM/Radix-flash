import Darwin
import Foundation

nonisolated struct CloneIdentity: Hashable, Sendable {
    let device: UInt64
    let cloneID: UInt64
}

nonisolated enum FileIdentity: Hashable, Sendable {
    enum NativeResourceEvidence: Sendable {
        case volumeToken(UInt64)
        case identifier(Data)
    }

    case resourceIdentifier(Data, scanDevice: UInt64? = nil, birthTime: Date? = nil)
    case fileSystem(device: UInt64, inode: UInt64, resourceEvidence: NativeResourceEvidence? = nil, birthTime: Date? = nil)

    nonisolated init(device: UInt64, inode: UInt64, volumeToken: UInt64? = nil, birthTime: Date? = nil) {
        self = .fileSystem(
            device: device, inode: inode,
            resourceEvidence: volumeToken.map(NativeResourceEvidence.volumeToken), birthTime: birthTime
        )
    }

    nonisolated init(fileSystemStatus status: stat) {
        // dev_t is signed; preserve negative device IDs without trapping.
        self.init(
            device: UInt64(truncatingIfNeeded: status.st_dev),
            inode: UInt64(status.st_ino),
            birthTime: Self.birthTime(from: status.st_birthtimespec)
        )
    }

    nonisolated init(resourceIdentifier: Data, birthTime: Date? = nil) {
        self = .resourceIdentifier(resourceIdentifier, birthTime: birthTime)
    }

    static func birthTime(from value: timespec) -> Date? {
        // Darwin returns a zero timespec when the filesystem lacks birth time.
        guard value.tv_sec != 0 || value.tv_nsec != 0 else { return nil }
        // Use Foundation's reference epoch so equivalent resource dates compare exactly.
        return Date(
            timeIntervalSinceReferenceDate: Double(value.tv_sec) - Date.timeIntervalBetween1970AndReferenceDate +
                Double(value.tv_nsec) / 1_000_000_000
        )
    }

    var birthTime: Date? {
        switch self {
        case .resourceIdentifier(_, _, let birthTime), .fileSystem(_, _, _, let birthTime):
            birthTime
        }
    }

    var trashResourceIdentifier: Data? {
        switch self {
        case .resourceIdentifier(let data, _, _), .fileSystem(_, _, .identifier(let data), _):
            data
        case .fileSystem:
            nil
        }
    }

    func hasConflictingTrashEvidence(with other: Self) -> Bool {
        if let identifier = trashResourceIdentifier, let otherIdentifier = other.trashResourceIdentifier,
           identifier != otherIdentifier { return true }
        guard let birthTime, let otherBirthTime = other.birthTime else { return false }
        return birthTime != otherBirthTime
    }

    nonisolated var isFileSystemIdentity: Bool {
        if case .fileSystem = self {
            return true
        }
        return false
    }

    nonisolated var fileSystemDeviceID: UInt64? {
        if case .fileSystem(let device, _, _, _) = self {
            return device
        }
        return nil
    }

    /// Supplementary metadata must not change identity equality or hashing.
    static func == (lhs: Self, rhs: Self) -> Bool {
        switch (lhs, rhs) {
        case let (.resourceIdentifier(lhs, _, _), .resourceIdentifier(rhs, _, _)):
            return lhs == rhs
        case let (.fileSystem(lhsDevice, lhsInode, _, _), .fileSystem(rhsDevice, rhsInode, _, _)):
            return lhsDevice == rhsDevice && lhsInode == rhsInode
        default:
            return false
        }
    }

    func hash(into hasher: inout Hasher) {
        switch self {
        case .resourceIdentifier(let data, _, _):
            hasher.combine(0)
            hasher.combine(data)
        case .fileSystem(let device, let inode, _, _):
            hasher.combine(1)
            hasher.combine(device)
            hasher.combine(inode)
        }
    }

    struct DarwinIdentity: Hashable, Sendable {
        let fileID: UInt64
        let volumeToken: UInt64
    }

    /// Darwin's archived resource identifier contains a file ID and volume
    /// token. Only bridge the known 16-byte encoding; unfamiliar forms retain
    /// their opaque identity. Native identities can preserve the same token.
    var darwinIdentity: DarwinIdentity? {
        switch self {
        case .fileSystem(_, let inode, .volumeToken(let token), _):
            return DarwinIdentity(fileID: inode, volumeToken: token)
        case .fileSystem(_, let inode, .identifier(let data), _):
            guard let identity = Self.decodeDarwinIdentity(data), identity.fileID == inode else { return nil }
            return identity
        case .fileSystem:
            return nil
        case .resourceIdentifier(let data, _, _):
            return Self.decodeDarwinIdentity(data)
        }
    }

    private static func decodeDarwinIdentity(_ data: Data) -> DarwinIdentity? {
        guard data.count == MemoryLayout<UInt64>.size * 2 else { return nil }
        return data.withUnsafeBytes { bytes in
            DarwinIdentity(
                fileID: UInt64(littleEndian: bytes.loadUnaligned(as: UInt64.self)),
                volumeToken: UInt64(littleEndian: bytes.loadUnaligned(
                    fromByteOffset: MemoryLayout<UInt64>.size, as: UInt64.self
                ))
            )
        }
    }

    /// The form that identities from different sources share where possible.
    var comparable: Self { isFileSystemIdentity ? self : scanFileSystemIdentity ?? self }

    var scanFileSystemIdentity: Self? {
        switch self {
        case .fileSystem:
            self
        case .resourceIdentifier(_, let device, let birthTime):
            if let device, let identity = darwinIdentity {
                .fileSystem(device: device, inode: identity.fileID, birthTime: birthTime)
            } else {
                nil
            }
        }
    }

    func preservingScanDevice(from statusIdentity: FileIdentity?) -> Self {
        // Prefetched metadata and lstat may observe different files at the same path.
        guard case .resourceIdentifier(let data, _, let birthTime) = self,
              let statusIdentity,
              case .fileSystem(let device, let inode, _, _) = statusIdentity,
              darwinIdentity?.fileID == inode,
              !hasConflictingTrashEvidence(with: statusIdentity) else { return self }
        return .resourceIdentifier(data, scanDevice: device, birthTime: birthTime)
    }

    func preservingResourceIdentity(from resourceIdentity: FileIdentity?, isDirectory: Bool) -> Self {
        guard case .fileSystem(let device, let inode, let evidence, _) = self else { return self }
        // A later stat can provide an accounting key, but Trash needs evidence from the prefetched entry.
        guard let resourceIdentity, let identifier = resourceIdentity.trashResourceIdentifier else {
            return .fileSystem(device: device, inode: inode, resourceEvidence: evidence)
        }
        // On some volumes a directory's resource ID and stat inode have separate namespaces.
        if !isDirectory, resourceIdentity.darwinIdentity?.fileID != inode ||
            hasConflictingTrashEvidence(with: resourceIdentity) {
            return resourceIdentity
        }
        return .fileSystem(
            device: device, inode: inode, resourceEvidence: .identifier(identifier), birthTime: resourceIdentity.birthTime
        )
    }
}
