import Foundation
import Testing

@testable import RadixCore

/// Compares the two engines. Needs the Rust one: build it with
/// `cargo build --release -p radix-ffi`, then run this suite with
/// `RADIX_ENGINE_LIBRARY` set to the path of `libradix_engine.dylib`.
@Suite(.enabled(if: RustScanEngine.shared != nil))
struct RustScanEngineTests {
    private func snapshot(
        from stream: AsyncThrowingStream<ScanProgressEvent, Error>
    ) async throws -> ScanSnapshot {
        var result: ScanSnapshot?
        for try await event in stream {
            if case .finished(let snapshot) = event { result = snapshot }
        }
        return try #require(result)
    }

    @Test
    func testBothEnginesProduceTheSameTree() async throws {
        let root = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: root) }
        let folder = root.appending(path: "folder é", directoryHint: .isDirectory)
        let package = root.appending(path: "Sample.app/Contents", directoryHint: .isDirectory)
        for directory in [folder, package] {
            try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        }
        let original = folder.appending(path: "original.dat")
        try Data(repeating: 1, count: 100_000).write(to: original)
        try Data(repeating: 2, count: 10).write(to: folder.appending(path: ".hidden"))
        try FileManager.default.linkItem(at: original, to: root.appending(path: "linked.dat"))
        try FileManager.default.linkItem(at: original, to: package.appending(path: "inside.dat"))
        try FileManager.default.copyItem(at: original, to: root.appending(path: "clone.dat"))
        try FileManager.default.createSymbolicLink(
            at: root.appending(path: "alias"), withDestinationURL: folder
        )

        let target = ScanTarget(url: root)
        let options = ScanOptions(includeHiddenFiles: true)
        let engine = try #require(RustScanEngine.shared)
        let rust = try await snapshot(
            from: engine.scan(target: target, options: options, preservingBehaviorOf: target)
        )
        // Preserving the expansions of a scan that has none selects the Swift
        // engine without changing what it does.
        let swift = try await snapshot(from: ScanEngine().scan(
            target: target, options: options, preservingBehaviorOf: target, materialization: .preserving(rust)
        ))

        func check(_ id: String) throws {
            let rustNode = try #require(rust.treeStore.node(id: id))
            let swiftNode = try #require(swift.treeStore.node(id: id))
            #expect(rustNode == swiftNode)
            #expect(rustNode.fileIdentity?.birthTime == swiftNode.fileIdentity?.birthTime)
            let children = swift.treeStore.childIDs(of: id)
            #expect(rust.treeStore.childIDs(of: id) == children)
            for child in children { try check(child) }
        }
        #expect(rust.treeStore.rootID == swift.treeStore.rootID)
        try check(swift.treeStore.rootID)
        #expect(rust.treeStore.summarizedAllocations == swift.treeStore.summarizedAllocations)
        #expect(rust.treeStore.aggregateStats.totalAllocatedSize == swift.treeStore.aggregateStats.totalAllocatedSize)
        #expect(rust.treeStore.aggregateStats.fileCount == swift.treeStore.aggregateStats.fileCount)
        #expect(rust.scanWarnings.map(\.message) == swift.scanWarnings.map(\.message))
        #expect(rust.isComplete)
    }

    @Test
    func testMissingFolderFails() async throws {
        let engine = try #require(RustScanEngine.shared)
        let target = ScanTarget(url: URL(filePath: "/radix-missing-\(UUID().uuidString)", directoryHint: .isDirectory))
        await #expect(throws: (any Error).self) {
            _ = try await snapshot(
                from: engine.scan(target: target, options: ScanOptions(), preservingBehaviorOf: target)
            )
        }
    }
}
