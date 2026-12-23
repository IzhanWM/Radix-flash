import Darwin
import Foundation
import Testing

@testable import RadixCore

struct ScanEngineTests {

    @Test
    func testPackagesAreLeafNodesByDefault() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        let packageURL = rootURL.appending(path: "Sample.app", directoryHint: .isDirectory)
        let binaryURL = packageURL.appending(path: "Contents/MacOS/Binary")

        try FileManager.default.createDirectory(
            at: binaryURL.deletingLastPathComponent(), withIntermediateDirectories: true)
        try Data("binary".utf8).write(to: binaryURL)

        let snapshot = try await finishedSnapshot(
            target: ScanTarget(url: rootURL),
            options: ScanOptions()
        )
        let packageNode = try #require(rootChildren(in: snapshot).first(where: { $0.name == "Sample.app" }))

        #expect(packageNode.isPackage)
        #expect(packageNode.isDirectory)
        #expect(!(containsChildren(packageNode, in: snapshot)))
        #expect(packageNode.descendantFileCount == 1)
        #expect(packageNode.logicalSize >= Int64("binary".utf8.count))
        #expect(snapshot.aggregateStats.fileCount == 1)
    }

    @Test
    func testPackageLeafNodesIncludeNestedPackageContents() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        let packageURL = rootURL.appending(path: "Host.app", directoryHint: .isDirectory)
        let nestedPackageURL = packageURL.appending(path: "Contents/PlugIns/Nested.appex", directoryHint: .isDirectory)
        let nestedBinaryURL = nestedPackageURL.appending(path: "Contents/MacOS/NestedBinary")

        try FileManager.default.createDirectory(
            at: nestedBinaryURL.deletingLastPathComponent(), withIntermediateDirectories: true)
        try Data(repeating: 0x5A, count: 2_048).write(to: nestedBinaryURL)

        let snapshot = try await finishedSnapshot(
            target: ScanTarget(url: rootURL),
            options: ScanOptions()
        )
        let packageNode = try #require(rootChildren(in: snapshot).first(where: { $0.name == "Host.app" }))

        #expect(packageNode.descendantFileCount == 1)
        #expect(packageNode.logicalSize >= 2_048)
    }

    @Test
    func testPackageLeafSizesIgnoreNestedDirectoryEntries() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        let packageURL = rootURL.appending(path: "Deep.app", directoryHint: .isDirectory)
        let binaryURL = packageURL.appending(path: "Contents/Frameworks/A.framework/Resources/B.bundle/C.txt")

        try FileManager.default.createDirectory(
            at: binaryURL.deletingLastPathComponent(), withIntermediateDirectories: true)
        try Data(repeating: 0x7F, count: 1_024).write(to: binaryURL)

        let snapshot = try await finishedSnapshot(
            target: ScanTarget(url: rootURL),
            options: ScanOptions()
        )
        let packageNode = try #require(rootChildren(in: snapshot).first(where: { $0.name == "Deep.app" }))

        #expect(packageNode.descendantFileCount == 1)
        #expect(packageNode.logicalSize == 1_024)
        #expect(packageNode.allocatedSize >= 1_024)
    }

    @Test
    func testPackageRootHardLinksOnlyCountAllocatedStorageOnce() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        let packageURL = rootURL.appending(path: "Linked.app", directoryHint: .isDirectory)
        let originalURL = packageURL.appending(path: "Contents/Resources/original.bin")
        let linkedURL = packageURL.appending(path: "Contents/Resources/linked.bin")

        try FileManager.default.createDirectory(
            at: originalURL.deletingLastPathComponent(), withIntermediateDirectories: true)
        try Data(repeating: 0xCA, count: 4_096).write(to: originalURL)
        try FileManager.default.linkItem(at: originalURL, to: linkedURL)

        let snapshot = try await finishedSnapshot(
            target: ScanTarget(url: packageURL),
            options: ScanOptions()
        )

        #expect(snapshot.root.descendantFileCount == 2)
        #expect(snapshot.root.logicalSize == 8_192)
        #expect(snapshot.root.allocatedSize > 0)
        #expect(snapshot.root.allocatedSize < snapshot.root.logicalSize)
        #expect(snapshot.aggregateStats.totalAllocatedSize == snapshot.root.allocatedSize)
    }

    @Test
    func testHardLinkCrossingAtomicPackageAndVisibleFileUsesLexicographicOwner() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        let visibleFileURL = rootURL.appending(path: "a-shared.bin")
        let packageURL = rootURL.appending(path: "z.app", directoryHint: .isDirectory)
        let packageLinkURL = packageURL.appending(path: "Contents/Resources/shared.bin")
        try FileManager.default.createDirectory(
            at: packageLinkURL.deletingLastPathComponent(),
            withIntermediateDirectories: true
        )
        try Data(repeating: 0xA6, count: 4_096).write(to: visibleFileURL)
        try FileManager.default.linkItem(at: visibleFileURL, to: packageLinkURL)

        let packageMinimumAllocatedSize = try ScanMetadataLoader().metadata(for: packageURL).allocatedSize
        let snapshot = try await finishedSnapshot(
            target: ScanTarget(url: rootURL),
            options: ScanOptions()
        )
        let visibleNode = try #require(snapshot.treeStore.node(id: visibleFileURL.path))
        let packageNode = try #require(snapshot.treeStore.node(id: packageURL.path))

        #expect(visibleNode.allocatedSize > 0)
        #expect(packageNode.allocatedSize == packageMinimumAllocatedSize)
        #expect(packageNode.descendantFileCount == 1)
        #expect(snapshot.root.logicalSize == 8_192)
        #expect(snapshot.root.allocatedSize == visibleNode.allocatedSize + packageNode.allocatedSize)
        #expect(snapshot.aggregateStats.totalAllocatedSize == snapshot.root.allocatedSize)
    }

    @Test
    func testParallelPackageSummaryMatchesSerialSummary() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        let packageURL = rootURL.appending(path: "Parallel.app", directoryHint: .isDirectory)
        let binaryURL = packageURL.appending(path: "Contents/MacOS/Parallel")
        let resourceURL = packageURL.appending(path: "Contents/Resources/Data/blob.dat")
        let hiddenURL = packageURL.appending(path: "Contents/Resources/.hidden")
        let nestedPackageBinaryURL =
            packageURL
            .appending(path: "Contents/PlugIns/Nested.appex", directoryHint: .isDirectory)
            .appending(path: "Contents/MacOS/Nested")

        try FileManager.default.createDirectory(
            at: binaryURL.deletingLastPathComponent(), withIntermediateDirectories: true)
        try FileManager.default.createDirectory(
            at: resourceURL.deletingLastPathComponent(), withIntermediateDirectories: true)
        try FileManager.default.createDirectory(
            at: hiddenURL.deletingLastPathComponent(), withIntermediateDirectories: true)
        try FileManager.default.createDirectory(
            at: nestedPackageBinaryURL.deletingLastPathComponent(), withIntermediateDirectories: true)
        try Data(repeating: 0x1, count: 128).write(to: binaryURL)
        try Data(repeating: 0x2, count: 256).write(to: resourceURL)
        try Data(repeating: 0x3, count: 512).write(to: hiddenURL)
        try Data(repeating: 0x4, count: 1_024).write(to: nestedPackageBinaryURL)

        var serialOptions = ScanOptions()
        serialOptions.atomicSummaryWorkerLimit = 1
        var parallelOptions = ScanOptions()
        parallelOptions.atomicSummaryWorkerLimit = 2

        let serialSnapshot = try await finishedSnapshot(target: ScanTarget(url: rootURL), options: serialOptions)
        let parallelSnapshot = try await finishedSnapshot(target: ScanTarget(url: rootURL), options: parallelOptions)
        let serialPackageNode = try #require(
            rootChildren(in: serialSnapshot).first(where: { $0.name == "Parallel.app" }))
        let parallelPackageNode = try #require(
            rootChildren(in: parallelSnapshot).first(where: { $0.name == "Parallel.app" }))

        #expect(parallelPackageNode.descendantFileCount == serialPackageNode.descendantFileCount)
        #expect(parallelPackageNode.logicalSize == serialPackageNode.logicalSize)
        #expect(parallelPackageNode.allocatedSize == serialPackageNode.allocatedSize)
        #expect(parallelPackageNode.isAccessible == serialPackageNode.isAccessible)
        #expect(parallelPackageNode.isSelfAccessible == serialPackageNode.isSelfAccessible)
        #expect(parallelSnapshot.aggregateStats.fileCount == serialSnapshot.aggregateStats.fileCount)
        #expect(parallelSnapshot.aggregateStats.totalLogicalSize == serialSnapshot.aggregateStats.totalLogicalSize)
        #expect(parallelSnapshot.aggregateStats.totalAllocatedSize == serialSnapshot.aggregateStats.totalAllocatedSize)
    }

    @Test
    func testScanWidePackageSummaryPoolMatchesSerialAcrossSiblingPackages() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        var firstPayloadURL: URL?
        for packageIndex in 0..<24 {
            let resourcesURL =
                rootURL
                .appending(
                    path: String(format: "Sibling-%02d.app", packageIndex),
                    directoryHint: .isDirectory
                )
                .appending(path: "Contents/Resources", directoryHint: .isDirectory)
            try FileManager.default.createDirectory(at: resourcesURL, withIntermediateDirectories: true)
            for fileIndex in 0..<4 {
                let payloadURL = resourcesURL.appending(
                    path: String(format: "payload-%02d.dat", fileIndex)
                )
                try Data(repeating: UInt8(packageIndex), count: packageIndex + fileIndex + 1)
                    .write(to: payloadURL)
                if packageIndex == 0, fileIndex == 0 {
                    firstPayloadURL = payloadURL
                }
            }
            try Data(repeating: 0xFF, count: 128).write(
                to: resourcesURL.appending(path: ".hidden-payload")
            )
        }

        let sharedSourceURL = try #require(firstPayloadURL)
        let sharedLinkURL =
            rootURL
            .appending(path: "Sibling-01.app/Contents/Resources/shared-link.dat")
        try FileManager.default.linkItem(at: sharedSourceURL, to: sharedLinkURL)

        var serialOptions = ScanOptions()
        serialOptions.atomicSummaryWorkerLimit = 1
        var pooledOptions = ScanOptions()
        pooledOptions.atomicSummaryWorkerLimit = 4

        let serialSnapshot = try await finishedSnapshot(
            target: ScanTarget(url: rootURL),
            options: serialOptions
        )
        let pooledSnapshot = try await finishedSnapshot(
            target: ScanTarget(url: rootURL),
            options: pooledOptions
        )
        let serialNodes = Dictionary(
            uniqueKeysWithValues: rootChildren(in: serialSnapshot).map {
                ($0.name, $0)
            })
        let pooledNodes = Dictionary(
            uniqueKeysWithValues: rootChildren(in: pooledSnapshot).map {
                ($0.name, $0)
            })

        #expect(pooledNodes.count == 24)
        #expect(Set(pooledNodes.keys) == Set(serialNodes.keys))
        for name in serialNodes.keys {
            let serialNode = try #require(serialNodes[name])
            let pooledNode = try #require(pooledNodes[name])
            #expect(pooledNode.descendantFileCount == serialNode.descendantFileCount, Comment(rawValue: name))
            #expect(pooledNode.logicalSize == serialNode.logicalSize, Comment(rawValue: name))
            #expect(pooledNode.allocatedSize == serialNode.allocatedSize, Comment(rawValue: name))
            #expect(pooledNode.isAccessible == serialNode.isAccessible, Comment(rawValue: name))
        }
        #expect(pooledSnapshot.aggregateStats.totalAllocatedSize == serialSnapshot.aggregateStats.totalAllocatedSize)
        #expect(pooledSnapshot.aggregateStats.totalLogicalSize == serialSnapshot.aggregateStats.totalLogicalSize)
        #expect(pooledSnapshot.aggregateStats.fileCount == serialSnapshot.aggregateStats.fileCount)
        #expect(pooledSnapshot.aggregateStats.directoryCount == serialSnapshot.aggregateStats.directoryCount)
        #expect(pooledSnapshot.aggregateStats.accessibleItemCount == serialSnapshot.aggregateStats.accessibleItemCount)
        #expect(
            pooledSnapshot.aggregateStats.inaccessibleItemCount == serialSnapshot.aggregateStats.inaccessibleItemCount)
        #expect(pooledSnapshot.scanWarnings == serialSnapshot.scanWarnings)
    }

    @Test
    func testRecursiveBulkPackageSummaryMatchesSerialAcrossMultipleBatches() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        let packageURL = rootURL.appending(path: "Wide.app", directoryHint: .isDirectory)
        let wideDirectoryURL = packageURL.appending(
            path: "Contents/Resources/Wide",
            directoryHint: .isDirectory
        )
        let nestedPackageDirectoryURL = packageURL.appending(
            path: "Contents/PlugIns/Nested.bundle/Contents/Resources",
            directoryHint: .isDirectory
        )
        try FileManager.default.createDirectory(at: wideDirectoryURL, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: nestedPackageDirectoryURL, withIntermediateDirectories: true)

        for index in 0..<700 {
            try Data([UInt8(index % 256)]).write(
                to: wideDirectoryURL.appending(path: String(format: "wide-payload-%06d-with-padding.dat", index))
            )
        }
        for index in 0..<50 {
            try Data(repeating: UInt8(index), count: 2).write(
                to: nestedPackageDirectoryURL.appending(path: String(format: "nested-%04d.dat", index))
            )
        }

        let originalURL = nestedPackageDirectoryURL.appending(path: "original.bin")
        let linkedURL = wideDirectoryURL.appending(path: "linked.bin")
        try Data(repeating: 0xA5, count: 64).write(to: originalURL)
        try FileManager.default.linkItem(at: originalURL, to: linkedURL)

        var serialOptions = ScanOptions()
        serialOptions.atomicSummaryWorkerLimit = 1
        var parallelOptions = ScanOptions()
        parallelOptions.atomicSummaryWorkerLimit = 4

        let serialSnapshot = try await finishedSnapshot(target: ScanTarget(url: rootURL), options: serialOptions)
        let parallelSnapshot = try await finishedSnapshot(target: ScanTarget(url: rootURL), options: parallelOptions)
        let serialPackageNode = try #require(rootChildren(in: serialSnapshot).first { $0.name == "Wide.app" })
        let parallelPackageNode = try #require(rootChildren(in: parallelSnapshot).first { $0.name == "Wide.app" })

        #expect(serialPackageNode.descendantFileCount == 752)
        #expect(serialPackageNode.logicalSize == 928)
        #expect(parallelPackageNode.descendantFileCount == serialPackageNode.descendantFileCount)
        #expect(parallelPackageNode.logicalSize == serialPackageNode.logicalSize)
        #expect(parallelPackageNode.allocatedSize == serialPackageNode.allocatedSize)
        #expect(parallelSnapshot.aggregateStats.totalAllocatedSize == serialSnapshot.aggregateStats.totalAllocatedSize)
    }

    @Test
    func testRecursiveBulkPackageSummaryDoesNotFollowDirectorySymlinks() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        let externalDirectoryURL = rootURL.appending(path: "External", directoryHint: .isDirectory)
        let externalFileURL = externalDirectoryURL.appending(path: "large.bin")
        let packageURL = rootURL.appending(path: "Links.app", directoryHint: .isDirectory)
        let resourcesURL = packageURL.appending(path: "Contents/Resources", directoryHint: .isDirectory)
        let localFileURL = resourcesURL.appending(path: "local.bin")
        let externalLinkURL = resourcesURL.appending(path: "ExternalLink")
        let cycleLinkURL = resourcesURL.appending(path: "PackageCycle")

        try FileManager.default.createDirectory(at: externalDirectoryURL, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: resourcesURL, withIntermediateDirectories: true)
        try Data(repeating: 0xEE, count: 32_768).write(to: externalFileURL)
        try Data(repeating: 0x11, count: 32).write(to: localFileURL)
        try FileManager.default.createSymbolicLink(at: externalLinkURL, withDestinationURL: externalDirectoryURL)
        try FileManager.default.createSymbolicLink(at: cycleLinkURL, withDestinationURL: packageURL)

        let snapshot = try await finishedSnapshot(
            target: ScanTarget(url: rootURL),
            options: ScanOptions()
        )
        let packageNode = try #require(rootChildren(in: snapshot).first { $0.name == "Links.app" })

        #expect(packageNode.descendantFileCount == 1)
        #expect(packageNode.logicalSize < 32_768)
        #expect(!(containsChildren(packageNode, in: snapshot)))
    }

    @Test
    func testPackagesCanBeExpandedWhenEnabled() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        let packageURL = rootURL.appending(path: "Sample.app", directoryHint: .isDirectory)
        let binaryURL = packageURL.appending(path: "Contents/MacOS/Binary")

        try FileManager.default.createDirectory(
            at: binaryURL.deletingLastPathComponent(), withIntermediateDirectories: true)
        try Data("binary".utf8).write(to: binaryURL)

        let snapshot = try await finishedSnapshot(
            target: ScanTarget(url: rootURL),
            options: ScanOptions(treatPackagesAsDirectories: true)
        )
        let packageNode = try #require(rootChildren(in: snapshot).first(where: { $0.name == "Sample.app" }))

        #expect(containsChildren(packageNode, in: snapshot))
        #expect(packageNode.descendantFileCount == 1)
    }

    @Test
    func testAtomicPackageAccessFailuresProduceWarnings() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        let packageURL = rootURL.appending(path: "Locked.app", directoryHint: .isDirectory)
        let readableFileURL = packageURL.appending(path: "Contents/MacOS/Binary")
        let unreadableDirectoryURL = packageURL.appending(path: "Contents/Private")
        let unreadableFileURL = unreadableDirectoryURL.appending(path: "Secret.dat")

        try FileManager.default.createDirectory(
            at: readableFileURL.deletingLastPathComponent(), withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: unreadableDirectoryURL, withIntermediateDirectories: true)
        try Data("binary".utf8).write(to: readableFileURL)
        try Data("secret".utf8).write(to: unreadableFileURL)
        try FileManager.default.setAttributes([.posixPermissions: 0o000], ofItemAtPath: unreadableDirectoryURL.path)
        defer {
            try? FileManager.default.setAttributes(
                [.posixPermissions: 0o755], ofItemAtPath: unreadableDirectoryURL.path)
        }

        let snapshot = try await finishedSnapshot(
            target: ScanTarget(url: rootURL),
            options: ScanOptions()
        )
        let packageNode = try #require(rootChildren(in: snapshot).first(where: { $0.name == "Locked.app" }))

        #expect(!(packageNode.isAccessible))
        #expect(!(snapshot.scanWarnings.isEmpty))
        #expect(snapshot.scanWarnings.contains(where: { $0.path.contains("Locked.app") }))
    }

    @Test
    func testPackageLeafExcludesHiddenContentsWhenHiddenFilesDisabled() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        let packageURL = rootURL.appending(path: "Sample.app", directoryHint: .isDirectory)
        let visibleFileURL = packageURL.appending(path: "Contents/MacOS/Binary")
        let hiddenFileURL = packageURL.appending(path: "Contents/Resources/.secret")

        try FileManager.default.createDirectory(
            at: visibleFileURL.deletingLastPathComponent(), withIntermediateDirectories: true)
        try FileManager.default.createDirectory(
            at: hiddenFileURL.deletingLastPathComponent(), withIntermediateDirectories: true)
        try Data(repeating: 0x1, count: 128).write(to: visibleFileURL)
        try Data(repeating: 0x2, count: 256).write(to: hiddenFileURL)

        let snapshot = try await finishedSnapshot(
            target: ScanTarget(url: rootURL),
            options: ScanOptions(includeHiddenFiles: false)
        )
        let packageNode = try #require(rootChildren(in: snapshot).first(where: { $0.name == "Sample.app" }))

        #expect(packageNode.descendantFileCount == 1)
        #expect(packageNode.logicalSize == 128)
        #expect(packageNode.allocatedSize >= 128)
    }

    @Test
    func testExcludesBasenameDirectoryLikeNodeModules() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        let visibleFileURL = rootURL.appending(path: "visible.txt")
        let nodeModulesFileURL =
            rootURL
            .appending(path: "node_modules", directoryHint: .isDirectory)
            .appending(path: "left-pad/index.js")

        try FileManager.default.createDirectory(
            at: nodeModulesFileURL.deletingLastPathComponent(), withIntermediateDirectories: true)
        try Data(repeating: 0x1, count: 16).write(to: visibleFileURL)
        try Data(repeating: 0x2, count: 128).write(to: nodeModulesFileURL)

        var options = ScanOptions()
        options.exclusionPatterns = ["node_modules"]

        let snapshot = try await finishedSnapshot(
            target: ScanTarget(url: rootURL),
            options: options
        )

        #expect(rootChildren(in: snapshot).map(\.name) == ["visible.txt"])
        #expect(snapshot.root.descendantFileCount == 1)
        #expect(snapshot.root.logicalSize == 16)
        #expect(snapshot.aggregateStats.fileCount == 1)
    }

    @Test
    func testExcludesDirectoryOnlyPatternsWithoutExcludingSameNamedFiles() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        let nestedBuildFileURL =
            rootURL
            .appending(path: "nested", directoryHint: .isDirectory)
            .appending(path: "build", directoryHint: .isDirectory)
            .appending(path: "artifact.o")
        try FileManager.default.createDirectory(
            at: nestedBuildFileURL.deletingLastPathComponent(), withIntermediateDirectories: true)
        try Data(repeating: 0x1, count: 256).write(to: nestedBuildFileURL)
        try Data(repeating: 0x2, count: 32).write(to: rootURL.appending(path: "build"))

        var options = ScanOptions()
        options.exclusionPatterns = ["build/"]

        let snapshot = try await finishedSnapshot(
            target: ScanTarget(url: rootURL),
            options: options
        )
        let nestedNode = try #require(rootChildren(in: snapshot).first(where: { $0.name == "nested" }))

        #expect(rootChildren(in: snapshot).map(\.name) == ["build", "nested"])
        #expect(children(of: nestedNode, in: snapshot).isEmpty)
        #expect(snapshot.root.descendantFileCount == 1)
        #expect(snapshot.root.logicalSize == 32)
    }

    @Test
    func testExcludesPathGlobPatternsRelativeToScanRoot() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        let libraryCacheFileURL =
            rootURL
            .appending(path: "Library/Caches", directoryHint: .isDirectory)
            .appending(path: "ignored.bin")
        let topLevelCacheFileURL =
            rootURL
            .appending(path: "Caches", directoryHint: .isDirectory)
            .appending(path: "kept.bin")

        try FileManager.default.createDirectory(
            at: libraryCacheFileURL.deletingLastPathComponent(), withIntermediateDirectories: true)
        try FileManager.default.createDirectory(
            at: topLevelCacheFileURL.deletingLastPathComponent(), withIntermediateDirectories: true)
        try Data(repeating: 0x1, count: 512).write(to: libraryCacheFileURL)
        try Data(repeating: 0x2, count: 64).write(to: topLevelCacheFileURL)

        var options = ScanOptions()
        options.exclusionPatterns = ["Library/Caches/**"]

        let snapshot = try await finishedSnapshot(
            target: ScanTarget(url: rootURL),
            options: options
        )
        let cachesNode = try #require(rootChildren(in: snapshot).first(where: { $0.name == "Caches" }))
        let libraryNode = try #require(rootChildren(in: snapshot).first(where: { $0.name == "Library" }))

        #expect(children(of: cachesNode, in: snapshot).map(\.name) == ["kept.bin"])
        #expect(children(of: libraryNode, in: snapshot).isEmpty)
        #expect(snapshot.root.descendantFileCount == 1)
        #expect(snapshot.root.logicalSize == 64)
    }

    @Test
    func testExcludesDoubleStarPathGlobPatterns() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        let nestedBuildFileURL =
            rootURL
            .appending(path: "project/build", directoryHint: .isDirectory)
            .appending(path: "artifact.o")
        let keptFileURL =
            rootURL
            .appending(path: "project/Sources", directoryHint: .isDirectory)
            .appending(path: "main.swift")

        try FileManager.default.createDirectory(
            at: nestedBuildFileURL.deletingLastPathComponent(), withIntermediateDirectories: true)
        try FileManager.default.createDirectory(
            at: keptFileURL.deletingLastPathComponent(), withIntermediateDirectories: true)
        try Data(repeating: 0x1, count: 512).write(to: nestedBuildFileURL)
        try Data(repeating: 0x2, count: 128).write(to: keptFileURL)

        var options = ScanOptions()
        options.exclusionPatterns = ["**/build/**"]

        let snapshot = try await finishedSnapshot(
            target: ScanTarget(url: rootURL),
            options: options
        )
        let projectNode = try #require(rootChildren(in: snapshot).first(where: { $0.name == "project" }))

        #expect(children(of: projectNode, in: snapshot).map(\.name) == ["Sources"])
        #expect(projectNode.descendantFileCount == 1)
        #expect(projectNode.logicalSize == 128)
    }

    @Test
    func testExcludesDSStoreEvenWhenHiddenFilesAreIncluded() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        try Data(repeating: 0x1, count: 24)
            .write(to: rootURL.appending(path: "visible.txt"))
        try Data(repeating: 0x2, count: 512)
            .write(to: rootURL.appending(path: ".DS_Store"))

        var options = ScanOptions(includeHiddenFiles: true)
        options.exclusionPatterns = [".DS_Store"]

        let snapshot = try await finishedSnapshot(
            target: ScanTarget(url: rootURL),
            options: options
        )

        #expect(rootChildren(in: snapshot).map(\.name) == ["visible.txt"])
        #expect(snapshot.root.descendantFileCount == 1)
        #expect(snapshot.root.logicalSize == 24)
    }

    @Test(arguments: [
        (directory: "CloudStorage", provider: "GoogleDrive-example"),
        (directory: "Mobile Documents", provider: "com~apple~CloudDocs"),
    ])
    func testIncludesResidentManagedCloudFiles(location: (directory: String, provider: String)) async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        let localFileURL = rootURL.appending(path: "local.txt")
        let cloudStorageURL = rootURL.appending(path: "Library/" + location.directory, directoryHint: .isDirectory)
        let cloudFileURL =
            cloudStorageURL
            .appending(path: location.provider, directoryHint: .isDirectory)
            .appending(path: "remote.bin")

        try FileManager.default.createDirectory(
            at: cloudFileURL.deletingLastPathComponent(), withIntermediateDirectories: true)
        try Data(repeating: 0x1, count: 64).write(to: localFileURL)
        try Data(repeating: 0x2, count: 512).write(to: cloudFileURL)

        let snapshot = try await finishedSnapshot(
            target: ScanTarget(url: rootURL),
            options: ScanOptions()
        )
        let libraryNode = try #require(rootChildren(in: snapshot).first(where: { $0.name == "Library" }))
        let cloudStorageNode = try #require(
            children(of: libraryNode, in: snapshot).first(where: { $0.name == location.directory }))
        let providerNode = try #require(
            children(of: cloudStorageNode, in: snapshot).first(where: { $0.name == location.provider }))

        #expect(rootChildren(in: snapshot).map(\.name).sorted() == ["Library", "local.txt"])
        #expect(children(of: providerNode, in: snapshot).map(\.name) == ["remote.bin"])
        #expect(snapshot.root.descendantFileCount == 2)
        #expect(snapshot.root.logicalSize == 576)
    }

    @Test
    func testExplicitCloudStorageFolderScanIsAllowedByDefault() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        let cloudStorageURL = rootURL.appending(path: "Library/CloudStorage", directoryHint: .isDirectory)
        let cloudFileURL =
            cloudStorageURL
            .appending(path: "Dropbox", directoryHint: .isDirectory)
            .appending(path: "remote.bin")

        try FileManager.default.createDirectory(
            at: cloudFileURL.deletingLastPathComponent(), withIntermediateDirectories: true)
        try Data(repeating: 0x2, count: 512).write(to: cloudFileURL)

        let snapshot = try await finishedSnapshot(
            target: ScanTarget(url: cloudStorageURL),
            options: ScanOptions()
        )

        #expect(rootChildren(in: snapshot).map(\.name) == ["Dropbox"])
        #expect(snapshot.root.descendantFileCount == 1)
        #expect(snapshot.root.logicalSize == 512)
    }

    @Test
    func testVolumeScanWithExclusionsDoesNotAddSystemUnattributedNode() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        try Data(repeating: 0x1, count: 128)
            .write(to: rootURL.appending(path: "visible.txt"))

        var options = ScanOptions()
        options.exclusionPatterns = ["node_modules"]

        let snapshot = try await finishedSnapshot(
            target: ScanTarget(url: rootURL, kind: .volume),
            options: options
        )

        let hasSyntheticChildren = rootChildren(in: snapshot).contains(where: \.isSynthetic)
        #expect(!hasSyntheticChildren)
        #expect(snapshot.root.descendantFileCount == 1)
        #expect(snapshot.root.logicalSize == 128)
        #expect(snapshot.aggregateStats.totalAllocatedSize == snapshot.root.allocatedSize)
    }

    @Test
    func testExcludedFilesDoNotContributeToParentSizeTotals() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        let dataURL = rootURL.appending(path: "Data", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: dataURL, withIntermediateDirectories: true)
        try Data(repeating: 0x1, count: 10)
            .write(to: dataURL.appending(path: "keep.bin"))
        try Data(repeating: 0x2, count: 90)
            .write(to: dataURL.appending(path: "ignored.log"))

        var options = ScanOptions()
        options.exclusionPatterns = ["*.log"]

        let snapshot = try await finishedSnapshot(
            target: ScanTarget(url: rootURL),
            options: options
        )
        let dataNode = try #require(rootChildren(in: snapshot).first(where: { $0.name == "Data" }))

        #expect(children(of: dataNode, in: snapshot).map(\.name) == ["keep.bin"])
        #expect(dataNode.descendantFileCount == 1)
        #expect(dataNode.logicalSize == 10)
        #expect(snapshot.root.logicalSize == 10)
    }

    @Test
    func testExcludedFilesDoNotContributeThroughPackageSummaries() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        let packageURL = rootURL.appending(path: "Sample.app", directoryHint: .isDirectory)
        let keptFileURL = packageURL.appending(path: "Contents/MacOS/Binary")
        let excludedFileURL = packageURL.appending(path: "Contents/Resources/debug.log")

        try FileManager.default.createDirectory(
            at: keptFileURL.deletingLastPathComponent(), withIntermediateDirectories: true)
        try FileManager.default.createDirectory(
            at: excludedFileURL.deletingLastPathComponent(), withIntermediateDirectories: true)
        try Data(repeating: 0x1, count: 128).write(to: keptFileURL)
        try Data(repeating: 0x2, count: 2_048).write(to: excludedFileURL)

        var options = ScanOptions()
        options.exclusionPatterns = ["*.log"]

        let snapshot = try await finishedSnapshot(
            target: ScanTarget(url: rootURL),
            options: options
        )
        let packageNode = try #require(rootChildren(in: snapshot).first(where: { $0.name == "Sample.app" }))

        #expect(packageNode.descendantFileCount == 1)
        #expect(packageNode.logicalSize == 128)
        #expect(snapshot.root.logicalSize == 128)
    }

    @Test
    func testExcludedPackageContentsStillEmitSummaryProgress() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        let packageURL = rootURL.appending(path: "Sample.app", directoryHint: .isDirectory)
        let nestedURL = packageURL.appending(path: "Cache", directoryHint: .isDirectory)
        let excludedFileURL = nestedURL.appending(path: "debug.log")
        try FileManager.default.createDirectory(at: nestedURL, withIntermediateDirectories: true)
        try Data(repeating: 0x2, count: 2_048).write(to: excludedFileURL)

        var options = ScanOptions()
        options.exclusionPatterns = ["*.log"]

        let engine = ScanEngine()
        var summaryProgress: [ScanMetrics] = []
        var lastProgress: ScanMetrics?
        var finalSnapshot: ScanSnapshot?

        for try await event in engine.scan(target: ScanTarget(url: rootURL), options: options) {
            switch event {
            case .executionMode:
                break
            case .progress(let metrics):
                lastProgress = metrics
                if metrics.atomicSummaryVisitedItems > 0 {
                    summaryProgress.append(metrics)
                }
            case .finished(let snapshot):
                finalSnapshot = snapshot
            case .warning:
                break
            }
        }

        let snapshot = try #require(finalSnapshot)
        let packageNode = try #require(rootChildren(in: snapshot).first(where: { $0.name == "Sample.app" }))

        #expect(packageNode.descendantFileCount == 0)
        #expect(!(containsChildren(packageNode, in: snapshot)))
        #expect(summaryProgress.contains { $0.currentPath.contains("/Sample.app") })
        #expect(summaryProgress.contains { $0.atomicSummaryVisitedItems >= 1 })
        #expect(
            try #require(lastProgress).completedSummaryAdditionalVisitedItemCount >= 2,
            "Committed summary work must retain visited directory and excluded-entry units.")
    }

    @Test
    func testExcludedFilesDoNotContributeThroughAutoSummaries() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        let projectsURL = rootURL.appending(path: "projects", directoryHint: .isDirectory)
        let cacheURL = projectsURL.appending(path: "cache", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: cacheURL, withIntermediateDirectories: true)

        for index in 0..<10 {
            let shardURL = cacheURL.appending(path: "shard-\(index)", directoryHint: .isDirectory)
            try FileManager.default.createDirectory(at: shardURL, withIntermediateDirectories: true)
            try Data(repeating: UInt8(index), count: 32)
                .write(to: shardURL.appending(path: "keep.tmp"))
            try Data(repeating: 0x7F, count: 4_096)
                .write(to: shardURL.appending(path: "ignored.log"))
        }

        var options = ScanOptions()
        options.exclusionPatterns = ["*.log"]
        options.autoSummarizeMinFileCount = 10
        options.autoSummarizeMaxAverageFileSize = 256
        options.autoSummarizeMinDepthForSummarization = 2

        let snapshot = try await finishedSnapshot(
            target: ScanTarget(url: rootURL),
            options: options
        )

        let projectsNode = try #require(rootChildren(in: snapshot).first(where: { $0.name == "projects" }))
        let cacheNode = try #require(children(of: projectsNode, in: snapshot).first(where: { $0.name == "cache" }))

        #expect(cacheNode.isAutoSummarized)
        #expect(cacheNode.descendantFileCount == 10)
        #expect(cacheNode.logicalSize == 10 * 32)
    }

    @Test
    func testSymbolicLinksAreNotTraversed() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        let realDirectory = rootURL.appending(path: "Real", directoryHint: .isDirectory)
        let nestedFile = realDirectory.appending(path: "payload.txt")
        let symlinkURL = rootURL.appending(path: "Alias")

        try FileManager.default.createDirectory(at: realDirectory, withIntermediateDirectories: true)
        try Data("payload".utf8).write(to: nestedFile)
        try FileManager.default.createSymbolicLink(at: symlinkURL, withDestinationURL: realDirectory)

        let snapshot = try await finishedSnapshot(
            target: ScanTarget(url: rootURL),
            options: ScanOptions()
        )
        let aliasNode = try #require(rootChildren(in: snapshot).first(where: { $0.name == "Alias" }))

        #expect(aliasNode.isSymbolicLink)
        #expect(!(containsChildren(aliasNode, in: snapshot)))
        #expect(aliasNode.itemKind == "Alias")
        #expect(aliasNode.descendantFileCount == 0)
        #expect(snapshot.aggregateStats.fileCount == 1)
    }

    @Test
    func testHardLinkedFilesOnlyCountAllocatedStorageOnce() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        let originalURL = rootURL.appending(path: "original.bin")
        let linkedURL = rootURL.appending(path: "linked.bin")

        try Data(repeating: 0xA5, count: 4_096).write(to: originalURL)
        try FileManager.default.linkItem(at: originalURL, to: linkedURL)

        let snapshot = try await finishedSnapshot(
            target: ScanTarget(url: rootURL),
            options: ScanOptions()
        )
        let children = rootChildren(in: snapshot)
        let allocatedSizes = children.map(\.allocatedSize)

        #expect(snapshot.aggregateStats.fileCount == 2)
        #expect(children.map(\.logicalSize).reduce(0, +) == 8_192)
        #expect(allocatedSizes.filter { $0 > 0 }.count == 1)
        #expect(snapshot.root.allocatedSize == allocatedSizes.reduce(0, +))
        #expect(children.allSatisfy { $0.fileIdentity != nil })
        #expect(children.map(\.linkCount) == [2, 2])
        #expect(children.allSatisfy { $0.unduplicatedAllocatedSize > 0 })
    }

    @Test(.enabled(if: try TestFileSystem.supportsCloning(), "Requires file cloning on the fixture volume"))
    func testOpaquePackageReownsCloneDataAndKeepsResourceForks() async throws {
        let root = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: root) }
        let owner = root.appending(path: "A", directoryHint: .isDirectory)
        let other = root.appending(path: "Z", directoryHint: .isDirectory)
        let package = other.appending(path: "Files.app", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: owner, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: package, withIntermediateDirectories: true)
        let original = owner.appending(path: "original.bin")
        try Data(repeating: 0xAB, count: 1024 * 1024).write(to: original)
        var forkBytes: Int64 = 0
        for index in 1...2 {
            let clone = package.appending(path: "clone-\(index).bin")
            try cloneFile(at: original, to: clone)
            try setExtendedAttribute(
                named: "com.apple.ResourceFork", data: Data(repeating: 0xCD, count: index * 65_536), at: clone
            )
            let metadata = try await storage(of: clone)
            let identity = try #require(metadata.cloneIdentity)
            let sourceMetadata = try await storage(of: original)
            try #require(identity == sourceMetadata.cloneIdentity)
            try #require(metadata.allocatedSize > metadata.dataAllocatedSize)
            forkBytes += metadata.allocatedSize - metadata.dataAllocatedSize
        }
        let originalMetadata = try await storage(of: original)
        let packageBytes = originalMetadata.dataAllocatedSize + forkBytes
        let combined = try await finishedSnapshot(target: ScanTarget(url: root), options: ScanOptions()).treeStore
        #expect(combined.root.allocatedSize == originalMetadata.allocatedSize + forkBytes)
        #expect(combined.node(id: package.path)?.allocatedSize == forkBytes)
        #expect(combined.childIDs(of: package.path).isEmpty)

        let scope = try #require(try combined.logicalScope(rootedAt: package.path, cancellationCheck: {}))
        #expect(scope.root.allocatedSize == packageBytes)
        let remaining = try combined.removingSubtrees(rootedAt: [owner.path], cancellationCheck: {})
        #expect(remaining.root.allocatedSize == packageBytes)
        #expect(remaining.node(id: package.path)?.allocatedSize == packageBytes)
    }

    @Test(.enabled(if: try TestFileSystem.supportsCloning(), "Requires file cloning on the fixture volume"))
    func testAPFSClonePreservesUniqueResourceForkAllocation() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        let originalURL = rootURL.appending(path: "a-original.bin")
        let clonedURL = rootURL.appending(path: "z-clone.bin")

        try Data(repeating: 0xC3, count: 4 * 1_024 * 1_024).write(to: originalURL)
        try cloneFile(at: originalURL, to: clonedURL)
        try setExtendedAttribute(
            named: "com.apple.ResourceFork",
            data: Data(repeating: 0x5A, count: 256 * 1_024),
            at: clonedURL
        )

        let originalMetadata = try await storage(of: originalURL)
        let clonedMetadata = try await storage(of: clonedURL)
        #expect(clonedMetadata.cloneIdentity == originalMetadata.cloneIdentity)
        #expect(clonedMetadata.allocatedSize > clonedMetadata.dataAllocatedSize)

        let snapshot = try await finishedSnapshot(
            target: ScanTarget(url: rootURL),
            options: ScanOptions()
        )
        let cloneNode = try #require(rootChildren(in: snapshot).first(where: { $0.url == clonedURL }))
        let expectedCloneAllocation = clonedMetadata.allocatedSize - clonedMetadata.dataAllocatedSize
        let expectedTotal = originalMetadata.allocatedSize + expectedCloneAllocation

        #expect(cloneNode.allocatedSize == expectedCloneAllocation)
        #expect(cloneNode.allocatedSize > 0)
        #expect(snapshot.root.allocatedSize == expectedTotal)
        #expect(snapshot.aggregateStats.totalAllocatedSize == expectedTotal)
    }

    @Test(.enabled(if: try TestFileSystem.supportsCloning(), "Requires file cloning on the fixture volume"))
    func testModifiedAPFSCloneRetainsAllocatedStorage() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        let originalURL = rootURL.appending(path: "original.bin")
        let clonedURL = rootURL.appending(path: "cloned.bin")

        try Data(repeating: 0x5D, count: 4 * 1_024 * 1_024).write(to: originalURL)
        try cloneFile(at: originalURL, to: clonedURL)
        let clonedFile = try FileHandle(forWritingTo: clonedURL)
        defer { try? clonedFile.close() }
        try clonedFile.seek(toOffset: 2 * 1_024 * 1_024)
        try clonedFile.write(contentsOf: Data(repeating: 0xA7, count: 4_096))
        try clonedFile.synchronize()

        let originalMetadata = try await storage(of: originalURL)
        let clonedMetadata = try await storage(of: clonedURL)
        #expect(originalMetadata.cloneIdentity == nil)
        #expect(clonedMetadata.cloneIdentity == nil)
        #expect(originalMetadata.mayShareDataBlocks)
        #expect(clonedMetadata.mayShareDataBlocks)

        let snapshot = try await finishedSnapshot(
            target: ScanTarget(url: rootURL),
            options: ScanOptions()
        )
        let children = rootChildren(in: snapshot)

        #expect(snapshot.aggregateStats.fileCount == 2)
        #expect(children.allSatisfy { $0.allocatedSize > 0 })
        let allChildrenMayShareDataBlocks = children.allSatisfy(\.mayShareDataBlocks)
        #expect(allChildrenMayShareDataBlocks)
        #expect(snapshot.root.allocatedSize == children.map(\.allocatedSize).reduce(0, +))
    }

    @Test
    func testScanTargetNormalizesSyntheticRootAliases() {
        let nofollowTarget = ScanTarget(url: URL(filePath: "/.nofollow/Users/example", directoryHint: .isDirectory))
        let resolveTarget = ScanTarget(url: URL(filePath: "/.resolve/System/Volumes/Data", directoryHint: .isDirectory))
        let rootAliasTarget = ScanTarget(url: URL(filePath: "/.nofollow", directoryHint: .isDirectory))

        #expect(nofollowTarget.url.path == "/Users/example")
        #expect(resolveTarget.url.path == "/System/Volumes/Data")
        #expect(rootAliasTarget.url.path == "/")
        #expect(rootAliasTarget.kind == .volume)
    }

    @Test
    func testScanTargetResolvesSymlinkRoots() throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        let realDirectory = rootURL.appending(path: "Real", directoryHint: .isDirectory)
        let symlinkURL = rootURL.appending(path: "Linked", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: realDirectory, withIntermediateDirectories: true)
        try FileManager.default.createSymbolicLink(at: symlinkURL, withDestinationURL: realDirectory)

        let target = ScanTarget(url: symlinkURL)

        #expect(target.url.path == realDirectory.path)
        #expect(target.id == realDirectory.path)
    }

    enum SnapshotTransform: CaseIterable {
        case removingNodes, replacingNode, updatedAfterSubtreeRescan, scoped
    }

    @Test(arguments: SnapshotTransform.allCases)
    func testSnapshotTransformsKeepWhenTheTreeWasRead(transform: SnapshotTransform) async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }
        let folderURL = rootURL.appending(path: "folder", directoryHint: .isDirectory)
        let fileURL = folderURL.appending(path: "payload.bin")
        try FileManager.default.createDirectory(at: folderURL, withIntermediateDirectories: false)
        try Data(repeating: 0x5A, count: 1_024).write(to: fileURL)
        let scanned = try await finishedSnapshot(
            target: ScanTarget(url: rootURL, kind: .volume),
            options: ScanOptions(),
            engine: ScanEngine()
        )
        let treeReadStartedAt = Date(timeIntervalSince1970: 1)
        let snapshot = ScanSnapshot(
            id: scanned.id, target: scanned.target, treeStore: scanned.treeStore,
            startedAt: scanned.startedAt, treeReadStartedAt: treeReadStartedAt, finishedAt: scanned.finishedAt,
            scanWarnings: scanned.scanWarnings, isComplete: true, scanOptions: scanned.scanOptions,
            volumeCapacity: scanned.volumeCapacity
        )

        let updated: ScanSnapshot?
        switch transform {
        case .removingNodes:
            updated = try snapshot.removingNodes(ids: [fileURL.path], cancellationCheck: {})
        case .replacingNode:
            let folder = try #require(try snapshot.treeStore.logicalScope(rootedAt: folderURL.path, cancellationCheck: {}))
            updated = try snapshot.replacingNode(
                id: folderURL.path, with: folder, cancellation: ParallelCancellation()
            )
        case .updatedAfterSubtreeRescan:
            updated = snapshot.updatedAfterSubtreeRescan(
                finishedAt: .now, volumeCapacity: nil, reconcilesVolumeCapacity: true
            )
        case .scoped:
            updated = try snapshot.scoped(to: ScanTarget(url: folderURL), cancellationCheck: {})
        }

        #expect(try #require(updated).treeReadStartedAt == treeReadStartedAt)
    }

    @Test
    func testCapacityReconciliationPolicyExcludesAllAPFSVolumes() {
        #expect(
            !(ScanEngine.shouldReconcileVolumeCapacity(
                fileSystemType: " APFS "
            )))
        #expect(
            !(ScanEngine.shouldReconcileVolumeCapacity(
                fileSystemType: "apfs"
            )))
        #expect(
            ScanEngine.shouldReconcileVolumeCapacity(
                fileSystemType: "hfs"
            ))
    }

    @Test
    func testFolderScanTraversesStartupVolumeFirmlinkChildren() async throws {
        try requireCupsFirmlinkFixture()

        let engine = ScanEngine()
        var warnings: [ScanWarning] = []
        var finished: ScanSnapshot?
        for try await event in engine.scan(
            target: ScanTarget(
                url: URL(filePath: "/usr/libexec", directoryHint: .isDirectory),
                kind: .folder
            ),
            options: ScanOptions()
        ) {
            switch event {
            case .warning(let warning):
                warnings.append(warning)
            case .finished(let snapshot):
                finished = snapshot
            case .executionMode, .progress:
                break
            }
        }

        let snapshot = try #require(finished)
        let cups = try #require(rootChildren(in: snapshot).first(where: { $0.name == "cups" }))
        #expect(
            cups.isSelfAccessible == true,
            "A folder scan must open the firmlink directory /usr/libexec/cups.")
        #expect(
            containsChildren(cups, in: snapshot),
            "A folder scan must list the children of /usr/libexec/cups.")
        #expect(
            !(warnings.contains { $0.path == "/usr/libexec/cups" }),
            "A folder scan must not warn that /usr/libexec/cups is inaccessible.")
    }

    private func requireCupsFirmlinkFixture() throws {
        let firmlinksURL = URL(filePath: "/usr/share/firmlinks")
        let listsCups = (try? String(contentsOf: firmlinksURL, encoding: .utf8))?
            .split(whereSeparator: \.isNewline)
            .contains { line in
                line.split(whereSeparator: { $0 == " " || $0 == "\t" }).first == "/usr/libexec/cups"
            } == true
        guard listsCups else {
            throw TestFixtureError(
                "This integration test requires /usr/share/firmlinks to list /usr/libexec/cups.")
        }

        let cupsURL = URL(filePath: "/usr/libexec/cups", directoryHint: .isDirectory)
        let cupsChildren = try? FileManager.default.contentsOfDirectory(
            at: cupsURL,
            includingPropertiesForKeys: nil
        )
        guard let cupsChildren, !cupsChildren.isEmpty else {
            throw TestFixtureError(
                "This integration test requires /usr/libexec/cups to be a readable directory with at least one child.")
        }
    }

    @Test
    func testAPFSVolumeSnapshotKeepsScannedAllocatedTotal() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        try Data(repeating: 0x5A, count: 1_024).write(to: rootURL.appending(path: "payload.bin"))

        let engine = ScanEngine(volumeFileSystemTypeProvider: { _ in "apfs" })
        let snapshot = try await finishedSnapshot(
            target: ScanTarget(url: rootURL, kind: .volume),
            options: ScanOptions(),
            engine: engine
        )
        let children = rootChildren(in: snapshot)

        let hasSyntheticChildren = children.contains(where: \.isSynthetic)
        #expect(!hasSyntheticChildren)
        #expect(snapshot.root.allocatedSize == children.reduce(0) { $0 + $1.allocatedSize })
        #expect(snapshot.aggregateStats.totalAllocatedSize == snapshot.root.allocatedSize)
    }

    @Test
    func testDirectoryChildrenAreOrderedDeterministically() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        for (index, name) in ["zeta.txt", "file-10.txt", "file-2.txt", "alpha.txt"].enumerated() {
            try Data(repeating: UInt8(index), count: 16).write(to: rootURL.appending(path: name))
        }
        try Data(repeating: 0x42, count: 16_384).write(to: rootURL.appending(path: "large.bin"))

        let snapshot = try await finishedSnapshot(
            target: ScanTarget(url: rootURL),
            options: ScanOptions()
        )

        #expect(
            rootChildren(in: snapshot).map(\.name) == [
                "large.bin", "alpha.txt", "file-2.txt", "file-10.txt", "zeta.txt",
            ])
    }

    @Test
    func testParallelDirectoryTraversalMatchesSerialTraversal() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        for directoryIndex in 0..<12 {
            let directoryURL = rootURL.appending(
                path: String(format: "group-%02d", directoryIndex), directoryHint: .isDirectory)
            try FileManager.default.createDirectory(at: directoryURL, withIntermediateDirectories: true)

            for fileIndex in 0..<6 {
                let fileURL = directoryURL.appending(path: String(format: "direct-%02d.dat", fileIndex))
                try Data(repeating: UInt8(directoryIndex + fileIndex), count: 32 + directoryIndex + fileIndex).write(
                    to: fileURL)
            }

            for nestedIndex in 0..<4 {
                let nestedURL = directoryURL.appending(
                    path: String(format: "nested-%02d", nestedIndex), directoryHint: .isDirectory)
                try FileManager.default.createDirectory(at: nestedURL, withIntermediateDirectories: true)

                for fileIndex in 0..<3 {
                    let fileURL = nestedURL.appending(path: String(format: "payload-%02d.bin", fileIndex))
                    try Data(repeating: UInt8(nestedIndex + fileIndex), count: 17 + nestedIndex + fileIndex).write(
                        to: fileURL)
                }
            }

            try Data(repeating: 0xC, count: 128).write(to: directoryURL.appending(path: "ignored.skip"))
        }

        var serialOptions = ScanOptions()
        serialOptions.autoSummarizeDirectories = false
        serialOptions.exclusionPatterns = ["*.skip"]
        serialOptions.directoryTraversalWorkerLimit = 1
        serialOptions.directoryClassificationWorkerLimit = 1
        serialOptions.atomicSummaryWorkerLimit = 1

        var parallelOptions = serialOptions
        parallelOptions.directoryTraversalWorkerLimit = 4

        let serialSnapshot = try await finishedSnapshot(target: ScanTarget(url: rootURL), options: serialOptions)
        let parallelSnapshot = try await finishedSnapshot(target: ScanTarget(url: rootURL), options: parallelOptions)

        #expect(rootChildren(in: parallelSnapshot).map(\.name) == rootChildren(in: serialSnapshot).map(\.name))
        #expect(parallelSnapshot.root.descendantFileCount == serialSnapshot.root.descendantFileCount)
        #expect(parallelSnapshot.root.logicalSize == serialSnapshot.root.logicalSize)
        #expect(parallelSnapshot.root.allocatedSize == serialSnapshot.root.allocatedSize)
        #expect(parallelSnapshot.aggregateStats.fileCount == serialSnapshot.aggregateStats.fileCount)
        #expect(parallelSnapshot.aggregateStats.directoryCount == serialSnapshot.aggregateStats.directoryCount)
        #expect(parallelSnapshot.aggregateStats.totalLogicalSize == serialSnapshot.aggregateStats.totalLogicalSize)
        #expect(parallelSnapshot.aggregateStats.totalAllocatedSize == serialSnapshot.aggregateStats.totalAllocatedSize)

        for serialChild in rootChildren(in: serialSnapshot) {
            let parallelChild = try #require(rootChildren(in: parallelSnapshot).first { $0.id == serialChild.id })
            #expect(
                children(of: parallelChild, in: parallelSnapshot).map(\.name)
                    == children(of: serialChild, in: serialSnapshot).map(\.name))
        }
        #expect(!(parallelSnapshot.treeStore.nodesByID.keys.contains { $0.hasSuffix("ignored.skip") }))
    }

    @Test
    func testInFlightAtomicSummaryWorkFoldsIntoTraversalProgress() {
        var metrics = ScanMetrics()
        metrics.discoveredItems = 1
        metrics.completedTraversalWeight = 0.2
        metrics.atomicSummaryCompletedTraversalWeight = 0.3

        metrics.recalculateProgress()

        #expect((45...50).contains(metrics.progressPercentage))
    }

    @Test
    func testKnownPendingSummariesUseObservedDescendantWorkInCountCap() {
        var metrics = ScanMetrics()
        metrics.filesVisited = 10_000
        metrics.discoveredItems = 4
        metrics.completedItems = 2
        metrics.enumeratedDirectoryCount = 1
        metrics.completedTraversalWeight = 0.9
        metrics.pendingPackageSummaryCount = 2
        metrics.completedPackageSummaryCount = 1
        metrics.completedPackageSummaryVisitedItemCount = 10_000
        metrics.completedSummaryAdditionalVisitedItemCount = 10_000

        metrics.recalculateProgress()

        // One of three similarly sized packages has finished.
        #expect((30...34).contains(metrics.progressPercentage))
    }

    @Test
    func testUnobservedPendingSummaryRetainsConservativeRemainingWork() {
        var metrics = ScanMetrics()
        metrics.discoveredItems = 1
        metrics.enumeratedDirectoryCount = 1
        metrics.completedTraversalWeight = 0.9
        metrics.pendingPackageSummaryCount = 1

        metrics.recalculateProgress()

        #expect(metrics.progressPercentage < 5)
    }

    @Test
    func testSummaryOnlyWorkParticipatesInCountCapWithoutOrdinaryEnumeration() {
        var metrics = ScanMetrics()
        metrics.discoveredItems = 1
        metrics.completedTraversalWeight = 0.9
        metrics.pendingPackageSummaryCount = 1
        metrics.atomicSummaryVisitedItems = 100
        metrics.atomicSummaryEstimatedRemainingItems = 900
        metrics.activeAtomicSummaryCount = 1
        metrics.activePackageSummaryCount = 1
        metrics.activePackageSummaryVisitedItems = 100
        metrics.activePackageSummaryEstimatedRemainingItems = 900

        metrics.recalculateProgress()

        #expect((9...10).contains(metrics.progressPercentage))
    }

    @Test
    func testSummaryVisitedWorkUsesSameUnitsAcrossOverlayCommitTransition() {
        var active = ScanMetrics()
        active.discoveredItems = 4
        active.completedItems = 1
        active.enumeratedDirectoryCount = 1
        active.completedTraversalWeight = 0.5
        active.atomicSummaryCompletedTraversalWeight = 0.4
        active.atomicSummaryVisitedItems = 1_000
        active.activeAtomicSummaryCount = 1
        active.activePackageSummaryCount = 1
        active.activePackageSummaryVisitedItems = 1_000
        active.pendingPackageSummaryCount = 1
        active.recalculateProgress()

        var committed = ScanMetrics()
        committed.discoveredItems = 4
        committed.completedItems = 2
        committed.enumeratedDirectoryCount = 1
        committed.completedTraversalWeight = 0.9
        committed.completedSummaryAdditionalVisitedItemCount = 1_000
        committed.completedPackageSummaryCount = 1
        committed.completedPackageSummaryVisitedItemCount = 1_000
        committed.recalculateProgress()

        #expect(active.progressPercentage >= 85)
        #expect(abs((committed.progressFraction) - (active.progressFraction)) <= 0.0001)
    }

    @Test
    func testInFlightAtomicSummaryWorkParticipatesInCountCap() {
        var metrics = ScanMetrics()
        metrics.discoveredItems = 10
        metrics.completedItems = 2
        metrics.enumeratedDirectoryCount = 1
        metrics.completedTraversalWeight = 0.9
        metrics.atomicSummaryVisitedItems = 1_000
        metrics.atomicSummaryEstimatedRemainingItems = 9_000
        metrics.activeAtomicSummaryCount = 1
        metrics.activePackageSummaryCount = 1
        metrics.activePackageSummaryVisitedItems = 1_000
        metrics.activePackageSummaryEstimatedRemainingItems = 9_000
        metrics.pendingPackageSummaryCount = 1

        metrics.recalculateProgress()

        #expect((9...10).contains(metrics.progressPercentage))
    }

    @Test
    func testActiveAutoSummaryTransfersRepresentedChildrenOutOfOrdinaryWork() {
        var metrics = ScanMetrics()
        metrics.discoveredItems = 1_001
        metrics.enumeratedDirectoryCount = 1
        metrics.completedTraversalWeight = 0.99
        metrics.pendingAutoSummaryRepresentedItemCount = 1_000
        metrics.atomicSummaryVisitedItems = 900
        metrics.atomicSummaryEstimatedRemainingItems = 100
        metrics.activeAtomicSummaryCount = 1
        metrics.activeAutoSummaryRepresentedItemCount = 1_000

        metrics.recalculateProgress()

        #expect((85...90).contains(metrics.progressPercentage))
    }

    @Test
    func testMixedSummaryPopulationsAddDisjointRemainingWork() {
        var metrics = ScanMetrics()
        metrics.discoveredItems = 103
        metrics.enumeratedDirectoryCount = 1
        metrics.completedTraversalWeight = 0.9
        metrics.pendingPackageSummaryCount = 2
        metrics.pendingAutoSummaryRepresentedItemCount = 100
        metrics.atomicSummaryVisitedItems = 150
        metrics.atomicSummaryEstimatedRemainingItems = 950
        metrics.activeAtomicSummaryCount = 2
        metrics.activePackageSummaryCount = 1
        metrics.activePackageSummaryVisitedItems = 100
        metrics.activePackageSummaryEstimatedRemainingItems = 900
        metrics.activeAutoSummaryRepresentedItemCount = 100

        metrics.recalculateProgress()

        // Active work has 950 units remaining. The second, not-yet-registered
        // package independently contributes the active package's 1,000-unit estimate.
        #expect((6...7).contains(metrics.progressPercentage))
    }

    @Test
    func testFinalizationProgressCoversAssemblyAndIndexing() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        for index in 0..<700 {
            let directoryURL = rootURL.appending(path: "Folder-\(index)", directoryHint: .isDirectory)
            try FileManager.default.createDirectory(at: directoryURL, withIntermediateDirectories: true)
        }

        let engine = ScanEngine()
        var finalizingProgress: [ScanMetrics] = []
        var didFinish = false

        for try await event in engine.scan(target: ScanTarget(url: rootURL), options: ScanOptions()) {
            switch event {
            case .progress(let metrics) where metrics.isFinalizing:
                finalizingProgress.append(metrics)
            case .finished:
                didFinish = true
            case .executionMode, .progress, .warning:
                break
            }
        }

        #expect(didFinish)
        #expect(finalizingProgress.first?.currentPath == String(localized: "Summarizing results…"))
        #expect(finalizingProgress.contains { $0.finalizationFraction == 0.5 })
        #expect(finalizingProgress.contains { $0.finalizationFraction > 0.5 && $0.finalizationFraction < 1 })
        #expect(finalizingProgress.last?.finalizationFraction == 1)

        for pair in zip(finalizingProgress, finalizingProgress.dropFirst()) {
            #expect(pair.1.progressFraction >= pair.0.progressFraction)
        }
    }

    @Test
    func testEmptyDirectoryScanProducesEmptyRootNode() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        let snapshot = try await finishedSnapshot(
            target: ScanTarget(url: rootURL),
            options: ScanOptions()
        )

        #expect(snapshot.root.isDirectory)
        #expect(snapshot.root.url.path == rootURL.path)
        #expect(rootChildren(in: snapshot).isEmpty)
        #expect(snapshot.aggregateStats.directoryCount == 1)
        #expect(snapshot.aggregateStats.fileCount == 0)
    }

    @Test
    func testEmptySubdirectoryIsRetainedInTree() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        let emptyDirectoryURL = rootURL.appending(path: "Empty", directoryHint: .isDirectory)
        let fileURL = rootURL.appending(path: "payload.txt")

        try FileManager.default.createDirectory(at: emptyDirectoryURL, withIntermediateDirectories: true)
        try Data("payload".utf8).write(to: fileURL)

        let snapshot = try await finishedSnapshot(
            target: ScanTarget(url: rootURL),
            options: ScanOptions()
        )

        let emptyNode = try #require(rootChildren(in: snapshot).first(where: { $0.name == "Empty" }))
        #expect(emptyNode.isDirectory)
        #expect(children(of: emptyNode, in: snapshot).isEmpty)
        #expect(emptyNode.descendantFileCount == 0)
    }

    @Test
    func testByteEstimatePreventsPrematureFinalizingProgress() {
        var metrics = ScanMetrics()
        metrics.estimatedTotalBytes = 10_000
        metrics.discoveredItems = 6
        metrics.completedItems = 5
        metrics.completedTraversalWeight = 0.9
        metrics.filesVisited = 500
        metrics.bytesDiscovered = 1_200

        metrics.recalculateProgress()

        #expect(metrics.progressFraction < 0.5)
    }

    @Test
    func testTraversalWeightDrivesProgressWithoutByteEstimate() {
        var metrics = ScanMetrics()
        metrics.filesVisited = 10
        metrics.completedTraversalWeight = 0.5

        metrics.recalculateProgress()

        #expect((45...50).contains(metrics.progressPercentage))
    }

    @Test
    func testDirectoryScanProgressStaysLowWhenLittleWeightIsCompleted() {
        var metrics = ScanMetrics()
        metrics.filesVisited = 5_000
        metrics.discoveredItems = 5_200
        metrics.completedItems = 5_000
        metrics.bytesDiscovered = 50_000_000_000
        metrics.completedTraversalWeight = 0.02

        metrics.recalculateProgress()

        #expect(metrics.progressFraction < 0.05)
    }

    @Test
    func testFrontierExtrapolationCapsProgressInSkewedTrees() {
        var metrics = ScanMetrics()
        // 2,000 flat files completed; one giant unexplored sibling directory remains.
        // The weight model alone would report ~99% here.
        metrics.filesVisited = 2_000
        metrics.discoveredItems = 2_001
        metrics.completedItems = 2_000
        metrics.enumeratedDirectoryCount = 1
        metrics.pendingDirectoryCount = 1
        metrics.discoveredDirectoryCount = 2
        metrics.completedTraversalWeight = 2_000.0 / 2_008.0

        metrics.recalculateProgress()

        #expect(metrics.progressFraction < 0.35)
    }

    @Test
    func testItemCountCapAppliesWhenFrontierDrainsButFilesRemain() {
        var metrics = ScanMetrics()
        // 1,000 sibling files completed, then one directory was enumerated and yielded
        // 5,000 flat files (no subdirectories), draining the frontier to zero. Most of the
        // discovered files are still unprocessed, but the weight model alone reports ~94%
        // because the 1,000 completed files held nearly all of the root's split weight.
        metrics.filesVisited = 1_000
        metrics.discoveredItems = 6_001
        metrics.completedItems = 1_000
        metrics.enumeratedDirectoryCount = 2
        metrics.pendingDirectoryCount = 0
        metrics.discoveredDirectoryCount = 2
        metrics.completedTraversalWeight = 1_000.0 / 1_008.0

        metrics.recalculateProgress()

        // The item-count cap, (completed + enumerated) / discovered ≈ 0.167, must hold the
        // bar near the true ~17% rather than letting the weight estimate jump to ~94%.
        #expect(metrics.progressFraction < 0.30)
    }

    @Test
    func testVolumeByteEstimateBlendsWithTraversalWeight() {
        var metrics = ScanMetrics()
        metrics.filesVisited = 100
        metrics.estimatedTotalBytes = 1_000
        metrics.bytesDiscovered = 500
        metrics.completedTraversalWeight = 0.3

        var traversalOnly = metrics
        traversalOnly.estimatedTotalBytes = 0
        traversalOnly.recalculateProgress()
        var bothHalfway = metrics
        bothHalfway.completedTraversalWeight = 0.5
        bothHalfway.recalculateProgress()

        metrics.recalculateProgress()

        #expect(traversalOnly.progressFraction < metrics.progressFraction)
        #expect(metrics.progressFraction < bothHalfway.progressFraction)
    }

    @Test
    func testFinalizationProgressMapsAboveTraversalSpan() {
        var metrics = ScanMetrics()
        metrics.filesVisited = 100
        metrics.completedTraversalWeight = 1
        metrics.recalculateProgress()

        let traversalEnd = metrics.progressFraction
        metrics.isFinalizing = true
        metrics.finalizationFraction = 0.5
        metrics.recalculateProgress()
        let halfway = metrics.progressFraction
        #expect(halfway > traversalEnd)

        metrics.finalizationFraction = 1
        metrics.recalculateProgress()
        #expect(metrics.progressFraction > halfway)
        #expect(metrics.progressFraction < 1)

        metrics.recalculateProgress(isComplete: true)
        #expect(metrics.progressFraction == 1)
    }

    @Test(arguments: [
        (true, 10, true),
        (false, 10, false),
        (true, 21, false),
    ])
    func testAutoSummaryRespectsEnabledFlagAndFileCountThreshold(
        isEnabled: Bool,
        minimumFileCount: Int,
        expectsSummary: Bool
    ) async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        let projectsURL = rootURL.appending(path: "projects", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: projectsURL, withIntermediateDirectories: true)
        let cacheURL = projectsURL.appending(path: "cache", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: cacheURL, withIntermediateDirectories: true)

        for i in 0..<20 {
            let fileURL = cacheURL.appending(path: "file_\(i).tmp")
            try Data(repeating: UInt8(i % 256), count: 32).write(to: fileURL)  // 32 bytes each
        }

        var options = ScanOptions()
        options.autoSummarizeDirectories = isEnabled
        options.autoSummarizeMinFileCount = minimumFileCount
        options.autoSummarizeMaxAverageFileSize = 256
        options.autoSummarizeMinDepthForSummarization = 2

        let snapshot = try await finishedSnapshot(
            target: ScanTarget(url: rootURL),
            options: options
        )

        let projectsNode = try #require(rootChildren(in: snapshot).first(where: { $0.name == "projects" }))
        let cacheNode = try #require(children(of: projectsNode, in: snapshot).first(where: { $0.name == "cache" }))
        #expect(cacheNode.isAutoSummarized == expectsSummary)
        #expect(children(of: cacheNode, in: snapshot).count == (expectsSummary ? 0 : 20))
        #expect(cacheNode.descendantFileCount == 20)
        #expect(cacheNode.itemKind == (expectsSummary ? "Summarized" : "Folder"))
        #expect(cacheNode.secondaryStatusText == (expectsSummary ? "Summarized (20 files)" : nil))
    }

    @Test
    func testDeepTinyFileDirectoryIsAutoSummarized() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        let projectsURL = rootURL.appending(path: "projects", directoryHint: .isDirectory)
        let cacheURL = projectsURL.appending(path: "cache", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: cacheURL, withIntermediateDirectories: true)

        for index in 0..<12 {
            let shardURL = cacheURL.appending(path: "shard-\(index)", directoryHint: .isDirectory)
            try FileManager.default.createDirectory(at: shardURL, withIntermediateDirectories: true)
            try Data(repeating: UInt8(index), count: 32).write(to: shardURL.appending(path: "payload.tmp"))
        }

        var options = ScanOptions()
        options.autoSummarizeMinFileCount = 10
        options.autoSummarizeMaxAverageFileSize = 256
        options.autoSummarizeMinDepthForSummarization = 2

        let snapshot = try await finishedSnapshot(
            target: ScanTarget(url: rootURL),
            options: options
        )

        let projectsNode = try #require(rootChildren(in: snapshot).first(where: { $0.name == "projects" }))
        let cacheNode = try #require(children(of: projectsNode, in: snapshot).first(where: { $0.name == "cache" }))
        #expect(cacheNode.isAutoSummarized)
        #expect(!(containsChildren(cacheNode, in: snapshot)))
        #expect(cacheNode.descendantFileCount == 12)
    }

    #if DEBUG
    #endif

    @Test
    func testNodeModulesPnpmStoreAutoSummarizesAtShallowDepth() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        let packageURL =
            rootURL
            .appending(path: "node_modules", directoryHint: .isDirectory)
            .appending(path: ".pnpm/left-pad@1.3.0/node_modules/left-pad", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: packageURL, withIntermediateDirectories: true)

        for index in 0..<20 {
            try Data(repeating: UInt8(index), count: 32)
                .write(to: packageURL.appending(path: "file-\(index).js"))
        }

        var options = ScanOptions(includeHiddenFiles: true)
        options.autoSummarizeMinFileCount = 20
        options.autoSummarizeMaxAverageFileSize = 256
        options.autoSummarizeMinDepthForSummarization = 2

        let snapshot = try await finishedSnapshot(
            target: ScanTarget(url: rootURL),
            options: options
        )

        let nodeModulesNode = try #require(rootChildren(in: snapshot).first(where: { $0.name == "node_modules" }))
        #expect(nodeModulesNode.isAutoSummarized)
        #expect(!(containsChildren(nodeModulesNode, in: snapshot)))
        #expect(nodeModulesNode.descendantFileCount == 20)
    }

    @Test
    func testScopedNodePackageContainerAutoSummarizesAtShallowDepth() async throws {
        let nodeModulesURL = try makeTemporaryDirectory().appending(path: "node_modules", directoryHint: .isDirectory)
        defer { try? FileManager.default.removeItem(at: nodeModulesURL.deletingLastPathComponent()) }

        let packageURL =
            nodeModulesURL
            .appending(path: "@radix-ui/colors/dist", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: packageURL, withIntermediateDirectories: true)

        for index in 0..<20 {
            try Data(repeating: UInt8(index), count: 24)
                .write(to: packageURL.appending(path: "token-\(index).js"))
        }

        var options = ScanOptions()
        options.autoSummarizeMinFileCount = 20
        options.autoSummarizeMaxAverageFileSize = 256
        options.autoSummarizeMinDepthForSummarization = 2

        let snapshot = try await finishedSnapshot(
            target: ScanTarget(url: nodeModulesURL),
            options: options
        )

        let scopeNode = try #require(rootChildren(in: snapshot).first(where: { $0.name == "@radix-ui" }))
        #expect(scopeNode.isAutoSummarized)
        #expect(!(containsChildren(scopeNode, in: snapshot)))
        #expect(scopeNode.descendantFileCount == 20)
    }

    @Test
    func testNestedNodeModulesForestAutoSummarizesThroughSparseParent() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        let nodeModulesURL =
            rootURL
            .appending(path: "workspace/packages/app/node_modules", directoryHint: .isDirectory)
        let packageURL =
            nodeModulesURL
            .appending(path: "vite/dist/client", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: packageURL, withIntermediateDirectories: true)

        for index in 0..<20 {
            try Data(repeating: UInt8(index), count: 40)
                .write(to: packageURL.appending(path: "chunk-\(index).js"))
        }

        var options = ScanOptions()
        options.autoSummarizeMinFileCount = 20
        options.autoSummarizeMaxAverageFileSize = 256
        options.autoSummarizeMinDepthForSummarization = 2

        let snapshot = try await finishedSnapshot(
            target: ScanTarget(url: rootURL),
            options: options
        )

        let workspaceNode = try #require(rootChildren(in: snapshot).first(where: { $0.name == "workspace" }))
        let packagesNode = try #require(
            children(of: workspaceNode, in: snapshot).first(where: { $0.name == "packages" }))
        let appNode = try #require(children(of: packagesNode, in: snapshot).first(where: { $0.name == "app" }))
        let nodeModulesNode = try #require(
            children(of: appNode, in: snapshot).first(where: { $0.name == "node_modules" }))
        #expect(nodeModulesNode.isAutoSummarized)
        #expect(!(containsChildren(nodeModulesNode, in: snapshot)))
        #expect(nodeModulesNode.descendantFileCount == 20)
    }

    @Test
    func testSparseAncestorDefersAutoSummarizationToDenseDescendant() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        let projectsURL = rootURL.appending(path: "projects", directoryHint: .isDirectory)
        let cacheURL = projectsURL.appending(path: "cache", directoryHint: .isDirectory)
        let denseURL = cacheURL.appending(path: "dense", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: denseURL, withIntermediateDirectories: true)

        for index in 0..<20 {
            try Data(repeating: UInt8(index), count: 32)
                .write(to: denseURL.appending(path: "payload-\(index).tmp"))
        }

        var options = ScanOptions()
        options.autoSummarizeMinFileCount = 20
        options.autoSummarizeMaxAverageFileSize = 256
        options.autoSummarizeMinDepthForSummarization = 2

        let snapshot = try await finishedSnapshot(
            target: ScanTarget(url: rootURL),
            options: options
        )

        let projectsNode = try #require(rootChildren(in: snapshot).first(where: { $0.name == "projects" }))
        let cacheNode = try #require(children(of: projectsNode, in: snapshot).first(where: { $0.name == "cache" }))
        let denseNode = try #require(children(of: cacheNode, in: snapshot).first(where: { $0.name == "dense" }))

        #expect(!(cacheNode.isAutoSummarized))
        #expect(denseNode.isAutoSummarized)
        #expect(!(containsChildren(denseNode, in: snapshot)))
        #expect(denseNode.descendantFileCount == 20)
    }

    @Test
    func testAutoSummarizedDirectoryIncludesPackageLeafContents() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        let projectsURL = rootURL.appending(path: "projects", directoryHint: .isDirectory)
        let cacheURL = projectsURL.appending(path: "cache", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: cacheURL, withIntermediateDirectories: true)

        for i in 0..<12 {
            let fileURL = cacheURL.appending(path: "file_\(i).tmp")
            try Data(repeating: UInt8(i), count: 32).write(to: fileURL)
        }

        let packageBinaryURL =
            cacheURL
            .appending(path: "Tool.app", directoryHint: .isDirectory)
            .appending(path: "Contents/MacOS/Tool")
        try FileManager.default.createDirectory(
            at: packageBinaryURL.deletingLastPathComponent(), withIntermediateDirectories: true)
        try Data(repeating: 0x5A, count: 2_048).write(to: packageBinaryURL)

        var options = ScanOptions()
        options.autoSummarizeMinFileCount = 10
        options.autoSummarizeMaxAverageFileSize = 256
        options.autoSummarizeMinDepthForSummarization = 2

        let snapshot = try await finishedSnapshot(
            target: ScanTarget(url: rootURL),
            options: options
        )

        let projectsNode = try #require(rootChildren(in: snapshot).first(where: { $0.name == "projects" }))
        let cacheNode = try #require(children(of: projectsNode, in: snapshot).first(where: { $0.name == "cache" }))
        #expect(cacheNode.isAutoSummarized)
        #expect(cacheNode.descendantFileCount == 13)
        #expect(cacheNode.logicalSize >= (12 * 32) + 2_048)
        #expect(snapshot.aggregateStats.fileCount == 13)

        let rebuiltStore = FileTreeStore(
            rootID: snapshot.treeStore.rootID,
            nodesByID: snapshot.treeStore.nodesByID,
            childIDsByID: snapshot.treeStore.childIDsByID
        )
        let scannedStats = snapshot.aggregateStats
        let rebuiltStats = rebuiltStore.aggregateStats
        #expect(scannedStats.fileCount == rebuiltStats.fileCount)
        #expect(scannedStats.directoryCount == rebuiltStats.directoryCount)
        #expect(scannedStats.accessibleItemCount == rebuiltStats.accessibleItemCount)
        #expect(scannedStats.inaccessibleItemCount == rebuiltStats.inaccessibleItemCount)
        #expect(scannedStats.totalAllocatedSize == rebuiltStats.totalAllocatedSize)
        #expect(scannedStats.totalLogicalSize == rebuiltStats.totalLogicalSize)
    }

    @Test
    func testAutoSummarizedDirectoryCountsAsSingleVisitedDirectory() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        let projectsURL = rootURL.appending(path: "projects", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: projectsURL, withIntermediateDirectories: true)
        let cacheURL = projectsURL.appending(path: "cache", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: cacheURL, withIntermediateDirectories: true)

        for i in 0..<20 {
            let fileURL = cacheURL.appending(path: "file_\(i).tmp")
            try Data(repeating: UInt8(i % 256), count: 32).write(to: fileURL)
        }

        var options = ScanOptions()
        options.autoSummarizeMinFileCount = 10
        options.autoSummarizeMaxAverageFileSize = 256
        options.autoSummarizeMinDepthForSummarization = 2

        let engine = ScanEngine()
        var finalMetrics = ScanMetrics()

        for try await event in engine.scan(target: ScanTarget(url: rootURL), options: options) {
            if case .progress(let metrics) = event {
                finalMetrics = metrics
            }
        }

        #expect(finalMetrics.directoriesVisited == 3)
        #expect(finalMetrics.filesVisited == 20)
    }

    @Test
    func testAutoSummarizedDirectoryReleasesChildDirectoryDiscoveryCounts() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        let projectsURL = rootURL.appending(path: "projects", directoryHint: .isDirectory)
        let cacheURL = projectsURL.appending(path: "cache", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: cacheURL, withIntermediateDirectories: true)

        for index in 0..<12 {
            let shardURL = cacheURL.appending(path: "shard-\(index)", directoryHint: .isDirectory)
            try FileManager.default.createDirectory(at: shardURL, withIntermediateDirectories: true)
            try Data(repeating: UInt8(index), count: 32).write(to: shardURL.appending(path: "payload.tmp"))
        }

        var options = ScanOptions()
        options.autoSummarizeMinFileCount = 10
        options.autoSummarizeMaxAverageFileSize = 256
        options.autoSummarizeMinDepthForSummarization = 2

        let engine = ScanEngine()
        var progressSnapshots: [ScanMetrics] = []
        var finalSnapshot: ScanSnapshot?

        for try await event in engine.scan(target: ScanTarget(url: rootURL), options: options) {
            switch event {
            case .executionMode:
                break
            case .progress(let metrics):
                progressSnapshots.append(metrics)
            case .finished(let snapshot):
                finalSnapshot = snapshot
            case .warning:
                break
            }
        }

        let snapshot = try #require(finalSnapshot)
        let finalMetrics = try #require(progressSnapshots.last)
        let projectsNode = try #require(rootChildren(in: snapshot).first(where: { $0.name == "projects" }))
        let cacheNode = try #require(children(of: projectsNode, in: snapshot).first(where: { $0.name == "cache" }))

        #expect(cacheNode.isAutoSummarized)
        #expect(finalMetrics.enumeratedDirectoryCount == 3)
        #expect(finalMetrics.discoveredDirectoryCount == 3)
        #expect(finalMetrics.pendingDirectoryCount == 0)
        #expect(abs((finalMetrics.progressFraction) - (1)) <= 0.0001)
    }

    @Test
    func testDirectoryNotAutoSummarizedWhenFilesAreLarge() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        let projectsURL = rootURL.appending(path: "projects", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: projectsURL, withIntermediateDirectories: true)
        let cacheURL = projectsURL.appending(path: "cache", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: cacheURL, withIntermediateDirectories: true)

        for i in 0..<20 {
            let fileURL = cacheURL.appending(path: "file_\(i).dat")
            try Data(repeating: UInt8(i % 256), count: 100_000).write(to: fileURL)  // 100 KB each
        }

        var options = ScanOptions()
        options.autoSummarizeMinFileCount = 10
        options.autoSummarizeMaxAverageFileSize = 4_096  // 4 KB max average
        options.autoSummarizeMinDepthForSummarization = 2

        let snapshot = try await finishedSnapshot(
            target: ScanTarget(url: rootURL),
            options: options
        )

        let projectsNode = try #require(rootChildren(in: snapshot).first(where: { $0.name == "projects" }))
        let cacheNode = try #require(children(of: projectsNode, in: snapshot).first(where: { $0.name == "cache" }))
        #expect(!(cacheNode.isAutoSummarized), "Directory with large files should not be auto-summarized")
        #expect(containsChildren(cacheNode, in: snapshot))
        #expect(children(of: cacheNode, in: snapshot).count == 20)
    }

    @Test
    func testRejectedAutoSummaryKeepsEveryFile() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        let cacheURL = rootURL.appending(
            path: "projects/cache",
            directoryHint: .isDirectory
        )
        for index in 0..<12 {
            let shardURL = cacheURL.appending(path: "shard-\(index)", directoryHint: .isDirectory)
            try FileManager.default.createDirectory(at: shardURL, withIntermediateDirectories: true)
            try Data(repeating: UInt8(index), count: 8_192 + index)
                .write(to: shardURL.appending(path: "payload.bin"))
            try Data([0xFF]).write(to: shardURL.appending(path: "ignored.tmp"))
        }

        var options = ScanOptions()
        options.exclusionPatterns = ["*.tmp"]
        options.autoSummarizeMinFileCount = 10
        options.autoSummarizeMaxAverageFileSize = 256
        options.autoSummarizeMinDepthForSummarization = 2

        let enabledSnapshot = try await finishedSnapshot(
            target: ScanTarget(url: rootURL),
            options: options
        )
        #expect(enabledSnapshot.scanWarnings.isEmpty)
        for index in 0..<12 {
            let shardURL = cacheURL.appending(path: "shard-\(index)", directoryHint: .isDirectory)
            let files = enabledSnapshot.treeStore.children(of: shardURL.path)
            #expect(files.map(\.id) == [shardURL.appending(path: "payload.bin").path])
            #expect(files.first?.logicalSize == Int64(8_192 + index))
        }
    }

    @Test
    func testNodeDependencyLayoutNotAutoSummarizedWhenFilesAreLarge() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        let packageURL =
            rootURL
            .appending(path: "node_modules", directoryHint: .isDirectory)
            .appending(path: ".pnpm/large-payload@1.0.0/node_modules/large-payload", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: packageURL, withIntermediateDirectories: true)

        for index in 0..<20 {
            try Data(repeating: UInt8(index), count: 8_192)
                .write(to: packageURL.appending(path: "asset-\(index).dat"))
        }

        var options = ScanOptions(includeHiddenFiles: true)
        options.autoSummarizeMinFileCount = 20
        options.autoSummarizeMaxAverageFileSize = 256
        options.autoSummarizeMinDepthForSummarization = 2

        let snapshot = try await finishedSnapshot(
            target: ScanTarget(url: rootURL),
            options: options
        )

        let nodeModulesNode = try #require(rootChildren(in: snapshot).first(where: { $0.name == "node_modules" }))
        #expect(!(nodeModulesNode.isAutoSummarized))
        #expect(containsChildren(nodeModulesNode, in: snapshot))
    }

    @Test
    func testAutoSummarizedDirectoryExcludesHiddenFilesWhenHiddenFilesDisabled() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        let projectsURL = rootURL.appending(path: "projects", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: projectsURL, withIntermediateDirectories: true)
        let cacheURL = projectsURL.appending(path: "cache", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: cacheURL, withIntermediateDirectories: true)

        for i in 0..<12 {
            let fileURL = cacheURL.appending(path: "file_\(i).tmp")
            try Data(repeating: UInt8(i), count: 32).write(to: fileURL)
        }

        for i in 0..<3 {
            let hiddenFileURL = cacheURL.appending(path: ".hidden_\(i).tmp")
            try Data(repeating: 0x7F, count: 32).write(to: hiddenFileURL)
        }

        var options = ScanOptions(includeHiddenFiles: false)
        options.autoSummarizeMinFileCount = 10
        options.autoSummarizeMaxAverageFileSize = 256
        options.autoSummarizeMinDepthForSummarization = 2

        let snapshot = try await finishedSnapshot(
            target: ScanTarget(url: rootURL),
            options: options
        )

        let projectsNode = try #require(rootChildren(in: snapshot).first(where: { $0.name == "projects" }))
        let cacheNode = try #require(children(of: projectsNode, in: snapshot).first(where: { $0.name == "cache" }))
        #expect(cacheNode.isAutoSummarized)
        #expect(cacheNode.descendantFileCount == 12)
        #expect(cacheNode.logicalSize == 12 * 32)
    }
}

