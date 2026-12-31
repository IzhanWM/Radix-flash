import CryptoKit
import Foundation
import Testing
import os

@testable import RadixCore

struct ScanArchiveServiceTests {
    private let temporaryFiles = TemporaryTestFiles()

    @Test(arguments: ["/", "/Volumes/Test"])
    func testVolumeRemainderPreservesRealFilenamesThroughArchive(rootPath: String) async throws {
        let rootURL = URL(filePath: rootPath, directoryHint: .isDirectory)
        let names = ["#system-unattributed", "mine#system-unattributed"]
        let files = names.map { makeTestFileNode(id: rootURL.appending(path: $0).path, name: $0, size: 10) }
        let root = makeTestDirectoryNode(id: rootPath, name: "Volume", children: files)
        let target = ScanTarget(url: rootURL, kind: .volume)
        let scanned = FileTreeStore(root: root, childrenByID: [root.id: files])
        #expect(!VolumeCapacityAccounting.hasUnattributedRemainder(in: scanned))

        let used: Int64 = 128 * 1_024 * 1_024
        let tree = VolumeCapacityAccounting.reconciledStore(
            scanned, target: target, capacity: VolumeCapacitySnapshot(totalCapacity: used, availableCapacity: 0),
            hasActiveExclusions: true
        )
        let service = ScanArchiveService()
        let archiveURL = try makeTemporaryArchiveURL()
        _ = try await service.export(snapshot: makeTestSnapshot(target: target, root: tree.root, store: tree), to: archiveURL)
        let imported = try await service.importSnapshot(from: archiveURL).snapshot.treeStore
        for file in files {
            #expect(imported.node(id: file.id) == file)
        }
        #expect(imported.children(of: root.id).filter(\.isSynthetic).map(\.allocatedSize) == [used - 20])
        #expect(VolumeCapacityAccounting.hasActiveExclusions(in: imported))
    }

    @Test
    func testExportImportRoundTripsLogicalScopeWithNonDenseNodeIndices() async throws {
        let service = ScanArchiveService()
        let containingSnapshot = makeArchiveSnapshot()
        let target = ScanTarget(url: URL(filePath: "/archive/folder", directoryHint: .isDirectory))
        let snapshot = try #require(containingSnapshot.scoped(to: target))
        let archiveURL = try makeTemporaryArchiveURL()

        #expect(snapshot.treeStore.nodeCount < containingSnapshot.treeStore.nodeCount)
        #expect(snapshot.treeStore.rootID == target.id)
        #expect(snapshot.treeStore.node(id: containingSnapshot.treeStore.rootID) == nil)

        _ = try await service.export(
            snapshot: snapshot,
            to: archiveURL,
            options: ScanArchiveExportOptions(appVersion: "Tests")
        )
        let importedSnapshot = try await service.importSnapshot(from: archiveURL).snapshot

        #expect(importedSnapshot.target.id == target.id)
        #expect(importedSnapshot.treeStore.root == snapshot.treeStore.root)
        #expect(importedSnapshot.treeStore.nodeCount == snapshot.treeStore.nodeCount)
        #expect(importedSnapshot.treeStore.indexedNodeIDs() == snapshot.treeStore.indexedNodeIDs())
        #expect(importedSnapshot.treeStore.childIDsByID == snapshot.treeStore.childIDsByID)
        #expect(importedSnapshot.aggregateStats.totalAllocatedSize == snapshot.aggregateStats.totalAllocatedSize)
        #expect(importedSnapshot.scanWarnings.map(\.path) == snapshot.scanWarnings.map(\.path))
    }

    @Test
    func testExportImportRoundTripsSummarizedFolderFromLargeTree() async throws {
        let service = ScanArchiveService()
        let siblings = (0..<4_096).map { offset in
            makeTestFileNode(
                id: "/root/file-\(offset).bin",
                name: "file-\(offset).bin",
                size: 2
            )
        }
        let targetRoot = makeTestSummarizedDirectoryNode(
            id: "/root/Target",
            name: "Target",
            size: 1,
            descendantFileCount: 10
        )
        let root = makeTestDirectoryNode(
            id: "/root",
            name: "root",
            children: siblings + [targetRoot]
        )
        let containingSnapshot = makeTestSnapshot(
            root: root,
            store: FileTreeStore(root: root, childrenByID: [root.id: siblings + [targetRoot]])
        )
        let snapshot = try #require(containingSnapshot.scoped(to: ScanTarget(url: targetRoot.url)))
        let archiveURL = try makeTemporaryArchiveURL()

        _ = try await service.export(
            snapshot: snapshot,
            to: archiveURL,
            options: ScanArchiveExportOptions(appVersion: "Tests")
        )
        let importedSnapshot = try await service.importSnapshot(from: archiveURL).snapshot

        #expect(importedSnapshot.treeStore.root == targetRoot)
        #expect(importedSnapshot.treeStore.nodeCount == 1)
        #expect(importedSnapshot.aggregateStats.fileCount == 10)
    }


