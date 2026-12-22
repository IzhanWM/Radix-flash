import Foundation

/// Reads the tree the Rust engine hands over. The layout is described in
/// `crates/radix-ffi/src/tree.rs`; every offset and index is checked, because
/// the store traps on a tree that doesn't add up.
nonisolated enum RustScanTree {
    nonisolated struct MalformedTree: Error {}

    private static let magic: UInt64 = 0x3145_4552_5458_4452 // "RDXTREE1"
    private static let nodesPerChunk = 8_192

    private nonisolated struct Flags: OptionSet, Sendable {
        let rawValue: UInt32

        static let isDirectory = Flags(rawValue: 1)
        static let isSymbolicLink = Flags(rawValue: 1 << 1)
        static let isPackage = Flags(rawValue: 1 << 2)
        static let isAccessible = Flags(rawValue: 1 << 3)
        static let isSelfAccessible = Flags(rawValue: 1 << 4)
        static let isSynthetic = Flags(rawValue: 1 << 5)
        static let isAutoSummarized = Flags(rawValue: 1 << 6)
        static let mayShareDataBlocks = Flags(rawValue: 1 << 7)
        static let hasLastModified = Flags(rawValue: 1 << 8)
        static let hasCloneIdentity = Flags(rawValue: 1 << 9)
        static let hasFileSystemIdentity = Flags(rawValue: 1 << 10)
        static let hasResourceIdentity = Flags(rawValue: 1 << 11)
        static let hasBirthTime = Flags(rawValue: 1 << 12)
        static let hasVolumeToken = Flags(rawValue: 1 << 13)
        static let hasEvidenceIdentifier = Flags(rawValue: 1 << 14)
        static let hasScanDevice = Flags(rawValue: 1 << 15)
        static let hasPath = Flags(rawValue: 1 << 16)
    }

    /// Values packed without alignment. Offsets are checked by the caller.
    private nonisolated struct Column<Value: BitwiseCopyable>: @unchecked Sendable {
        let base: UnsafeRawPointer

        subscript(offset: Int) -> Value {
            base.loadUnaligned(fromByteOffset: offset * MemoryLayout<Value>.size, as: Value.self)
        }
    }

    private nonisolated struct TextColumn: @unchecked Sendable {
        let ends: Column<UInt64>
        let text: UnsafeRawBufferPointer

        func bytes(at offset: Int) throws -> UnsafeRawBufferPointer {
            let start = offset == 0 ? 0 : ends[offset - 1]
            let end = ends[offset]
            guard start <= end, end <= UInt64(text.count) else { throw MalformedTree() }
            return UnsafeRawBufferPointer(rebasing: text[Int(start)..<Int(end)])
        }

        func string(at offset: Int) throws -> String {
            String(decoding: try bytes(at: offset), as: UTF8.self)
        }
    }

    private nonisolated struct Reader {
        private var remaining: UnsafeRawBufferPointer

        init(_ bytes: UnsafeRawBufferPointer) {
            remaining = bytes
        }

        mutating func bytes(_ count: UInt64) throws -> UnsafeRawBufferPointer {
            guard count <= UInt64(remaining.count) else { throw MalformedTree() }
            let result = UnsafeRawBufferPointer(rebasing: remaining[..<Int(count)])
            remaining = UnsafeRawBufferPointer(rebasing: remaining[Int(count)...])
            return result
        }

        mutating func value<Value: BitwiseCopyable>(_ type: Value.Type = Value.self) throws -> Value {
            try bytes(UInt64(MemoryLayout<Value>.size)).loadUnaligned(as: Value.self)
        }

        mutating func string() throws -> String {
            let length: UInt64 = try value()
            return String(decoding: try bytes(length), as: UTF8.self)
        }

        mutating func column<Value: BitwiseCopyable>(
            _ type: Value.Type, count: Int
        ) throws -> Column<Value> {
            // The caller limits `count`, so this cannot overflow.
            let range = try bytes(UInt64(count * MemoryLayout<Value>.size))
            // An empty column is never read.
            return Column(base: range.baseAddress ?? UnsafeRawPointer(bitPattern: 1)!)
        }

        mutating func textColumn(count: Int) throws -> TextColumn {
            let ends = try column(UInt64.self, count: count)
            return TextColumn(ends: ends, text: try bytes(ends[count - 1]))
        }
    }

    private nonisolated struct Identity {
        let flags: Flags
        let device: UInt64
        let inode: UInt64
        let volumeToken: UInt64
        let birthTimeBits: UInt64
        let bytes: UnsafeRawBufferPointer

        var fileIdentity: FileIdentity? {
            let birthTime = flags.contains(.hasBirthTime)
                ? Date(timeIntervalSinceReferenceDate: Double(bitPattern: birthTimeBits)) : nil
            if flags.contains(.hasResourceIdentity) {
                return .resourceIdentifier(
                    Data(bytes),
                    scanDevice: flags.contains(.hasScanDevice) ? device : nil,
                    birthTime: birthTime
                )
            }
            guard flags.contains(.hasFileSystemIdentity) else { return nil }
            let evidence: FileIdentity.NativeResourceEvidence? = if flags.contains(.hasVolumeToken) {
                .volumeToken(volumeToken)
            } else if flags.contains(.hasEvidenceIdentifier) {
                .identifier(Data(bytes))
            } else {
                nil
            }
            return .fileSystem(device: device, inode: inode, resourceEvidence: evidence, birthTime: birthTime)
        }
    }

    /// The per-node columns.
    private nonisolated struct Columns: Sendable {
        let wide: [Column<UInt64>]
        let flags: Column<UInt32>
        let ids: TextColumn
        let names: TextColumn
        let paths: TextColumn
        let identityBytes: TextColumn

        func node(at offset: Int, target: ScanTarget) throws -> FileNodeRecord {
            func signed(_ column: Int) -> Int64 { Int64(bitPattern: wide[column][offset]) }
            let flags = Flags(rawValue: self.flags[offset])
            let isDirectory = flags.contains(.isDirectory)
            let url: URL? = if offset == 0 || flags.contains(.isSynthetic) {
                target.url
            } else if flags.contains(.hasPath) {
                URL(
                    filePath: try paths.string(at: offset),
                    directoryHint: isDirectory ? .isDirectory : .notDirectory
                )
            } else {
                nil
            }
            return FileNodeRecord(
                id: try ids.string(at: offset),
                url: url,
                name: try names.string(at: offset),
                isDirectory: isDirectory,
                isSymbolicLink: flags.contains(.isSymbolicLink),
                allocatedSize: signed(0),
                unduplicatedAllocatedSize: signed(1),
                dataAllocatedSize: signed(2),
                logicalSize: signed(3),
                descendantFileCount: Int(signed(4)),
                lastModified: flags.contains(.hasLastModified)
                    ? Date(timeIntervalSinceReferenceDate: Double(bitPattern: wide[5][offset])) : nil,
                fileIdentity: Identity(
                    flags: flags,
                    device: wide[9][offset],
                    inode: wide[10][offset],
                    volumeToken: wide[11][offset],
                    birthTimeBits: wide[12][offset],
                    bytes: try identityBytes.bytes(at: offset)
                ).fileIdentity,
                linkCount: wide[6][offset],
                cloneIdentity: flags.contains(.hasCloneIdentity)
                    ? CloneIdentity(device: wide[7][offset], cloneID: wide[8][offset]) : nil,
                mayShareDataBlocks: flags.contains(.mayShareDataBlocks),
                isPackage: flags.contains(.isPackage),
                isAccessible: flags.contains(.isAccessible),
                isSelfAccessible: flags.contains(.isSelfAccessible),
                isSynthetic: flags.contains(.isSynthetic),
                isAutoSummarized: flags.contains(.isAutoSummarized)
            )
        }
    }

    /// `bytes` only has to be valid during the call.
    static func store(
        from bytes: UnsafeRawBufferPointer,
        target: ScanTarget,
        cancellation: ParallelCancellation
    ) throws -> FileTreeStore {
        var reader = Reader(bytes)
        guard try reader.value(UInt64.self) == magic else { throw MalformedTree() }
        let nodeCount = try reader.value(UInt64.self)
        guard nodeCount > 0, nodeCount < UInt64(UInt32.max) else { throw MalformedTree() }
        let count = Int(nodeCount)
        let stats = ScanAggregateStats(
            totalAllocatedSize: try reader.value(),
            totalLogicalSize: try reader.value(),
            fileCount: try reader.value(),
            directoryCount: try reader.value(),
            accessibleItemCount: try reader.value(),
            inaccessibleItemCount: try reader.value()
        )
        let wide = try (0..<13).map { _ in try reader.column(UInt64.self, count: count) }
        let flags = try reader.column(UInt32.self, count: count)
        let parents = try reader.column(UInt32.self, count: count)
        let childStarts = try reader.column(UInt32.self, count: count)
        let childCounts = try reader.column(UInt32.self, count: count)
        let children = try reader.column(UInt32.self, count: count - 1)
        let columns = Columns(
            wide: wide,
            flags: flags,
            ids: try reader.textColumn(count: count),
            names: try reader.textColumn(count: count),
            paths: try reader.textColumn(count: count),
            identityBytes: try reader.textColumn(count: count)
        )

        let chunks = try ParallelWork.map(
            count: (count + nodesPerChunk - 1) / nodesPerChunk, cancellation: cancellation
        ) { chunk in
            try (chunk * nodesPerChunk..<min((chunk + 1) * nodesPerChunk, count)).map {
                try columns.node(at: $0, target: target)
            }
        }
        var nodes: [FileNodeRecord] = []
        nodes.reserveCapacity(count)
        for chunk in chunks { nodes.append(contentsOf: chunk) }
        guard nodes[0].id == target.id else { throw MalformedTree() }

        let (childSpans, childIndices) = try topology(
            count: count, parents: parents, childStarts: childStarts, childCounts: childCounts, children: children
        )
        var store = FileTreeStore(
            verifiedRootIndex: FileTreeNodeIndex(rawValue: 0),
            nodes: nodes,
            nodeIDIndex: .table(try FileTreeNodeIDTable(nodes: nodes, cancellation: cancellation)),
            parentRawIndices: (0..<count).map { parents[$0] },
            childSpans: childSpans,
            childIndices: childIndices,
            orderedNodeIndices: (0..<UInt32(count)).map(FileTreeNodeIndex.init(rawValue:)),
            aggregateStats: stats
        )
        store.summarizedAllocations = try summaries(from: &reader)
        return store
    }

    /// Checks that the spans cover the children in order, and that each child
    /// names the parent whose span holds it and comes after it.
    private static func topology(
        count: Int,
        parents: Column<UInt32>,
        childStarts: Column<UInt32>,
        childCounts: Column<UInt32>,
        children: Column<UInt32>
    ) throws -> ([FileTreeChildSpan], [FileTreeNodeIndex]) {
        guard parents[0] == .max else { throw MalformedTree() }
        var spans: [FileTreeChildSpan] = []
        spans.reserveCapacity(count)
        var childIndices: [FileTreeNodeIndex] = []
        childIndices.reserveCapacity(count - 1)
        for parent in 0..<count {
            let childCount = Int(childCounts[parent])
            guard Int(childStarts[parent]) == childIndices.count,
                  childCount <= count - 1 - childIndices.count else { throw MalformedTree() }
            spans.append(FileTreeChildSpan(start: childStarts[parent], count: childCounts[parent]))
            for _ in 0..<childCount {
                let child = children[childIndices.count]
                guard Int(child) > parent, Int(child) < count, parents[Int(child)] == UInt32(parent) else {
                    throw MalformedTree()
                }
                childIndices.append(FileTreeNodeIndex(rawValue: child))
            }
        }
        guard childIndices.count == count - 1 else { throw MalformedTree() }
        return (spans, childIndices)
    }

    /// Replays the linked and cloned files hidden in packages and grouped
    /// folders, which rescans need to keep shared storage counted once.
    private static func summaries(
        from reader: inout Reader
    ) throws -> [String: SharedAllocationDeduplicator.Summary] {
        var summaries: [String: SharedAllocationDeduplicator.Summary] = [:]
        let summaryCount: UInt64 = try reader.value()
        for _ in 0..<summaryCount {
            let ownerID = try reader.string()
            let minimumAllocatedSize: Int64 = try reader.value()
            var claims = SharedAllocationOwnerAccumulator()
            let memberCount: UInt64 = try reader.value()
            for _ in 0..<memberCount {
                claims.recordSummarizedMember(try claim(from: &reader))
            }
            summaries[ownerID] = SharedAllocationDeduplicator.Summary(
                claims: claims, minimumAllocatedSize: minimumAllocatedSize
            )
        }
        return summaries
    }

    private static func claim(from reader: inout Reader) throws -> SharedAllocationClaim {
        let flags = Flags(rawValue: try reader.value())
        let device: UInt64 = try reader.value()
        let inode: UInt64 = try reader.value()
        let volumeToken: UInt64 = try reader.value()
        let birthTimeBits: UInt64 = try reader.value()
        let cloneDevice: UInt64 = try reader.value()
        let cloneID: UInt64 = try reader.value()
        let allocatedSize: Int64 = try reader.value()
        let cloneAllocatedSize: Int64 = try reader.value()
        let linkCount: UInt64 = try reader.value()
        let identityLength: UInt64 = try reader.value()
        let identity = Identity(
            flags: flags,
            device: device,
            inode: inode,
            volumeToken: volumeToken,
            birthTimeBits: birthTimeBits,
            bytes: try reader.bytes(identityLength)
        )
        return SharedAllocationClaim(
            hardLinkIdentity: identity.fileIdentity,
            cloneIdentity: flags.contains(.hasCloneIdentity)
                ? CloneIdentity(device: cloneDevice, cloneID: cloneID) : nil,
            ownerNodeID: try reader.string(),
            path: try reader.string(),
            allocatedSize: allocatedSize,
            cloneAllocatedSize: cloneAllocatedSize,
            linkCount: linkCount
        )
    }
}
