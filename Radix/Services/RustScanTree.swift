import Foundation

/// The packed values that go to and from Rust: nodes, as `crates/radix-ffi/src/tree.rs`
/// describes them, and what operations return. Every length is checked.
nonisolated enum RustScanTree {
    nonisolated struct MalformedTree: Error {}

    private static let magic: UInt64 = 0x3245_4552_5458_4452 // "RDXTREE2"

    nonisolated struct Flags: OptionSet, Sendable {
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

    nonisolated struct Reader {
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
    }

    nonisolated struct Identity {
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

    /// Packs a tree as `crates/radix-ffi/src/tree.rs` describes.
    static func bytes(root: FileNodeRecord, childrenByID: [String: [FileNodeRecord]]) -> Data {
        var bytes = Data()
        bytes.append(value: magic)
        bytes.append(node: root)
        bytes.append(value: UInt64(childrenByID.count))
        for (id, children) in childrenByID {
            bytes.append(text: id.utf8)
            bytes.append(value: UInt64(children.count))
            for child in children { bytes.append(node: child) }
        }
        return bytes
    }
}

private nonisolated extension Data {
    mutating func append<Value: BitwiseCopyable>(value: Value) {
        Swift.withUnsafeBytes(of: value) { append(contentsOf: $0) }
    }

    /// A text with its length before it.
    mutating func append(text: some Collection<UInt8>) {
        append(value: UInt64(text.count))
        append(contentsOf: text)
    }

    mutating func append(node: FileNodeRecord) {
        var flags: RustScanTree.Flags = []
        if node.isDirectory { flags.insert(.isDirectory) }
        if node.isSymbolicLink { flags.insert(.isSymbolicLink) }
        if node.isPackage { flags.insert(.isPackage) }
        if node.isAccessible { flags.insert(.isAccessible) }
        if node.isSelfAccessible { flags.insert(.isSelfAccessible) }
        if node.isSynthetic { flags.insert(.isSynthetic) }
        if node.isAutoSummarized { flags.insert(.isAutoSummarized) }
        if node.mayShareDataBlocks { flags.insert(.mayShareDataBlocks) }
        if node.lastModified != nil { flags.insert(.hasLastModified) }
        if node.cloneIdentity != nil { flags.insert(.hasCloneIdentity) }

        var device: UInt64 = 0
        var inode: UInt64 = 0
        var volumeToken: UInt64 = 0
        var identityBytes = Data()
        switch node.fileIdentity {
        case .resourceIdentifier(let identifier, let scanDevice, _):
            flags.insert(.hasResourceIdentity)
            if scanDevice != nil { flags.insert(.hasScanDevice) }
            device = scanDevice ?? 0
            identityBytes = identifier
        case .fileSystem(let fileDevice, let fileNumber, let evidence, _):
            flags.insert(.hasFileSystemIdentity)
            device = fileDevice
            inode = fileNumber
            switch evidence {
            case .volumeToken(let token):
                flags.insert(.hasVolumeToken)
                volumeToken = token
            case .identifier(let identifier):
                flags.insert(.hasEvidenceIdentifier)
                identityBytes = identifier
            case nil:
                break
            }
        case nil:
            break
        }
        let birthTime = node.fileIdentity?.birthTime
        if birthTime != nil { flags.insert(.hasBirthTime) }
        let path = node.explicitURL?.path ?? node.id
        if path != node.id { flags.insert(.hasPath) }

        append(value: flags.rawValue)
        for size in [
            node.allocatedSize, node.unduplicatedAllocatedSize, node.dataAllocatedSize, node.logicalSize,
            Int64(node.descendantFileCount)
        ] {
            append(value: size)
        }
        append(value: node.lastModified?.timeIntervalSinceReferenceDate ?? 0)
        append(value: node.linkCount)
        append(value: node.cloneIdentity?.device ?? 0)
        append(value: node.cloneIdentity?.cloneID ?? 0)
        append(value: device)
        append(value: inode)
        append(value: volumeToken)
        append(value: birthTime?.timeIntervalSinceReferenceDate ?? 0)
        append(text: node.id.utf8)
        append(text: node.name.utf8)
        append(text: path == node.id ? Data() : Data(path.utf8))
        append(text: identityBytes)
    }
}