    @Test
    func testImportPreservesNodeOrderAcrossDecodeBatches() async throws {
        let service = ScanArchiveService()
        let snapshot = makeLargeArchiveSnapshot(childCount: 40_000)
        let archiveURL = try makeTemporaryArchiveURL()
        _ = try await service.export(
            snapshot: snapshot,
            to: archiveURL,
            options: ScanArchiveExportOptions(appVersion: "Tests")
        )

        let imported = try await service.importSnapshot(from: archiveURL)

        #expect(imported.snapshot.treeStore.nodeCount == snapshot.treeStore.nodeCount)
        #expect(imported.snapshot.treeStore.indexedNodeIDs() == snapshot.treeStore.indexedNodeIDs())
        #expect(
            imported.snapshot.treeStore.children(of: snapshot.root.id).map(\.id)
                == snapshot.treeStore.children(of: snapshot.root.id).map(\.id))
        #expect(imported.snapshot.aggregateStats.fileCount == 40_000)
    }

    @Test
    func testImportRejectsScanOptionsFingerprintMismatch() async throws {
        let service = ScanArchiveService()
        let archiveURL = try makeTemporaryArchiveURL()
        _ = try await service.export(
            snapshot: makeArchiveSnapshot(),
            to: archiveURL,
            options: ScanArchiveExportOptions(appVersion: "Tests")
        )

        let manifestURL = archiveURL.appending(path: "manifest.json", directoryHint: .notDirectory)
        try rewriteJSONObject(at: manifestURL) { object in
            var snapshot = object["snapshot"] as? [String: Any] ?? [:]
            var scanOptions = snapshot["scanOptions"] as? [String: Any] ?? [:]
            scanOptions["includeHiddenFiles"] = false
            snapshot["scanOptions"] = scanOptions
            object["snapshot"] = snapshot
        }

        do {
            _ = try await service.importSnapshot(from: archiveURL)
            Issue.record("Import should reject mismatched scan options.")
        } catch ScanArchiveError.integrity(let detail) {
            #expect(detail.contains("scan options"))
        }
    }

    @Test
    func testPreviewReadsManifestAndStatsMetadata() async throws {
        let service = ScanArchiveService()
        let snapshot = makeArchiveSnapshot()
        let archiveURL = try makeTemporaryArchiveURL()

        _ = try await service.export(
            snapshot: snapshot,
            to: archiveURL,
            options: ScanArchiveExportOptions(appVersion: "Tests")
        )
        let expectedArchiveSize = try FileManager.default
            .subpathsOfDirectory(atPath: archiveURL.path)
            .reduce(into: Int64(0)) { totalSize, relativePath in
                let fileURL = archiveURL.appending(path: relativePath)
                let values = try fileURL.resourceValues(
                    forKeys: [.isRegularFileKey, .fileSizeKey]
                )
                if values.isRegularFile == true {
                    totalSize += Int64(values.fileSize ?? 0)
                }
            }

        let preview = try await service.previewSnapshot(from: archiveURL)

        #expect(preview.archiveURL == archiveURL)
        #expect(preview.archiveSize == expectedArchiveSize)
        #expect(preview.appVersion == "Tests")
        #expect(preview.target.path == snapshot.target.url.path)
        #expect(preview.target.displayName == snapshot.target.displayName)
        #expect(preview.startedAt == snapshot.startedAt)
        #expect(preview.finishedAt == snapshot.finishedAt)
        #expect(preview.nodeCount == snapshot.treeStore.nodeCount)
        #expect(preview.warningCount == snapshot.scanWarnings.count)
        #expect(preview.totalAllocatedSize == snapshot.aggregateStats.totalAllocatedSize)
        #expect(preview.totalLogicalSize == snapshot.aggregateStats.totalLogicalSize)
        #expect(preview.fileCount == snapshot.aggregateStats.fileCount)
        #expect(preview.directoryCount == snapshot.aggregateStats.directoryCount)
        #expect(preview.scanOptions == snapshot.scanOptions)
    }

    @Test
    func testPreviewRejectsOversizedManifestBeforeDecoding() async throws {
        let service = ScanArchiveService()
        let archiveURL = try makeTemporaryArchiveURL()
        _ = try await service.export(
            snapshot: makeArchiveSnapshot(),
            to: archiveURL,
            options: ScanArchiveExportOptions()
        )
        let manifestURL = archiveURL.appending(path: "manifest.json", directoryHint: .notDirectory)
        try Data(repeating: 0x20, count: (1 * 1_024 * 1_024) + 1).write(
            to: manifestURL,
            options: [.atomic]
        )

        do {
            _ = try await service.previewSnapshot(from: archiveURL)
            Issue.record("Preview should reject an oversized manifest.")
        } catch ScanArchiveError.manifest(let detail) {
            #expect(detail.contains("supported size"))
        }
    }

    @Test
    func testImportHandlesUntrustedHugeManifestNodeCountWithoutPreallocatingIt() async throws {
        let service = ScanArchiveService()
        let archiveURL = try makeTemporaryArchiveURL()
        _ = try await service.export(
            snapshot: makeArchiveSnapshot(),
            to: archiveURL,
            options: ScanArchiveExportOptions()
        )
        let manifestURL = archiveURL.appending(path: "manifest.json", directoryHint: .notDirectory)
        try rewriteJSONObject(at: manifestURL) { object in
            var snapshot = object["snapshot"] as? [String: Any] ?? [:]
            snapshot["nodeCount"] = Int.max
            object["snapshot"] = snapshot
        }

        do {
            _ = try await service.importSnapshot(from: archiveURL)
            Issue.record("Import should reject a manifest node count that does not match its payload.")
        } catch ScanArchiveError.nodes(let detail) {
            #expect(detail.contains("manifest expected"))
        }
    }

    @Test
    func testConcurrentKeepBothExportsPreserveEveryArchive() async throws {
        let destination = try makeTemporaryArchiveURL()
        let snapshot = makeArchiveSnapshot()
        let exportCount = 16
        try await withThrowingDiscardingTaskGroup { group in
            for _ in 0..<exportCount {
                group.addTask {
                    _ = try await ScanArchiveService().export(
                        snapshot: snapshot, to: destination, options: .init(keepBoth: true)
                    )
                }
            }
        }
        let entries = try FileManager.default.contentsOfDirectory(
            at: destination.deletingLastPathComponent(), includingPropertiesForKeys: nil
        )
        #expect(entries.count == exportCount)
        #expect(entries.allSatisfy { $0.pathExtension == ScanArchiveService.fileExtension })
    }

    @Test
    func testExportReplacesExistingArchiveAfterSuccessfulWrite() async throws {
        let service = ScanArchiveService()
        let archiveURL = try makeTemporaryArchiveURL()
        _ = try await service.export(
            snapshot: makeArchiveSnapshot(),
            to: archiveURL,
            options: ScanArchiveExportOptions(appVersion: "Old")
        )
        let oldOnlyURL = archiveURL.appending(path: "old-only.txt", directoryHint: .notDirectory)
        try Data("old".utf8).write(to: oldOnlyURL)

        let replacementSnapshot = makeLargeArchiveSnapshot(childCount: 3)
        _ = try await service.export(
            snapshot: replacementSnapshot,
            to: archiveURL,
            options: ScanArchiveExportOptions(appVersion: "New")
        )

        #expect(!(FileManager.default.fileExists(atPath: oldOnlyURL.path)))
        let preview = try await service.previewSnapshot(from: archiveURL)
        #expect(preview.appVersion == "New")
        #expect(preview.nodeCount == replacementSnapshot.treeStore.nodeCount)
        let importedSnapshot = try await service.importSnapshot(from: archiveURL).snapshot
        #expect(importedSnapshot.treeStore.nodeCount == replacementSnapshot.treeStore.nodeCount)
    }

    @Test
    func testExportRejectsWrongArchiveExtension() async throws {
        let service = ScanArchiveService()
        let archiveURL = try makeTemporaryArchiveURL()
        let wrongExtensionURL = archiveURL.deletingPathExtension().appendingPathExtension("foo")

        do {
            _ = try await service.export(
                snapshot: makeArchiveSnapshot(),
                to: wrongExtensionURL,
                options: ScanArchiveExportOptions()
            )
            Issue.record("Export should reject destinations without the .radixscan extension.")
        } catch ScanArchiveError.invalidArchivePackage(let detail) {
            #expect(detail.contains(".radixscan"))
        }

        #expect(!(FileManager.default.fileExists(atPath: wrongExtensionURL.path)))
    }

    @Test
    func testImportRejectsWrongArchiveExtension() async throws {
        let service = ScanArchiveService()
        let archiveURL = try makeTemporaryArchiveURL()
        _ = try await service.export(
            snapshot: makeArchiveSnapshot(), to: archiveURL, options: ScanArchiveExportOptions())
        let wrongExtensionURL = archiveURL.deletingPathExtension().appendingPathExtension("foo")
        try FileManager.default.moveItem(at: archiveURL, to: wrongExtensionURL)

        do {
            _ = try await service.previewSnapshot(from: wrongExtensionURL)
            Issue.record("Preview should reject packages without the .radixscan extension.")
        } catch ScanArchiveError.invalidArchivePackage(let detail) {
            #expect(detail.contains(".radixscan"))
        }

        do {
            _ = try await service.importSnapshot(from: wrongExtensionURL)
            Issue.record("Import should reject packages without the .radixscan extension.")
        } catch ScanArchiveError.invalidArchivePackage(let detail) {
            #expect(detail.contains(".radixscan"))
        }
    }

    @Test
    func testImportRejectsEmptyArchivePackage() async throws {
        let service = ScanArchiveService()
        let archiveURL = try makeTemporaryArchiveURL()
        try FileManager.default.createDirectory(at: archiveURL, withIntermediateDirectories: false)

        do {
            _ = try await service.previewSnapshot(from: archiveURL)
            Issue.record("Preview should reject empty archive packages.")
        } catch ScanArchiveError.manifest(let detail) {
            #expect(!(detail.isEmpty))
        }

        do {
            _ = try await service.importSnapshot(from: archiveURL)
            Issue.record("Import should reject empty archive packages.")
        } catch ScanArchiveError.manifest(let detail) {
            #expect(!(detail.isEmpty))
        }
    }

    @Test
    func testCancelledExportKeepsExistingArchiveAndRemovesTemporaryPackage() async throws {
        let service = ScanArchiveService()
        let archiveURL = try makeTemporaryArchiveURL()
        let originalSnapshot = makeArchiveSnapshot()
        _ = try await service.export(
            snapshot: originalSnapshot,
            to: archiveURL,
            options: ScanArchiveExportOptions(appVersion: "Original")
        )

        let reportedMessage = OSAllocatedUnfairLock<String?>(initialState: nil)
        let cancellation = TestTaskCancellation()
        let progressReporter = ScanArchiveProgressReporter { progress in
            guard progress.phase == .writingNodes else { return }
            reportedMessage.withLock { $0 = progress.message }
            cancellation.cancel()
        }
        defer { progressReporter.finish() }
        let replacementSnapshot = makeLargeArchiveSnapshot(childCount: 20_000)
        let exportTask = cancellation.start {
            try await service.export(
                snapshot: replacementSnapshot,
                to: archiveURL,
                options: ScanArchiveExportOptions(
                    appVersion: "Cancelled",
                    progressReporter: progressReporter
                )
            )
        }

        await #expect(throws: CancellationError.self) {
            try await exportTask.value
        }
        #expect(reportedMessage.withLock { $0 } == String(localized: "Writing node records"))

        let preview = try await service.previewSnapshot(from: archiveURL)
        #expect(preview.appVersion == "Original")
        #expect(preview.nodeCount == originalSnapshot.treeStore.nodeCount)
        #expect(try temporaryArchiveSiblings(for: archiveURL).isEmpty)
    }

    @Test
    func testCancelledImportStopsBeforePublishingSnapshot() async throws {
        let service = ScanArchiveService()
        let archiveURL = try makeTemporaryArchiveURL()
        _ = try await service.export(
            snapshot: makeArchiveSnapshot(),
            to: archiveURL,
            options: ScanArchiveExportOptions()
        )

        let cancellation = TestTaskCancellation()
        let progressReporter = ScanArchiveProgressReporter { progress in
            if progress.phase == .readingNodes { cancellation.cancel() }
        }
        defer { progressReporter.finish() }
        let importTask = cancellation.start {
            try await service.importSnapshot(from: archiveURL, progressReporter: progressReporter)
        }
        defer { importTask.cancel() }

        do {
            _ = try await importTask.value
            Issue.record("Cancelled import should not publish a snapshot.")
        } catch is CancellationError {
        }
    }

    @Test
    func testPreviewAndImportRejectSectionSymlinkEscapingArchive() async throws {
        let service = ScanArchiveService()
        let archiveURL = try makeTemporaryArchiveURL()
        _ = try await service.export(
            snapshot: makeArchiveSnapshot(),
            to: archiveURL,
            options: ScanArchiveExportOptions()
        )

        let statsURL = archiveURL.appending(path: "stats.json", directoryHint: .notDirectory)
        let externalStatsURL = archiveURL.deletingLastPathComponent()
            .appending(path: "external-stats.json", directoryHint: .notDirectory)
        try FileManager.default.moveItem(at: statsURL, to: externalStatsURL)
        try FileManager.default.createSymbolicLink(at: statsURL, withDestinationURL: externalStatsURL)

        do {
            _ = try await service.previewSnapshot(from: archiveURL)
            Issue.record("Preview should reject section symlinks that escape the archive.")
        } catch ScanArchiveError.manifest(let detail) {
            #expect(detail.contains("stats"))
        }

        do {
            _ = try await service.importSnapshot(from: archiveURL)
            Issue.record("Import should reject section symlinks that escape the archive.")
        } catch ScanArchiveError.manifest(let detail) {
            #expect(detail.contains("stats"))
        }
    }

    @Test
    func testImportRejectsTargetRootPathMismatch() async throws {
        let service = ScanArchiveService()
        let archiveURL = try makeTemporaryArchiveURL()
        _ = try await service.export(
            snapshot: makeArchiveSnapshot(), to: archiveURL, options: ScanArchiveExportOptions())

        let manifestURL = archiveURL.appending(path: "manifest.json", directoryHint: .notDirectory)
        try rewriteJSONObject(at: manifestURL) { object in
            var snapshot = object["snapshot"] as? [String: Any] ?? [:]
            var target = snapshot["target"] as? [String: Any] ?? [:]
            target["path"] = "/other"
            snapshot["target"] = target
            object["snapshot"] = snapshot
        }

        do {
            _ = try await service.importSnapshot(from: archiveURL)
            Issue.record("Import should reject target/root mismatches.")
        } catch ScanArchiveError.manifest(let detail) {
            #expect(detail.contains("root"))
        }
    }

    @Test
    func testImportRejectsRelativeChildOfSyntheticParentOutsideTarget() async throws {
        let child = makeTestFileNode(
            id: "/tmp/archive-synthetic/child.bin",
            name: "child.bin",
            size: 1
        )
        let syntheticParent = FileNodeRecord(
            id: "/archive#synthetic-directory",
            url: URL(filePath: "/tmp/archive-synthetic", directoryHint: .isDirectory),
            name: "Synthetic Directory",
            isDirectory: true,
            isSymbolicLink: false,
            allocatedSize: 1,
            logicalSize: 1,
            descendantFileCount: 1,
            lastModified: nil,
            isPackage: false,
            isAccessible: true,
            isSelfAccessible: true,
            isSynthetic: true,
            isAutoSummarized: false
        )
        let root = makeTestDirectoryNode(id: "/archive", name: "archive", children: [syntheticParent])
        let store = FileTreeStore(
            root: root,
            childrenByID: [
                root.id: [syntheticParent],
                syntheticParent.id: [child],
            ])
        let archiveURL = try makeTemporaryArchiveURL()
        let service = ScanArchiveService()
        _ = try await service.export(
            snapshot: makeTestSnapshot(root: root, store: store),
            to: archiveURL,
            options: ScanArchiveExportOptions()
        )

        do {
            _ = try await service.importSnapshot(from: archiveURL)
            Issue.record("Import should reject relative children outside the target.")
        } catch ScanArchiveError.topology(let detail) {
            #expect(detail.contains("outside target"))
        }
    }

    @Test(arguments: [2, 99])
    func testPreviewAndImportRejectUnsupportedVersions(version: Int) async throws {
        let service = ScanArchiveService()
        let archiveURL = try makeTemporaryArchiveURL()
        _ = try await service.export(
            snapshot: makeArchiveSnapshot(), to: archiveURL, options: ScanArchiveExportOptions())
        let manifestURL = archiveURL.appending(path: "manifest.json", directoryHint: .notDirectory)
        try rewriteJSONObject(at: manifestURL) { $0["formatVersion"] = version }

        await #expect(throws: ScanArchiveError.unsupportedVersion(version)) {
            try await service.previewSnapshot(from: archiveURL)
        }
        await #expect(throws: ScanArchiveError.unsupportedVersion(version)) {
            try await service.importSnapshot(from: archiveURL)
        }
    }

    @Test
    func testImportRejectsMinimalFutureVersionManifest() async throws {
        let service = ScanArchiveService()
        let archiveURL = try makeTemporaryArchiveURL()
        try FileManager.default.createDirectory(at: archiveURL, withIntermediateDirectories: false)
        let manifestData = Data(
            """
            {
              "format": "\(ScanArchiveService.formatIdentifier)",
              "formatVersion": 99
            }
            """.utf8)
        try manifestData.write(
            to: archiveURL.appending(path: "manifest.json", directoryHint: .notDirectory),
            options: [.atomic]
        )

        do {
            _ = try await service.previewSnapshot(from: archiveURL)
            Issue.record("Preview should reject future versions before decoding the archive body.")
        } catch ScanArchiveError.unsupportedVersion(let version) {
            #expect(version == 99)
        }

        do {
            _ = try await service.importSnapshot(from: archiveURL)
            Issue.record("Import should reject future versions before decoding the archive body.")
        } catch ScanArchiveError.unsupportedVersion(let version) {
            #expect(version == 99)
        }
    }

    @Test
    func testDeepTopologyImportDoesNotOverflowStack() async throws {
        let service = ScanArchiveService()
        let depth = 12_000
        let snapshot = makeDeepArchiveSnapshot(depth: depth)
        let archiveURL = try makeTemporaryArchiveURL()

        _ = try await service.export(snapshot: snapshot, to: archiveURL, options: ScanArchiveExportOptions())
        let importedSnapshot = try await service.importSnapshot(from: archiveURL).snapshot

        #expect(importedSnapshot.treeStore.nodeCount == snapshot.treeStore.nodeCount)
        #expect(importedSnapshot.treeStore.childIDsByID == snapshot.treeStore.childIDsByID)
        #expect(importedSnapshot.aggregateStats.fileCount == 1)
        #expect(importedSnapshot.treeStore.path(to: makeDeepArchiveNodeID(depth)).count == depth + 1)
    }

    @Test
    func testExportImportRoundTripsSnapshotGraphAndTrustContext() async throws {
        let service = ScanArchiveService()
        let snapshot = makeArchiveSnapshot()
        let archiveURL = try makeTemporaryArchiveURL()

        let exportResult = try await service.export(
            snapshot: snapshot,
            to: archiveURL,
            options: ScanArchiveExportOptions(appVersion: "Tests")
        )
        let importResult = try await service.importSnapshot(from: archiveURL)
        let importedSnapshot = importResult.snapshot

        #expect(exportResult.archiveURL == archiveURL)
        #expect(importedSnapshot.id == snapshot.id)
        #expect(importedSnapshot.target.displayName == snapshot.target.displayName)
        #expect(importedSnapshot.treeStore.nodeCount == snapshot.treeStore.nodeCount)
        #expect(importedSnapshot.treeStore.childIDsByID == snapshot.treeStore.childIDsByID)
        #expect(importedSnapshot.aggregateStats.totalAllocatedSize == snapshot.aggregateStats.totalAllocatedSize)
        #expect(importedSnapshot.scanWarnings.map(\.path) == snapshot.scanWarnings.map(\.path))
        #expect(importedSnapshot.scanOptions == snapshot.scanOptions)
        #expect(importedSnapshot.volumeCapacity == snapshot.volumeCapacity)
        #expect(importResult.manifest.snapshot.scanOptions == snapshot.scanOptions)

        guard case .imported(let context) = importedSnapshot.source else {
            Issue.record("Imported snapshot source missing.")
            return
        }
        #expect(context.sourceURL == archiveURL)
        #expect(context.pathMode == .absolute)
        #expect(context.liveActionCapability == .pathValidation)

        let hardLinkedNode = try #require(importedSnapshot.treeStore.node(id: "/archive/folder/hard-link-a.bin"))
        #expect(hardLinkedNode.unduplicatedAllocatedSize == 40)
        #expect(hardLinkedNode.fileIdentity == FileIdentity(device: 10, inode: 20))
        #expect(hardLinkedNode.linkCount == 2)
        #expect(hardLinkedNode.lastModified == Date(timeIntervalSince1970: 100))

        let resourceNode = try #require(importedSnapshot.treeStore.node(id: "/archive/folder/résource-文件-🙂.bin"))
        #expect(resourceNode.fileIdentity == FileIdentity(resourceIdentifier: Data([1, 2, 3, 4])))
        #expect(resourceNode.cloneIdentity == CloneIdentity(device: 10, cloneID: 30))
        #expect(resourceNode.mayShareDataBlocks)
        #expect(resourceNode.dataAllocatedSize == 64)
        #expect(resourceNode.lastModified == Date(timeIntervalSince1970: 200))

        let summarizedNode = try #require(importedSnapshot.treeStore.node(id: "/archive/folder/tiny-cache"))
        #expect(summarizedNode.isAutoSummarized)
        #expect(summarizedNode.descendantFileCount == 400)

        let availability = FileNodeActionAvailability(
            node: hardLinkedNode,
            activeTarget: importedSnapshot.target,
            snapshotSource: importedSnapshot.source
        )
        #expect(availability.canOpen)
        #expect(availability.canCopyPath)
        #expect(!(availability.canMoveToTrash))
    }

    @Test
    func testWarningCoverageRoundTripsThroughArchive() async throws {
        let file = makeTestFileNode(id: "/scan/file", name: "file", size: 10)
        let root = makeTestDirectoryNode(id: "/scan", name: "scan", children: [file])
        let snapshot = makeTestSnapshot(
            root: root,
            store: FileTreeStore(root: root, childrenByID: [root.id: [file]]),
            warnings: [
                ScanWarningFactory.makeAllocationOverlapWarning(for: root.url, overlappingBytes: 4_096),
                ScanWarning(path: "/scan/blocked", message: "Permission denied", category: .permissionDenied),
            ]
        )

        let archiveURL = try makeTemporaryArchiveURL()
        _ = try await ScanArchiveService().export(snapshot: snapshot, to: archiveURL)
        let imported = try await ScanArchiveService().importSnapshot(from: archiveURL).snapshot

        #expect(imported.scanWarnings.map(\.path) == ["/scan", "/scan/blocked"])
        #expect(imported.scanWarnings.map(\.affectsCoverage) == [false, true])
    }

    private func makeTemporaryArchiveURL() throws -> URL {
        let directoryURL = FileManager.default.temporaryDirectory
            .appending(path: UUID().uuidString, directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: directoryURL, withIntermediateDirectories: true)
        temporaryFiles.track(directoryURL)
        return directoryURL.appending(path: "Export.radixscan", directoryHint: .isDirectory)
    }

    private func temporaryArchiveSiblings(for archiveURL: URL) throws -> [URL] {
        let parentURL = archiveURL.deletingLastPathComponent()
        let tempPrefix = ".\(archiveURL.lastPathComponent)."
        return try FileManager.default.contentsOfDirectory(
            at: parentURL,
            includingPropertiesForKeys: nil
        )
        .filter { url in
            url.lastPathComponent.hasPrefix(tempPrefix) && url.lastPathComponent.hasSuffix(".tmp")
        }
    }

    private func makeArchiveSnapshot() -> ScanSnapshot {
        let hardLinkedFile = FileNodeRecord(
            id: "/archive/folder/hard-link-a.bin",
            url: URL(filePath: "/archive/folder/hard-link-a.bin"),
            name: "hard-link-a.bin",
            isDirectory: false,
            isSymbolicLink: false,
            allocatedSize: 100,
            unduplicatedAllocatedSize: 40,
            logicalSize: 120,
            descendantFileCount: 1,
            lastModified: Date(timeIntervalSince1970: 100),
            fileIdentity: FileIdentity(device: 10, inode: 20),
            linkCount: 2,
            isPackage: false,
            isAccessible: true,
            isSelfAccessible: true,
            isSynthetic: false,
            isAutoSummarized: false
        )
        let resourceFile = FileNodeRecord(
            id: "/archive/folder/résource-文件-🙂.bin",
            url: URL(filePath: "/archive/folder/résource-文件-🙂.bin"),
            name: "résource-文件-🙂.bin",
            isDirectory: false,
            isSymbolicLink: false,
            allocatedSize: 80,
            dataAllocatedSize: 64,
            logicalSize: 80,
            descendantFileCount: 1,
            lastModified: Date(timeIntervalSince1970: 200),
            fileIdentity: FileIdentity(resourceIdentifier: Data([1, 2, 3, 4])),
            linkCount: 1,
            cloneIdentity: CloneIdentity(device: 10, cloneID: 30),
            mayShareDataBlocks: true,
            isPackage: false,
            isAccessible: true,
            isSelfAccessible: true,
            isSynthetic: false,
            isAutoSummarized: false
        )
        let inaccessibleFile = FileNodeRecord(
            id: "/archive/folder/private.txt",
            url: URL(filePath: "/archive/folder/private.txt"),
            name: "private.txt",
            isDirectory: false,
            isSymbolicLink: false,
            allocatedSize: 50,
            logicalSize: 50,
            descendantFileCount: 1,
            lastModified: nil,
            isPackage: false,
            isAccessible: false,
            isSelfAccessible: false,
            isSynthetic: false,
            isAutoSummarized: false
        )
        let summarizedDirectory = FileNodeRecord(
            id: "/archive/folder/tiny-cache",
            url: URL(filePath: "/archive/folder/tiny-cache", directoryHint: .isDirectory),
            name: "tiny-cache",
            isDirectory: true,
            isSymbolicLink: false,
            allocatedSize: 30,
            logicalSize: 35,
            descendantFileCount: 400,
            lastModified: nil,
            isPackage: false,
            isAccessible: true,
            isSelfAccessible: true,
            isSynthetic: false,
            isAutoSummarized: true
        )
        let folder = FileNodeRecord.directory(
            id: "/archive/folder",
            url: URL(filePath: "/archive/folder", directoryHint: .isDirectory),
            name: "folder",
            children: [hardLinkedFile, resourceFile, inaccessibleFile, summarizedDirectory],
            lastModified: nil,
            isPackage: false,
            isAccessible: true
        )
        let syntheticNode = FileNodeRecord(
            id: "/archive#system-unattributed",
            url: URL(filePath: "/archive", directoryHint: .isDirectory),
            name: "System & Unattributed",
            isDirectory: false,
            isSymbolicLink: false,
            allocatedSize: 10,
            logicalSize: 10,
            descendantFileCount: 0,
            lastModified: nil,
            isPackage: false,
            isAccessible: true,
            isSelfAccessible: true,
            isSynthetic: true,
            isAutoSummarized: false
        )
        let root = FileNodeRecord.directory(
            id: "/archive",
            url: URL(filePath: "/archive", directoryHint: .isDirectory),
            name: "Archive",
            children: [folder, syntheticNode],
            lastModified: nil,
            isPackage: false,
            isAccessible: true
        )
        let store = FileTreeStore(
            root: root,
            childrenByID: [
                root.id: [folder, syntheticNode],
                folder.id: [hardLinkedFile, resourceFile, inaccessibleFile, summarizedDirectory],
            ])

        var scanOptions = ScanOptions()
        scanOptions.includeHiddenFiles = true
        scanOptions.treatPackagesAsDirectories = true
        scanOptions.exclusionPatterns = ["*.tmp"]

        return ScanSnapshot(
            id: UUID(uuidString: "11111111-2222-3333-4444-555555555555")!,
            target: ScanTarget(
                id: root.id,
                url: root.url,
                displayName: "Archive",
                kind: .folder
            ),
            treeStore: store,
            startedAt: Date(timeIntervalSince1970: 10),
            finishedAt: Date(timeIntervalSince1970: 20),
            scanWarnings: [
                ScanWarning(
                    path: inaccessibleFile.id,
                    message: "Permission denied",
                    category: .permissionDenied
                )
            ],
            isComplete: true,
            scanOptions: scanOptions,
            volumeCapacity: VolumeCapacitySnapshot(totalCapacity: 1_000, availableCapacity: 400, availableCapacityForImportantUsage: 500)
        )
    }

    private func makeLargeArchiveSnapshot(childCount: Int) -> ScanSnapshot {
        let children = (0..<childCount).map { index in
            makeTestFileNode(
                id: "/large/file-\(String(format: "%04d", index)).txt",
                name: "file-\(String(format: "%04d", index)).txt",
                size: Int64(childCount - index)
            )
        }
        let root = makeTestDirectoryNode(id: "/large", name: "large", children: children)
        let store = FileTreeStore(root: root, childrenByID: [root.id: children])
        return makeTestSnapshot(root: root, store: store)
    }

    private func makeDeepArchiveSnapshot(depth: Int) -> ScanSnapshot {
        precondition(depth > 0)

        let rootID = "/deep"
        var nodesByID: [String: FileNodeRecord] = [
            rootID: makeDeepArchiveDirectoryNode(id: rootID, name: "deep")
        ]
        var childIDsByID: [String: [String]] = [:]
        var parentID = rootID

        for index in 1...depth {
            let nodeID = makeDeepArchiveNodeID(index)
            let nodeName = "node-\(String(format: "%05d", index))"
            let node =
                index == depth
                ? makeTestFileNode(id: nodeID, name: nodeName, size: 64)
                : makeDeepArchiveDirectoryNode(id: nodeID, name: nodeName)

            nodesByID[nodeID] = node
            childIDsByID[parentID] = [nodeID]
            parentID = nodeID
        }

        let store = FileTreeStore(
            rootID: rootID,
            nodesByID: nodesByID,
            childIDsByID: childIDsByID
        )
        return makeTestSnapshot(root: store.root, store: store)
    }

    private func makeDeepArchiveDirectoryNode(id: String, name: String) -> FileNodeRecord {
        FileNodeRecord(
            id: id,
            url: URL(filePath: id, directoryHint: .isDirectory),
            name: name,
            isDirectory: true,
            isSymbolicLink: false,
            allocatedSize: 0,
            logicalSize: 0,
            descendantFileCount: 0,
            lastModified: nil,
            isPackage: false,
            isAccessible: true,
            isSelfAccessible: true,
            isSynthetic: false,
            isAutoSummarized: false
        )
    }

    private func makeDeepArchiveNodeID(_ index: Int) -> String {
        "/deep/node-\(String(format: "%05d", index))"
    }

    private func rewriteJSONObject(at url: URL, mutate: (inout [String: Any]) -> Void) throws {
        let data = try Data(contentsOf: url)
        var object = try #require(JSONSerialization.jsonObject(with: data) as? [String: Any])
        mutate(&object)
        let rewrittenData = try JSONSerialization.data(withJSONObject: object, options: [.prettyPrinted, .sortedKeys])
        try rewrittenData.write(to: url, options: [.atomic])
    }
}

