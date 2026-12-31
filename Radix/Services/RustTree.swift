import CoreGraphics
import Darwin
import Foundation
import SwiftUI

/// A scan tree that stays in Rust (`crates/radix-ffi/src/handle.rs`).
/// `FileTreeStore` reads it through this handle, one node at a time, so a
/// finished scan never has to be copied. A tree never changes once made.
nonisolated final class RustTree: @unchecked Sendable {
    /// The library's functions. It is never unloaded, so these stay valid.
    nonisolated struct Functions: @unchecked Sendable {
        fileprivate typealias Free = @convention(c) (UnsafeMutableRawPointer?) -> Void
        fileprivate typealias Info = @convention(c) (UnsafeRawPointer?, UnsafeMutablePointer<UInt64>?) -> Void
        fileprivate typealias Node = @convention(c) (UnsafeRawPointer?, UInt32, UnsafeMutablePointer<UInt64>?) -> Bool
        fileprivate typealias Find = @convention(c) (UnsafeRawPointer?, UnsafePointer<UInt8>?, Int) -> UInt32
        fileprivate typealias Parent = @convention(c) (UnsafeRawPointer?, UInt32) -> UInt32
        fileprivate typealias Children = @convention(c) (
            UnsafeRawPointer?, UInt32, UnsafeMutablePointer<UnsafeRawPointer?>?
        ) -> Int
        fileprivate typealias New = @convention(c) (
            UnsafePointer<UInt8>?, Int, UnsafeMutableRawPointer?,
            @convention(c) (UnsafeMutableRawPointer?, Bool, UnsafePointer<UInt8>?, Int) -> Void
        ) -> Int32
        fileprivate typealias Call = @convention(c) (
            UnsafeRawPointer?, UnsafeRawPointer?, UInt32, UnsafePointer<UInt8>?, Int, UnsafeMutableRawPointer?,
            @convention(c) (UnsafeMutableRawPointer?) -> Bool,
            @convention(c) (UnsafeMutableRawPointer?, Bool, UnsafePointer<UInt8>?, Int) -> Void
        ) -> Int32

        fileprivate let new: New
        fileprivate let free: Free
        fileprivate let info: Info
        fileprivate let node: Node
        fileprivate let find: Find
        fileprivate let parent: Parent
        fileprivate let children: Children
        fileprivate let call: Call

        init?(library: UnsafeMutableRawPointer) {
            guard let new = dlsym(library, "radix_tree_new"),
                  let free = dlsym(library, "radix_tree_free"),
                  let info = dlsym(library, "radix_tree_info"),
                  let node = dlsym(library, "radix_tree_node"),
                  let find = dlsym(library, "radix_tree_find"),
                  let parent = dlsym(library, "radix_tree_parent"),
                  let children = dlsym(library, "radix_tree_children"),
                  let call = dlsym(library, "radix_tree_call") else { return nil }
            self.new = unsafeBitCast(new, to: New.self)
            self.free = unsafeBitCast(free, to: Free.self)
            self.info = unsafeBitCast(info, to: Info.self)
            self.node = unsafeBitCast(node, to: Node.self)
            self.find = unsafeBitCast(find, to: Find.self)
            self.parent = unsafeBitCast(parent, to: Parent.self)
            self.children = unsafeBitCast(children, to: Children.self)
            self.call = unsafeBitCast(call, to: Call.self)
        }
    }

    /// `Operation` in `handle.rs`.
    nonisolated enum Operation: UInt32 {
        case remove = 1, scope, treemap, sunburst, search, dropSearchIndex, folderContents
        case hasUnchangedFolder, compare, replace, markNodes, reconcileCapacity
    }

    private static let infoWords = 10
    private static let nodeWords = 22

    let nodeCount: Int
    /// Every node index is below this.
    let nodeIndexUpperBound: Int
    let rootIndex: FileTreeNodeIndex
    let aggregateStats: ScanAggregateStats

    private let handle: UnsafeMutableRawPointer
    private let functions: Functions
    private let target: ScanTarget
    /// The root's URL, unless its ID already determines it.
    private let explicitRootURL: URL?
    /// `nodeCount` node indices in display order.
    private let order: UnsafeRawPointer?

    /// Takes over the tree whose address is in `bytes`.
    init?(address bytes: UnsafeRawBufferPointer, target: ScanTarget, functions: Functions) {
        guard bytes.count == MemoryLayout<UInt64>.size,
              let handle = UnsafeMutableRawPointer(bitPattern: UInt(bytes.loadUnaligned(as: UInt64.self))) else {
            return nil
        }
        var info = [UInt64](repeating: 0, count: Self.infoWords)
        functions.info(handle, &info)
        nodeCount = Int(info[0])
        nodeIndexUpperBound = Int(info[1])
        rootIndex = FileTreeNodeIndex(rawValue: UInt32(truncatingIfNeeded: info[2]))
        aggregateStats = ScanAggregateStats(
            totalAllocatedSize: Int64(bitPattern: info[3]),
            totalLogicalSize: Int64(bitPattern: info[4]),
            fileCount: Int(Int64(bitPattern: info[5])),
            directoryCount: Int(Int64(bitPattern: info[6])),
            accessibleItemCount: Int(Int64(bitPattern: info[7])),
            inaccessibleItemCount: Int(Int64(bitPattern: info[8]))
        )
        order = UnsafeRawPointer(bitPattern: UInt(info[9]))
        self.handle = handle
        self.functions = functions
        self.target = target
        explicitRootURL = FileNodeRecord.explicitURL(target.url, id: target.id, isDirectory: true)
    }

    /// Makes a tree of nodes that no scan found.
    static func make(
        root: FileNodeRecord, childrenByID: [String: [FileNodeRecord]], functions: Functions
    ) throws -> RustTree {
        let bytes = RustScanTree.bytes(root: root, childrenByID: childrenByID)
        let answer = RustAnswer()
        let status = withExtendedLifetime(answer) {
            bytes.withUnsafeBytes { bytes in
                functions.new(
                    bytes.bindMemory(to: UInt8.self).baseAddress, bytes.count,
                    Unmanaged.passUnretained(answer).toOpaque(), receiveRustAnswer
                )
            }
        }
        // Rust stores no names for places, only paths.
        let target = ScanTarget(id: root.id, url: root.url, displayName: root.name, kind: .folder)
        guard status == 0,
              let tree = answer.data.withUnsafeBytes({ RustTree(address: $0, target: target, functions: functions) })
        else { throw RustScanTree.MalformedTree() }
        return tree
    }

    deinit { functions.free(handle) }

    /// For calls into the engine; only valid while this object lives.
    var address: UnsafeRawPointer { UnsafeRawPointer(handle) }

    // MARK: - Reading

    var orderedNodeIndices: [FileTreeNodeIndex] {
        withExtendedLifetime(self) { Self.indices(at: order, count: nodeCount) }
    }

    func nodeIndex(id: String) -> FileTreeNodeIndex? {
        var id = id
        return id.withUTF8 { index(functions.find(handle, $0.baseAddress, $0.count)) }
    }

    func parentIndex(of nodeIndex: FileTreeNodeIndex) -> FileTreeNodeIndex? {
        index(functions.parent(handle, nodeIndex.rawValue))
    }

    func childIndices(of nodeIndex: FileTreeNodeIndex) -> [FileTreeNodeIndex] {
        withExtendedLifetime(self) {
            var children: UnsafeRawPointer?
            let count = functions.children(handle, nodeIndex.rawValue, &children)
            return Self.indices(at: children, count: count)
        }
    }

    func childCount(of nodeIndex: FileTreeNodeIndex) -> Int {
        var children: UnsafeRawPointer?
        return functions.children(handle, nodeIndex.rawValue, &children)
    }

    func node(at nodeIndex: FileTreeNodeIndex) -> FileNodeRecord? {
        withExtendedLifetime(self) {
            withUnsafeTemporaryAllocation(of: UInt64.self, capacity: Self.nodeWords) { words in
                guard functions.node(handle, nodeIndex.rawValue, words.baseAddress) else { return nil }
                return record(from: UnsafeBufferPointer(words))
            }
        }
    }

    private func record(from words: UnsafeBufferPointer<UInt64>) -> FileNodeRecord {
        func signed(_ word: Int) -> Int64 { Int64(bitPattern: words[word]) }
        func bytes(_ word: Int) -> UnsafeRawBufferPointer {
            UnsafeRawBufferPointer(
                start: UnsafeRawPointer(bitPattern: UInt(words[word])), count: Int(words[word + 1])
            )
        }
        let flags = RustScanTree.Flags(rawValue: UInt32(truncatingIfNeeded: words[0]))
        let isDirectory = flags.contains(.isDirectory)
        let id = String(decoding: bytes(14), as: UTF8.self)
        let path = flags.contains(.hasPath) ? String(decoding: bytes(18), as: UTF8.self) : id
        let url: URL? = if path == target.id {
            // Also free space and the like, which are not anywhere else.
            isDirectory && path == id ? explicitRootURL : target.url
        } else if path != id {
            URL(filePath: path, directoryHint: isDirectory ? .isDirectory : .notDirectory)
        } else {
            nil
        }
        return FileNodeRecord(
            id: id,
            url: url,
            name: String(decoding: bytes(16), as: UTF8.self),
            isDirectory: isDirectory,
            isSymbolicLink: flags.contains(.isSymbolicLink),
            allocatedSize: signed(1),
            unduplicatedAllocatedSize: signed(2),
            dataAllocatedSize: signed(3),
            logicalSize: signed(4),
            descendantFileCount: Int(signed(5)),
            lastModified: flags.contains(.hasLastModified)
                ? Date(timeIntervalSinceReferenceDate: Double(bitPattern: words[6])) : nil,
            fileIdentity: RustScanTree.Identity(
                flags: flags,
                device: words[10],
                inode: words[11],
                volumeToken: words[12],
                birthTimeBits: words[13],
                bytes: bytes(20)
            ).fileIdentity,
            linkCount: words[7],
            cloneIdentity: flags.contains(.hasCloneIdentity)
                ? CloneIdentity(device: words[8], cloneID: words[9]) : nil,
            mayShareDataBlocks: flags.contains(.mayShareDataBlocks),
            isPackage: flags.contains(.isPackage),
            isAccessible: flags.contains(.isAccessible),
            isSelfAccessible: flags.contains(.isSelfAccessible),
            isSynthetic: flags.contains(.isSynthetic),
            isAutoSummarized: flags.contains(.isAutoSummarized)
        )
    }

    private func index(_ rawValue: UInt32) -> FileTreeNodeIndex? {
        rawValue == .max ? nil : FileTreeNodeIndex(rawValue: rawValue)
    }

    private static func indices(at address: UnsafeRawPointer?, count: Int) -> [FileTreeNodeIndex] {
        guard let address, count > 0 else { return [] }
        return UnsafeBufferPointer(start: address.assumingMemoryBound(to: UInt32.self), count: count)
            .map(FileTreeNodeIndex.init(rawValue:))
    }

    // MARK: - Changing

    private nonisolated struct NodeIDs: Encodable {
        let nodeIds: [String]
    }

    private nonisolated struct NodeID: Encodable {
        let nodeId: String
    }

    func removingSubtrees(rootedAt nodeIDs: [String], cancellationCheck: () throws -> Void) throws -> RustTree {
        guard let tree = try newTree(.remove, NodeIDs(nodeIds: nodeIDs), cancellationCheck) else {
            throw RustScanTree.MalformedTree()
        }
        return tree
    }

    /// A view of one folder that shares this tree's memory.
    func logicalScope(rootedAt nodeID: String, cancellationCheck: () throws -> Void) throws -> RustTree? {
        try newTree(.scope, NodeID(nodeId: nodeID), cancellationCheck)
    }

    /// This tree with `replacement` in place of one node, or `nil` when there is
    /// no such node.
    func replacingNode(
        id nodeID: String, with replacement: RustTree, cancellationCheck: () throws -> Void
    ) throws -> RustTree? {
        try newTree(.replace, NodeID(nodeId: nodeID), other: replacement, cancellationCheck)
    }

    private func newTree(
        _ operation: Operation,
        _ request: some Encodable,
        other: RustTree? = nil,
        _ cancellationCheck: () throws -> Void
    ) throws -> RustTree? {
        var tree: RustTree?
        try call(operation, JSONEncoder().encode(request), other: other, cancellationCheck) {
            tree = RustTree(address: $0, target: target, functions: functions)
        }
        return tree
    }

    /// This tree with the entry for space that no file accounts for brought up
    /// to date.
    func reconcilingCapacity(
        _ capacity: VolumeCapacitySnapshot, of target: ScanTarget, hasActiveExclusions: Bool
    ) throws -> RustTree {
        let request = RustMessage.Reconciliation(
            target: .init(target), capacity: capacity, hasActiveExclusions: hasActiveExclusions
        )
        guard let tree = try newTree(.reconcileCapacity, request, {}) else { throw RustScanTree.MalformedTree() }
        return tree
    }

    /// Whether `contents`, a new scan of one of this tree's folders, found the same there.
    func hasUnchangedFolder(_ contents: RustTree, cancellationCheck: () throws -> Void) throws -> Bool {
        var isUnchanged = false
        try call(.hasUnchangedFolder, Data(), other: contents, cancellationCheck) { _ in isUnchanged = true }
        return isUnchanged
    }

    // MARK: - Search and sorting

    private nonisolated struct SearchRequest: Encodable {
        nonisolated struct Sort: Encodable {
            let field: String
            let isReversed: Bool
        }

        let text: String
        let itemKind: String?
        let sizeRelation: String?
        let sizeBytes: Int64
        let sort: [Sort]
        let hiddenNodeIds: Set<String>
        let kindTitles: [String]
    }

    private nonisolated struct FolderRequest: Encodable {
        var folder: UInt32?
        var nodes: [UInt32] = []
        let search: SearchRequest
    }

    /// Finds nodes in the whole tree.
    func search(
        _ query: FileBrowserQuery,
        sortOrder: [FileNodeTableComparator],
        hiddenNodeIDs: Set<String>,
        cancellationCheck: () throws -> Void
    ) throws -> [FileTreeNodeIndex] {
        try nodeIndices(.search, Self.searchRequest(query, sortOrder, hiddenNodeIDs), cancellationCheck)
    }

    /// The nodes that match, sorted. They usually are all children of one folder.
    func contents(
        _ nodes: [FileNodeRecord],
        matching query: FileBrowserQuery,
        sortOrder: [FileNodeTableComparator],
        hiddenNodeIDs: Set<String>,
        cancellationCheck: () throws -> Void
    ) throws -> [FileTreeNodeIndex] {
        guard let first = nodes.first else { return [] }
        var request = FolderRequest(search: Self.searchRequest(query, sortOrder, hiddenNodeIDs))
        let folder = nodeIndex(id: first.id).flatMap(parentIndex(of:))
        let children = folder.map(childIndices(of:)) ?? []
        // Usually these are all children of the folder, in order. That is much less to send.
        if children.count == nodes.count, zip(children, nodes).allSatisfy({ $0 == nodeIndex(id: $1.id) }) {
            request.folder = folder?.rawValue
        } else {
            request.nodes = nodes.compactMap { nodeIndex(id: $0.id)?.rawValue }
        }
        return try nodeIndices(.folderContents, request, cancellationCheck)
    }

    private func nodeIndices(
        _ operation: Operation, _ request: some Encodable, _ cancellationCheck: () throws -> Void
    ) throws -> [FileTreeNodeIndex] {
        var indices: [FileTreeNodeIndex] = []
        try call(operation, JSONEncoder().encode(request), cancellationCheck) {
            indices = Self.indices(at: $0.baseAddress, count: $0.count / MemoryLayout<UInt32>.size)
        }
        return indices
    }

    private static func searchRequest(
        _ query: FileBrowserQuery, _ sortOrder: [FileNodeTableComparator], _ hiddenNodeIDs: Set<String>
    ) -> SearchRequest {
        let itemKind: String? = switch query.itemKind {
        case .file: "file"
        case .folder: "folder"
        case .package: "package"
        case nil: nil
        }
        let sizeRelation: String? = switch query.allocatedSize?.relation {
        case .greaterThan: "greaterThan"
        case .atLeast: "atLeast"
        case .lessThan: "lessThan"
        case .atMost: "atMost"
        case nil: nil
        }
        return SearchRequest(
            text: query.text,
            itemKind: itemKind,
            sizeRelation: sizeRelation,
            sizeBytes: query.allocatedSize?.bytes ?? 0,
            sort: sortOrder.map { comparator in
                let field = switch comparator.field {
                case .name: "name"
                case .allocatedSize: "allocatedSize"
                case .itemKind: "itemKind"
                case .descendantFileCount: "descendantFileCount"
                case .lastModified: "lastModified"
                }
                return SearchRequest.Sort(field: field, isReversed: comparator.order == .reverse)
            },
            hiddenNodeIds: hiddenNodeIDs,
            kindTitles: FileNodeKindLabel.allCases.map(\.title)
        )
    }

    /// Frees the memory that makes the next search faster.
    func dropSearchIndex() {
        try? call(.dropSearchIndex, Data(), {}, receive: { _ in })
    }

    // MARK: - Charts

    private nonisolated struct LayoutRequest: Encodable {
        let rootId: String
        let depthLimit: Int
        let width: Double
        let height: Double
        /// The smallest angle or area of an item that is drawn on its own.
        let minimum: Double
        let volumeSpace: RustMessage.VolumeSpace?
    }

    /// What both charts' segments have in common.
    private nonisolated struct Segment {
        let id: String
        let nodeID: String?
        let containerNodeID: String
        let label: String
        let isAggregate: Bool
        let showsHeader: Bool
        let coordinates: [Double]
        let depth: Int
        let totalSize: Int64
        let groupedItemCount: Int?
        let colorToken: SunburstColorToken

        init(from reader: inout RustScanTree.Reader, in treeStore: DiskMapTreeStore) throws {
            func count(_ value: UInt64) throws -> Int {
                guard let count = Int(exactly: value) else { throw RustScanTree.MalformedTree() }
                return count
            }
            id = try reader.string()
            let nodeID = try reader.string()
            containerNodeID = try reader.string()
            let label = try reader.string()
            let flags: UInt32 = try reader.value()
            self.nodeID = flags & 1 != 0 ? nodeID : nil
            isAggregate = flags & 2 != 0
            showsHeader = flags & 4 != 0
            // Rust only knows these names in English.
            self.label = if isAggregate {
                String(localized: "Smaller Items", comment: "Disk map group for items too small to display individually.")
            } else if label == "Excluded & Unattributed" || label == "System & Unattributed" {
                treeStore.node(id: nodeID)?.displayName ?? label
            } else {
                label
            }
            var coordinates: [Double] = []
            for _ in 0..<4 { coordinates.append(try reader.value()) }
            self.coordinates = coordinates
            depth = try count(reader.value())
            totalSize = try reader.value()
            let groupedItemCount: Int64 = try reader.value()
            self.groupedItemCount = groupedItemCount < 0 ? nil : Int(groupedItemCount)
            let branchID = try reader.string()
            let localID = try reader.string()
            colorToken = SunburstColorToken(
                branchID: branchID,
                localID: localID,
                branchIndex: try count(reader.value()),
                siblingIndex: try count(reader.value()),
                siblingCount: try count(reader.value()),
                depth: depth,
                role: SunburstColorRole(nodeID: self.nodeID, isAggregate: isAggregate)
            )
        }
    }

    static func treemapSegments(
        in treeStore: DiskMapTreeStore,
        rootID: String,
        depthLimit: Int,
        size: CGSize,
        minimumTileArea: CGFloat,
        cancellationCheck: () throws -> Void
    ) throws -> [TreemapSegment] {
        guard size.width > 0, size.height > 0 else { return [] }
        return try treeStore.rustTree.segments(
            .treemap, in: treeStore, rootID: rootID, depthLimit: depthLimit, size: size,
            minimum: Double(minimumTileArea),
            cancellationCheck: cancellationCheck
        ).map { segment in
            TreemapSegment(
                id: segment.id,
                nodeID: segment.nodeID,
                containerNodeID: segment.containerNodeID,
                label: segment.label,
                rect: CGRect(
                    x: segment.coordinates[0], y: segment.coordinates[1],
                    width: segment.coordinates[2], height: segment.coordinates[3]
                ),
                depth: segment.depth,
                colorToken: segment.colorToken,
                totalSize: segment.totalSize,
                isAggregate: segment.isAggregate,
                groupedItemCount: segment.groupedItemCount,
                showsContainerHeader: segment.showsHeader
            )
        }
    }

    static func sunburstSegments(
        in treeStore: DiskMapTreeStore,
        rootID: String,
        depthLimit: Int,
        minimumAngle: Double,
        cancellationCheck: () throws -> Void
    ) throws -> [SunburstSegment] {
        try treeStore.rustTree.segments(
            .sunburst, in: treeStore, rootID: rootID, depthLimit: depthLimit, size: .zero,
            minimum: minimumAngle,
            cancellationCheck: cancellationCheck
        ).map { segment in
            SunburstSegment(
                id: segment.id,
                nodeID: segment.nodeID,
                containerNodeID: segment.containerNodeID,
                label: segment.label,
                startAngle: .radians(segment.coordinates[0]),
                endAngle: .radians(segment.coordinates[1]),
                innerRadius: CGFloat(segment.coordinates[2]),
                outerRadius: CGFloat(segment.coordinates[3]),
                depth: segment.depth,
                colorToken: segment.colorToken,
                totalSize: segment.totalSize,
                isAggregate: segment.isAggregate,
                groupedItemCount: segment.groupedItemCount
            )
        }
    }

    private func segments(
        _ operation: Operation,
        in treeStore: DiskMapTreeStore,
        rootID: String,
        depthLimit: Int,
        size: CGSize,
        minimum: Double,
        cancellationCheck: () throws -> Void
    ) throws -> [Segment] {
        guard depthLimit > 0 else { return [] }
        let request = LayoutRequest(
            rootId: rootID,
            depthLimit: depthLimit,
            width: Double(size.width),
            height: Double(size.height),
            minimum: minimum,
            volumeSpace: treeStore.volumeSpace
        )
        var segments: [Segment] = []
        try call(operation, JSONEncoder().encode(request), cancellationCheck) {
            var reader = RustScanTree.Reader($0)
            let count: UInt64 = try reader.value()
            for _ in 0..<count { segments.append(try Segment(from: &reader, in: treeStore)) }
        }
        return segments
    }

    /// What `DiscardPileVisualizationOverlay` holds.
    static func markedNodes(
        in treeStore: DiskMapTreeStore,
        renderedNodeIDs: Set<String>,
        aggregateContainerNodeIDs: Set<String>,
        queuedRootNodeIDs: Set<String>,
        movingRootNodeIDs: Set<String>
    ) -> RustMessage.MarkedNodes? {
        let request = RustMessage.Marks(
            renderedNodeIds: renderedNodeIDs,
            aggregateContainerNodeIds: aggregateContainerNodeIDs,
            queuedRootNodeIds: queuedRootNodeIDs,
            movingRootNodeIds: movingRootNodeIDs,
            volumeSpace: treeStore.volumeSpace
        )
        var nodes: RustMessage.MarkedNodes?
        try? treeStore.rustTree.call(.markNodes, JSONEncoder().encode(request), {}) {
            nodes = try JSONDecoder().decode(RustMessage.MarkedNodes.self, from: Data($0))
        }
        return nodes
    }

    // MARK: - Calls

    private nonisolated struct CallFailure: LocalizedError {
        let message: String
        var errorDescription: String? { message }
    }

    /// Runs one operation on this thread. `receive` gets the result, if there
    /// is one; its bytes are only valid during the call.
    func call(
        _ operation: Operation,
        _ request: Data,
        other: RustTree? = nil,
        _ cancellationCheck: () throws -> Void,
        receive: (UnsafeRawBufferPointer) throws -> Void
    ) throws {
        var result: Result<Void, any Error> = .success(())
        withoutActuallyEscaping(cancellationCheck) { cancellationCheck in
            withoutActuallyEscaping(receive) { receive in
                let context = RustTreeCall(cancellationCheck: cancellationCheck, receive: receive)
                let status = request.withUnsafeBytes { bytes in
                    functions.call(
                        handle,
                        other?.address,
                        operation.rawValue,
                        bytes.bindMemory(to: UInt8.self).baseAddress,
                        bytes.count,
                        Unmanaged.passUnretained(context).toOpaque(),
                        rustTreeCallIsCancelled,
                        receiveRustTreeOutput
                    )
                }
                withExtendedLifetime((context, other)) {
                    if let error = context.error {
                        result = .failure(error)
                    } else if status == 1 {
                        result = .failure(CancellationError())
                    } else if status != 0 {
                        result = .failure(CallFailure(message: context.failureMessage ?? "The Rust engine failed."))
                    }
                }
            }
        }
        try result.get()
    }
}

