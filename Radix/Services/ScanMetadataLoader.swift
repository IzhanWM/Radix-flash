import Darwin
import Foundation

/// Reads what the app needs to know of one item right now. Scans read theirs in
/// Rust.
nonisolated struct ScanMetadataLoader: Sendable {
    private static let resourceKeys: Set<URLResourceKey> = [
        .isDirectoryKey,
        .isSymbolicLinkKey,
        .totalFileAllocatedSizeKey,
        .fileAllocatedSizeKey,
        .totalFileSizeKey,
        .fileSizeKey,
        .creationDateKey,
        .contentModificationDateKey,
        .fileResourceIdentifierKey
    ]
    private static let volumeResourceKeys: Set<URLResourceKey> = [
        .volumeAvailableCapacityKey,
        .volumeTotalCapacityKey
    ]

    /// Reads a URL that may have been read before. A URL keeps the values of its first
    /// read, so one stored in a scan would report the folder as it was back then.
    func currentMetadata(for url: URL, includeVolumeDetails: Bool = false) throws -> NodeMetadata {
        var url = url
        url.removeAllCachedResourceValues()
        return try metadata(for: url, includeVolumeDetails: includeVolumeDetails)
    }

    func metadata(for url: URL, includeVolumeDetails: Bool = false) throws -> NodeMetadata {
        let keys = includeVolumeDetails ? Self.resourceKeys.union(Self.volumeResourceKeys) : Self.resourceKeys
        let values = try url.resourceValues(forKeys: keys)
        let status = Self.status(of: url)
        let isDirectory = values.isDirectory ?? false
        let isSymbolicLink = values.isSymbolicLink ?? false
        let resourceIdentity = (values.fileResourceIdentifier as? Data).map {
            FileIdentity(resourceIdentifier: $0, birthTime: values.creationDate)
        }
        let statusIdentity = status.map(FileIdentity.init(fileSystemStatus:))
        // As in a scan: linked files need an identity that all of their paths share.
        let usesStatusIdentity = isDirectory || isSymbolicLink || (status?.st_nlink ?? 1) > 1
        let identity = (usesStatusIdentity ? statusIdentity ?? resourceIdentity : resourceIdentity)?
            .preservingResourceIdentity(from: resourceIdentity, isDirectory: isDirectory && !isSymbolicLink)
            .preservingScanDevice(from: statusIdentity)

        return NodeMetadata(
            isDirectory: isDirectory,
            isSymbolicLink: isSymbolicLink,
            logicalSize: Int64(values.totalFileSize ?? values.fileSize ?? 0),
            allocatedSize: Int64(values.totalFileAllocatedSize ?? values.fileAllocatedSize ?? 0),
            lastModified: values.contentModificationDate,
            volumeCapacity: includeVolumeDetails ? Self.volumeCapacity(of: url, values) : nil,
            fileIdentity: identity
        )
    }

    func fileSystemIdentity(at url: URL) throws -> FileIdentity {
        guard let status = Self.status(of: url) else {
            throw NSError(domain: NSPOSIXErrorDomain, code: Int(ESTALE), userInfo: [NSURLErrorKey: url])
        }
        return FileIdentity(fileSystemStatus: status)
    }

    private static func volumeCapacity(of url: URL, _ values: URLResourceValues) -> VolumeCapacitySnapshot? {
        guard let total = values.volumeTotalCapacity, let available = values.volumeAvailableCapacity else {
            return nil
        }
        return VolumeCapacitySnapshot(
            totalCapacity: Int64(total),
            availableCapacity: Int64(available),
            availableCapacityForImportantUsage: try? url.resourceValues(
                forKeys: [.volumeAvailableCapacityForImportantUsageKey]
            ).volumeAvailableCapacityForImportantUsage
        )
    }

    private static func status(of url: URL) -> stat? {
        var status = stat()
        let result = url.withUnsafeFileSystemRepresentation { path in
            path.map { lstat($0, &status) } ?? -1
        }
        return result == 0 ? status : nil
    }
}

nonisolated struct NodeMetadata: Sendable {
    let isDirectory: Bool
    let isSymbolicLink: Bool
    let logicalSize: Int64
    let allocatedSize: Int64
    let lastModified: Date?
    let volumeCapacity: VolumeCapacitySnapshot?
    let fileIdentity: FileIdentity?
}