private func finishedSnapshot(
    target: ScanTarget,
    options: ScanOptions,
    engine: ScanEngine = ScanEngine()
) async throws -> ScanSnapshot {
    for try await event in engine.scan(target: target, options: options) {
        if case .finished(let snapshot) = event {
            return snapshot
        }
    }

    Issue.record("Expected scan to produce a final snapshot")
    throw CancellationError()
}

/// How a scan of only its folder sees the storage of a file.
private func storage(
    of url: URL
) async throws -> (allocatedSize: Int64, dataAllocatedSize: Int64, cloneIdentity: CloneIdentity?, mayShareDataBlocks: Bool) {
    let folder = ScanTarget(url: url.deletingLastPathComponent(), kind: .folder)
    let snapshot = try await finishedSnapshot(target: folder, options: ScanOptions(autoSummarizeDirectories: false))
    let node = try #require(rootChildren(in: snapshot).first { $0.name == url.lastPathComponent })
    return (node.unduplicatedAllocatedSize, node.dataAllocatedSize, node.cloneIdentity, node.mayShareDataBlocks)
}

private func rootChildren(in snapshot: ScanSnapshot) -> [FileNodeRecord] {
    snapshot.treeStore.children(of: snapshot.root.id)
}

private func children(of node: FileNodeRecord, in snapshot: ScanSnapshot) -> [FileNodeRecord] {
    snapshot.treeStore.children(of: node.id)
}

private func containsChildren(_ node: FileNodeRecord, in snapshot: ScanSnapshot) -> Bool {
    snapshot.treeStore.containsChildren(id: node.id)
}

private func cloneFile(at sourceURL: URL, to destinationURL: URL) throws {
    let result = sourceURL.withUnsafeFileSystemRepresentation { sourcePath in
        destinationURL.withUnsafeFileSystemRepresentation { destinationPath in
            guard let sourcePath, let destinationPath else {
                errno = EINVAL
                return Int32(-1)
            }
            return clonefile(sourcePath, destinationPath, 0)
        }
    }
    guard result == 0 else {
        let errorCode = errno
        if errorCode == ENOTSUP || errorCode == EXDEV {
            throw TestFixtureError("APFS file cloning is unavailable in the test environment")
        }
        throw NSError(domain: NSPOSIXErrorDomain, code: Int(errorCode))
    }
}