/// One running call. Only the calling thread uses it.
private nonisolated final class RustTreeCall {
    let cancellationCheck: () throws -> Void
    let receive: (UnsafeRawBufferPointer) throws -> Void
    var error: (any Error)?
    var failureMessage: String?

    init(
        cancellationCheck: @escaping () throws -> Void,
        receive: @escaping (UnsafeRawBufferPointer) throws -> Void
    ) {
        self.cancellationCheck = cancellationCheck
        self.receive = receive
    }
}

private nonisolated func rustTreeCallIsCancelled(context: UnsafeMutableRawPointer?) -> Bool {
    guard let context else { return false }
    let call = Unmanaged<RustTreeCall>.fromOpaque(context).takeUnretainedValue()
    guard call.error == nil else { return true }
    do {
        try call.cancellationCheck()
        return false
    } catch {
        call.error = error
        return true
    }
}

private nonisolated func receiveRustTreeOutput(
    context: UnsafeMutableRawPointer?, isFailure: Bool, bytes: UnsafePointer<UInt8>?, count: Int
) {
    guard let context else { return }
    let call = Unmanaged<RustTreeCall>.fromOpaque(context).takeUnretainedValue()
    let bytes = UnsafeRawBufferPointer(start: bytes, count: count)
    if isFailure {
        call.failureMessage = String(decoding: bytes, as: UTF8.self)
        return
    }
    do {
        try call.receive(bytes)
    } catch {
        call.error = error
    }
}
