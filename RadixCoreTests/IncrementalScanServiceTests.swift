import CoreServices
import Darwin
import Foundation
import Testing

@testable import RadixCore

struct IncrementalScanServiceTests {

    @Test
    func testLiveScanCapturesCheckpointForLocalDirectory() async throws {
        let rootURL = try makeIncrementalTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        let service = await AppDependencies.live.scanService
        let result = try await incrementalScanResult(from: service.scan(
            target: ScanTarget(url: rootURL), options: ScanOptions()
        ))
        #expect(result.executionModes == [.full])
        let checkpoint = try #require(result.snapshot.incrementalCheckpoint)

        #expect(checkpoint.eventID > 0)
        #expect(!(checkpoint.volumeUUID.isEmpty))
    }

    @Test(.timeLimit(.minutes(1)))
    func testDarwinHistoryProviderIncludesFileCreatedAfterCheckpoint() async throws {
        let rootURL = try makeIncrementalFSEventDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }
        let provider = DarwinFileSystemEventHistoryProvider()
        let since = try provider.currentCheckpoint(for: rootURL)
        let createdURL = rootURL.appending(path: "created.dat")

        try Data([0x1]).write(to: createdURL)
        let history = try await incrementalHistoryContaining(
            [createdURL.path],
            provider: provider,
            rootURL: rootURL,
            since: since
        )

        #expect(history.events.contains { event in
            event.path == createdURL.path
                && event.flags.contains(.itemCreated)
                && event.flags.contains(.itemIsFile)
        })
    }

    @Test(.timeLimit(.minutes(1)), arguments: ["/tmp", "/private/tmp", "/System/Volumes/Data/private/tmp", "symlink"])
    func testDarwinHistoryProviderPreservesRenameEndpointsInTemporaryAlias(parentPath: String) async throws {
        let fixture = URL(filePath: "/tmp/radix-history-\(UUID().uuidString)", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: fixture, withIntermediateDirectories: false)
        defer { try? FileManager.default.removeItem(at: fixture) }
        let rootURL: URL
        if parentPath == "symlink" {
            let physical = fixture.appending(path: "physical", directoryHint: .isDirectory)
            try FileManager.default.createDirectory(at: physical, withIntermediateDirectories: false)
            rootURL = fixture.appending(path: "alias", directoryHint: .isDirectory)
            try FileManager.default.createSymbolicLink(at: rootURL, withDestinationURL: physical)
        } else {
            rootURL = URL(filePath: parentPath, directoryHint: .isDirectory).appending(path: fixture.lastPathComponent)
        }
        let source = rootURL.appending(path: "before.dat")
        let destination = rootURL.appending(path: "after.dat")
        try Data([1]).write(to: source)
        let provider = DarwinFileSystemEventHistoryProvider()
        try await Task.sleep(for: .seconds(1))
        let since = try provider.currentCheckpoint(for: rootURL)
        try FileManager.default.moveItem(at: source, to: destination)
        let history = try await incrementalHistoryContaining(
            [source.path, destination.path],
            provider: provider,
            rootURL: rootURL,
            since: since
        )

        #expect(history.events.contains { $0.path == source.path && $0.flags.contains(.itemRenamed) })
        #expect(history.events.contains { $0.path == destination.path && $0.flags.contains(.itemRenamed) })
    }

    @Test(.timeLimit(.minutes(1)))
    func testTemporaryAliasRescanReflectsFileGrowth() async throws {
        let rootURL = URL(filePath: "/tmp/radix-rescan-\(UUID().uuidString)", directoryHint: .isDirectory)
        let changedURL = rootURL.appending(path: "Changed", directoryHint: .isDirectory)
        let unchangedURL = rootURL.appending(path: "Untouched", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: changedURL, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: unchangedURL, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: rootURL) }
        let payloadURL = changedURL.appending(path: "payload.bin")
        try Data(repeating: 1, count: 8_192).write(to: payloadURL)
        try Data(repeating: 2, count: 4_096).write(to: unchangedURL.appending(path: "kept.bin"))
        try await Task.sleep(for: .seconds(1))
        let target = ScanTarget(url: rootURL)
        let options = ScanOptions()
        let provider = DarwinFileSystemEventHistoryProvider()
        let service = IncrementalScanService(eventHistoryProvider: provider)
        let baseline = try await finishedIncrementalSnapshot(from: service.scan(target: target, options: options))
        #expect(baseline.aggregateStats.totalLogicalSize == 12_288)
        let since = try #require(baseline.incrementalCheckpoint)
        try Data(repeating: 3, count: 16_384).write(to: payloadURL)
        _ = try await incrementalHistoryContaining(
            [payloadURL.path],
            provider: provider,
            rootURL: target.url,
            since: since
        )
        let result = try await incrementalScanResult(from: service.rescan(target: target, options: options, from: baseline))
        let fresh = try await finishedIncrementalSnapshot(from: ScanEngine().scan(target: target, options: options))

        #expect(!result.executionModes.contains(.incrementalNoChanges))
        #expect(result.snapshot.aggregateStats.totalLogicalSize == 20_480)
        #expect(result.snapshot.treeStore.node(id: payloadURL.path)?.logicalSize == 16_384)
        try assertEquivalent(result.snapshot, fresh)
    }

    @Test(arguments: [FileSystemEventFlags.itemRenamed, .itemCreated])
    func testSubtreeRescanKeepsPathsBelowPrivate(flags: FileSystemEventFlags) async throws {
        let rootURL = URL(filePath: "/private/tmp/radix-private-\(UUID().uuidString)", directoryHint: .isDirectory)
        let folderURL = rootURL.appending(path: "folder", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: folderURL, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: rootURL) }
        try Data([1]).write(to: folderURL.appending(path: "kept.dat"))
        let target = ScanTarget(id: rootURL.path, url: rootURL, displayName: "private", kind: .folder)
        let options = ScanOptions()
        let newURL = folderURL.appending(path: "new", directoryHint: .isDirectory)
        let provider = IncrementalHistoryStub(
            checkpoints: (1...3).map { ScanIncrementalCheckpoint(volumeUUID: "volume", eventID: $0) },
            events: [FileSystemEventRecord(
                path: flags == .itemCreated ? newURL.path : folderURL.path,
                eventID: 2, flags: flags.union(.itemIsDirectory)
            )]
        )
        let service = IncrementalScanService(eventHistoryProvider: provider)
        let baseline = try await finishedIncrementalSnapshot(from: service.scan(target: target, options: options))
        try FileManager.default.createDirectory(at: newURL, withIntermediateDirectories: false)
        try Data([2]).write(to: newURL.appending(path: "added.dat"))

        let result = try await incrementalScanResult(from: service.rescan(target: target, options: options, from: baseline))
        let fresh = try await finishedIncrementalSnapshot(from: ScanEngine().scan(target: target, options: options))

        #expect(result.executionModes == [.incremental])
        #expect(result.snapshot.treeStore.node(id: newURL.path + "/added.dat") != nil)
        try assertEquivalent(result.snapshot, fresh)
    }

    @Test
    func testSubtreeScanOptionsCountDepthBelowPrivate() {
        let target = ScanTarget(url: URL(filePath: "/", directoryHint: .isDirectory), kind: .volume)
        var options = ScanOptions()
        options.autoSummarizeMinDepthForSummarization = 5

        let adjusted = ScanEngine.subtreeScanOptions(
            options, at: URL(filePath: "/private/var/log", directoryHint: .isDirectory), scanTarget: target
        )

        #expect(adjusted.autoSummarizeMinDepthForSummarization == 2)
    }

    @Test(arguments: [false, true])
    func testRescanOfVolumeWithCapacityAccountingReadsEverything(forcedRelist: Bool) async throws {
        let rootURL = try makeIncrementalTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }
        let folderURL = rootURL.appending(path: "Folder", directoryHint: .isDirectory)
        let fileURL = folderURL.appending(path: "payload.dat")
        try FileManager.default.createDirectory(at: folderURL, withIntermediateDirectories: false)
        try Data([1]).write(to: fileURL)
        let target = ScanTarget(url: rootURL, kind: .volume)
        let provider = IncrementalHistoryStub(
            checkpoints: [checkpoint(10), checkpoint(20)],
            events: []
        )
        let service = IncrementalScanService(
            engine: ScanEngine(volumeFileSystemTypeProvider: { _ in "hfs" }),
            eventHistoryProvider: provider
        )
        let options = ScanOptions(includeHiddenFiles: true, autoSummarizeDirectories: false)
        let baseline = try await finishedIncrementalSnapshot(
            from: service.scan(target: target, options: options)
        )

        let result = try await incrementalScanResult(
            from: service.rescan(
                target: target,
                options: options,
                from: baseline,
                relistingDirectoryPaths: forcedRelist ? [folderURL.path] : []
            )
        )

        #expect(result.executionModes == [.fullFallback(.volumeTarget)])
        #expect(provider.historyRequestCount == 0)
        #expect(result.snapshot.treeStore.node(id: fileURL.path) != nil)
    }

    /// A `URL` keeps the values of its first read, and the tree keeps the `URL`.
    @Test
    func testRescanReadsCurrentFolderDate() async throws {
        let rootURL = try makeIncrementalTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }
        let folderURL = rootURL.appending(path: "folder", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: folderURL, withIntermediateDirectories: false)
        let target = ScanTarget(url: rootURL)
        let options = ScanOptions(autoSummarizeDirectories: false)
        func service(event: UInt64) -> IncrementalScanService {
            IncrementalScanService(eventHistoryProvider: IncrementalHistoryStub(
                checkpoints: [checkpoint(event + 1)],
                events: [FileSystemEventRecord(
                    path: target.id + "/folder/new\(event)", eventID: event, flags: [.itemCreated, .itemIsFile]
                )]
            ))
        }
        var current = try await finishedIncrementalSnapshot(
            from: service(event: 1).scan(target: target, options: options)
        )

        for event: UInt64 in [3, 5] {
            try await Task.sleep(for: .milliseconds(20))
            try Data([1]).write(to: folderURL.appending(path: "new\(event)"))
            current = try await finishedIncrementalSnapshot(
                from: service(event: event).rescan(target: target, options: options, from: current)
            )
            let expected = try await finishedIncrementalSnapshot(
                from: ScanEngine().scan(target: ScanTarget(url: URL(filePath: rootURL.path)), options: options)
            )
            #expect(
                current.treeStore.node(id: target.id + "/folder")?.lastModified
                    == expected.treeStore.node(id: target.id + "/folder")?.lastModified)
        }
    }

    @MainActor
    @Test
    func testFullScanCapturesCheckpointOffMainThread() async throws {
        let rootURL = try makeIncrementalTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }
        let history = IncrementalHistoryStub(
            checkpoints: [checkpoint(10)],
            events: []
        )
        let service = IncrementalScanService(eventHistoryProvider: history)

        _ = try await incrementalScanResult(
            from: service.scan(
                target: ScanTarget(url: rootURL),
                options: ScanOptions()
            )
        )

        #expect(history.checkpointMainThreadObservations == [false])
    }

    private enum IneligibleBaseline: CaseIterable {
        case incomplete
        case imported
        case changedPath
        case changedKind
        case replacedRoot

        var reason: IncrementalRescanFallbackReason {
            switch self {
            case .incomplete: .incompleteBaseline
            case .imported: .readOnlyBaseline
            case .changedPath, .changedKind: .changedTarget
            case .replacedRoot: .targetIdentityChanged
            }
        }
    }

    @Test(arguments: IneligibleBaseline.allCases)
    private func testIneligibleBaselineStartsFreshScanWithoutReadingHistory(scenario: IneligibleBaseline) async throws {
        let fixtureURL = try makeIncrementalTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: fixtureURL) }
        let rootURL = fixtureURL.appending(path: "target", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: rootURL, withIntermediateDirectories: false)
        try Data([1]).write(to: rootURL.appending(path: "stable.dat"))
        let provider = IncrementalHistoryStub(checkpoints: [checkpoint(10), checkpoint(20)], events: [])
        let service = IncrementalScanService(eventHistoryProvider: provider)
        let options = ScanOptions()
        var target = ScanTarget(url: rootURL)
        let original = try await finishedIncrementalSnapshot(from: service.scan(target: target, options: options))
        var baselineTarget = target
        var expectedLogicalSize: Int64 = 1

        switch scenario {
        case .incomplete, .imported:
            break
        case .changedPath:
            let otherURL = fixtureURL.appending(path: "other", directoryHint: .isDirectory)
            try FileManager.default.createDirectory(at: otherURL, withIntermediateDirectories: false)
            try Data([2, 3]).write(to: otherURL.appending(path: "fresh.dat"))
            target = ScanTarget(url: otherURL)
            expectedLogicalSize = 2
        case .changedKind:
            baselineTarget = ScanTarget(url: rootURL, kind: .volume)
        case .replacedRoot:
            try FileManager.default.moveItem(at: rootURL, to: fixtureURL.appending(path: "original"))
            try FileManager.default.createDirectory(at: rootURL, withIntermediateDirectories: false)
            try Data([2, 3]).write(to: rootURL.appending(path: "fresh.dat"))
            expectedLogicalSize = 2
        }

        let baseline = ScanSnapshot(
            target: baselineTarget,
            treeStore: original.treeStore,
            startedAt: original.startedAt,
            finishedAt: scenario == .incomplete ? nil : original.finishedAt,
            scanWarnings: original.scanWarnings,
            isComplete: scenario != .incomplete,
            scanOptions: original.scanOptions,
            source: scenario == .imported
                ? .imported(ImportedSnapshotContext(sourceURL: fixtureURL, pathMode: .absolute, liveActionCapability: .disabled))
                : .live,
            incrementalCheckpoint: original.incrementalCheckpoint
        )
        let result = try await incrementalScanResult(from: service.rescan(target: target, options: options, from: baseline))

        #expect(result.executionModes == [.fullFallback(scenario.reason)])
        #expect(provider.historyRequestCount == 0)
        #expect(result.snapshot.target == target)
        #expect(result.snapshot.aggregateStats.totalLogicalSize == expectedLogicalSize)
        #expect(result.snapshot.incrementalCheckpoint?.eventID == 20)
    }

    @Test
    func testUnavailableTargetReportsIdentityFallbackBeforeFullScanFails() async throws {
        let fixtureURL = try makeIncrementalTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: fixtureURL) }
        let rootURL = fixtureURL.appending(path: "target", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: rootURL, withIntermediateDirectories: false)
        let provider = IncrementalHistoryStub(checkpoints: [checkpoint(10), checkpoint(20)], events: [])
        let service = IncrementalScanService(eventHistoryProvider: provider)
        let target = ScanTarget(url: rootURL)
        let options = ScanOptions()
        let baseline = try await finishedIncrementalSnapshot(from: service.scan(target: target, options: options))
        try FileManager.default.moveItem(at: rootURL, to: fixtureURL.appending(path: "original"))
        let missingTarget = ScanTarget(url: URL(filePath: rootURL.path, directoryHint: .isDirectory))
        var modes: [ScanExecutionMode] = []
        var failure: (any Error)?
        do {
            for try await event in service.rescan(target: missingTarget, options: options, from: baseline) {
                if case .executionMode(let mode) = event { modes.append(mode) }
            }
        } catch {
            failure = error
        }

        #expect(modes == [.fullFallback(.targetIdentityUnavailable)])
        #expect(provider.historyRequestCount == 0)
        #expect(failure != nil)
    }

    @Test
    func testMissingCheckpointReportsFullFallbackReason() async throws {
        let rootURL = try makeIncrementalTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }
        try Data([0x1]).write(to: rootURL.appending(path: "stable.dat"))

        let target = ScanTarget(url: rootURL)
        let options = ScanOptions()
        let baseline = try await finishedIncrementalSnapshot(
            from: ScanEngine().scan(target: target, options: options)
        )
        let service = IncrementalScanService(
            eventHistoryProvider: IncrementalHistoryStub(
                checkpoints: [checkpoint(20)],
                events: []
            )
        )

        let result = try await incrementalScanResult(
            from: service.rescan(target: target, options: options, from: baseline)
        )

        #expect(result.executionModes == [.fullFallback(.checkpointUnavailable)])
        #expect(result.snapshot.incrementalCheckpoint?.eventID == 20)
    }

    @Test
    func testChangedOptionsReportFullFallbackReason() async throws {
        let rootURL = try makeIncrementalTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }
        try Data([0x1]).write(to: rootURL.appending(path: "stable.dat"))

        let provider = IncrementalHistoryStub(
            checkpoints: [checkpoint(10), checkpoint(20)],
            events: []
        )
        let service = IncrementalScanService(eventHistoryProvider: provider)
        let target = ScanTarget(url: rootURL)
        let baseline = try await finishedIncrementalSnapshot(
            from: service.scan(target: target, options: ScanOptions())
        )
        let changedOptions = ScanOptions(includeHiddenFiles: true)

        let result = try await incrementalScanResult(
            from: service.rescan(
                target: target,
                options: changedOptions,
                from: baseline
            )
        )

        #expect(result.executionModes == [.fullFallback(.changedScanOptions)])
        #expect(result.snapshot.scanOptions == changedOptions)
        #expect(result.snapshot.incrementalCheckpoint?.eventID == 20)
    }

    @Test
    func testUnavailableEventHistoryReportsFullFallbackReason() async throws {
        let rootURL = try makeIncrementalTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }
        try Data([0x1]).write(to: rootURL.appending(path: "stable.dat"))

        let provider = IncrementalHistoryStub(
            checkpoints: [checkpoint(10), checkpoint(20), checkpoint(30)],
            events: [],
            beforeReturningHistory: {
                throw FileSystemEventHistoryError.streamStartFailed
            }
        )
        let service = IncrementalScanService(eventHistoryProvider: provider)
        let target = ScanTarget(url: rootURL)
        let options = ScanOptions()
        let baseline = try await finishedIncrementalSnapshot(
            from: service.scan(target: target, options: options)
        )

        let result = try await incrementalScanResult(
            from: service.rescan(target: target, options: options, from: baseline)
        )

        #expect(result.executionModes == [.fullFallback(.eventHistoryUnavailable)])
        #expect(result.snapshot.incrementalCheckpoint?.eventID == 30)
    }

    @Test
    func testCancelledEventHistoryDoesNotStartFullFallback() async throws {
        let rootURL = try makeIncrementalTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }
        try Data([0x1]).write(to: rootURL.appending(path: "stable.dat"))

        let provider = IncrementalHistoryStub(
            checkpoints: [checkpoint(10), checkpoint(20), checkpoint(30)],
            events: [],
            beforeReturningHistory: {
                throw CancellationError()
            }
        )
        let service = IncrementalScanService(eventHistoryProvider: provider)
        let target = ScanTarget(url: rootURL)
        let options = ScanOptions()
        let baseline = try await finishedIncrementalSnapshot(
            from: service.scan(target: target, options: options)
        )

        var executionModes: [ScanExecutionMode] = []
        for try await event in service.rescan(
            target: target,
            options: options,
            from: baseline
        ) {
            if case .executionMode(let mode) = event {
                executionModes.append(mode)
            }
        }

        #expect(executionModes.isEmpty)
    }

    @Test
    func testFallbackPreservesExactReason() async throws {
        let rootURL = try makeIncrementalTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }
        try Data([0x1]).write(to: rootURL.appending(path: "stable.dat"))

        let provider = IncrementalHistoryStub(
            checkpoints: [checkpoint(10), checkpoint(20), checkpoint(30)],
            events: [
                FileSystemEventRecord(
                    path: rootURL.path,
                    eventID: 15,
                    flags: [.userDropped]
                )
            ]
        )
        let service = IncrementalScanService(eventHistoryProvider: provider)
        let target = ScanTarget(url: rootURL)
        let options = ScanOptions()
        let baseline = try await finishedIncrementalSnapshot(
            from: service.scan(target: target, options: options)
        )

        let result = try await incrementalScanResult(
            from: service.rescan(target: target, options: options, from: baseline)
        )

        #expect(result.executionModes == [.incremental, .fullFallback(.userDroppedEvents)])
        #expect(result.snapshot.incrementalCheckpoint?.eventID == 30)
    }

    @Test(arguments: [false, true]) @MainActor
    func testMarkFromRefreshFlagsFolderChangedAfterTheEventCutoff(otherFolderChanged: Bool) async throws {
        let rootURL = try makeIncrementalTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }
        let markedURL = rootURL.appending(path: "Marked", directoryHint: .isDirectory)
        let otherURL = rootURL.appending(path: "Other", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: markedURL, withIntermediateDirectories: false)
        try FileManager.default.createDirectory(at: otherURL, withIntermediateDirectories: false)
        try Data([1]).write(to: markedURL.appending(path: "scanned.dat"))
        let lateURL = markedURL.appending(path: "late.dat")
        let createdURL = otherURL.appending(path: "created.dat")
        // The history request runs after the cutoff, so the event for the late
        // file is left for the next refresh.
        let provider = IncrementalHistoryStub(
            checkpoints: [checkpoint(10), checkpoint(20)],
            events: otherFolderChanged
                ? [FileSystemEventRecord(path: createdURL.path, eventID: 15, flags: [.itemCreated, .itemIsFile])]
                : [],
            beforeReturningHistory: { try Data([2]).write(to: lateURL) }
        )
        let service = IncrementalScanService(eventHistoryProvider: provider)
        let target = ScanTarget(url: rootURL)
        let baseline = try await finishedIncrementalSnapshot(from: service.scan(target: target, options: ScanOptions()))
        if otherFolderChanged { try Data([3]).write(to: createdURL) }

        let result = try await incrementalScanResult(
            from: service.rescan(target: target, options: ScanOptions(), from: baseline)
        )
        #expect(result.executionModes == [.incremental] + (otherFolderChanged ? [] : [.incrementalNoChanges]))
        #expect(result.snapshot.treeStore.node(id: lateURL.path) == nil)

        let marked = try #require(result.snapshot.treeStore.node(id: markedURL.path))
        let pile = TrashFlowController().discardPileAdding([marked], in: result.snapshot).pile
        let preview = try TrashFlowController.prepareDiscardPileTrashRequest(
            marks: pile.marks, action: .deletePermanently, trashSafetyPolicy: .live(),
            verifyIdentity: SystemIntegration.verifyTrashIdentity, inspectContents: PermanentDeletion.inspect
        )
        #expect(preview.nodes == [marked])
        #expect(preview.discardPileBatch?.scanDifferences == [marked.id: .changed])
    }

    @Test(arguments: ["node_modules/pkg/index.js", ".git/objects/blob"])
    func testSharedAllocationEventBeneathSkippedDirectoryLeavesScanUnchanged(relativePath: String) async throws {
        let rootURL = try makeIncrementalTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }
        let changedURL = rootURL.appending(path: relativePath)
        try FileManager.default.createDirectory(
            at: changedURL.deletingLastPathComponent(), withIntermediateDirectories: true
        )
        try Data([0x1]).write(to: changedURL)
        let fileID = try UInt64(FileManager.default.attributesOfItem(atPath: changedURL.path)[.systemFileNumber] as! Int)

        let service = IncrementalScanService(eventHistoryProvider: IncrementalHistoryStub(
            checkpoints: [checkpoint(10), checkpoint(20)],
            events: [FileSystemEventRecord(
                path: changedURL.path, eventID: 15,
                flags: [.itemModified, .itemIsFile, .itemCloned, .itemIsHardLink],
                fileID: fileID
            )]
        ))
        let target = ScanTarget(url: rootURL)
        let options = ScanOptions(exclusionPatterns: ["node_modules/"])
        let baseline = try await finishedIncrementalSnapshot(from: service.scan(target: target, options: options))

        let result = try await incrementalScanResult(
            from: service.rescan(target: target, options: options, from: baseline)
        )

        #expect(result.executionModes == [.incremental, .incrementalNoChanges])
        #expect(result.snapshot.treeStore.contentID == baseline.treeStore.contentID)
    }

    @Test
    func testRootShallowRelistAppliesMixedMembershipChanges() async throws {
        let rootURL = try makeIncrementalTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }
        let modifiedURL = rootURL.appending(path: "modified.dat")
        let removedURL = rootURL.appending(path: "removed.dat")
        let createdURL = rootURL.appending(path: "created.dat")
        let createdDirectoryURL = rootURL.appending(
            path: "Created",
            directoryHint: .isDirectory
        )
        try Data([0x1]).write(to: modifiedURL)
        try Data([0x2]).write(to: removedURL)

        let provider = IncrementalHistoryStub(
            checkpoints: [checkpoint(10), checkpoint(20)],
            events: [
                FileSystemEventRecord(
                    path: modifiedURL.path,
                    eventID: 14,
                    flags: [.itemModified, .itemIsFile]
                ),
                FileSystemEventRecord(
                    path: removedURL.path,
                    eventID: 15,
                    flags: [.itemRemoved, .itemIsFile]
                ),
                FileSystemEventRecord(
                    path: createdURL.path,
                    eventID: 16,
                    flags: [.itemCreated, .itemIsFile]
                ),
                FileSystemEventRecord(
                    path: createdDirectoryURL.path,
                    eventID: 17,
                    flags: [.itemCreated, .itemIsDirectory]
                ),
            ]
        )
        let service = IncrementalScanService(eventHistoryProvider: provider)
        let target = ScanTarget(url: rootURL)
        let options = ScanOptions()
        let baseline = try await finishedIncrementalSnapshot(
            from: service.scan(target: target, options: options)
        )

        try Data(repeating: 0x3, count: 8_192).write(to: modifiedURL)
        try FileManager.default.removeItem(at: removedURL)
        try Data([0x4]).write(to: createdURL)
        try FileManager.default.createDirectory(
            at: createdDirectoryURL,
            withIntermediateDirectories: false
        )
        try Data([0x5]).write(to: createdDirectoryURL.appending(path: "nested.dat"))

        let incrementalResult = try await incrementalScanResult(
            from: service.rescan(target: target, options: options, from: baseline)
        )
        let incremental = incrementalResult.snapshot
        let full = try await finishedIncrementalSnapshot(
            from: ScanEngine().scan(target: target, options: options)
        )

        try assertEquivalent(incremental, full)
        #expect(incremental.incrementalCheckpoint?.eventID == 20)
        #expect(incrementalResult.progressMetrics.map(\.directoriesVisited).max() == 2)
        #expect(incrementalResult.progressMetrics.last?.progressFraction ?? 0 > 0)
    }

    @Test
    func testBatchedShallowRelistsMatchFullScanAcrossDirectories() async throws {
        let rootURL = try makeIncrementalTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }
        let directoryURLs = (0..<3).map { index in
            rootURL.appending(path: "Directory-\(index)", directoryHint: .isDirectory)
        }
        for directoryURL in directoryURLs {
            try FileManager.default.createDirectory(
                at: directoryURL,
                withIntermediateDirectories: false
            )
            try Data([0x1]).write(to: directoryURL.appending(path: "existing.dat"))
        }
        let changedURLs = directoryURLs.map { $0.appending(path: "changed.dat") }
        let provider = IncrementalHistoryStub(
            checkpoints: [checkpoint(10), checkpoint(20)],
            events: changedURLs.enumerated().map { index, url in
                FileSystemEventRecord(
                    path: url.path,
                    eventID: UInt64(14 + index),
                    flags: [.itemCreated, .itemIsFile]
                )
            }
        )
        let service = IncrementalScanService(eventHistoryProvider: provider)
        let target = ScanTarget(url: rootURL)
        let options = ScanOptions()
        let baseline = try await finishedIncrementalSnapshot(
            from: service.scan(target: target, options: options)
        )

        for changedURL in changedURLs {
            try Data(repeating: 0x6, count: 4_096).write(to: changedURL)
        }
        let incremental = try await finishedIncrementalSnapshot(
            from: service.rescan(target: target, options: options, from: baseline)
        )
        let full = try await finishedIncrementalSnapshot(
            from: ScanEngine().scan(target: target, options: options)
        )

        try assertEquivalent(incremental, full)
        #expect(incremental.incrementalCheckpoint?.eventID == 20)
    }

    @Test
    func testGrownFolderStaysExpandedUntilNextFullScan() async throws {
        let rootURL = try makeIncrementalTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }
        let parentURL = rootURL.appending(path: "Parent", directoryHint: .isDirectory)
        let candidateURL = parentURL.appending(path: "Candidate", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: candidateURL, withIntermediateDirectories: true)
        try Data([0x1]).write(to: candidateURL.appending(path: "before.dat"))
        let createdURL = candidateURL.appending(path: "after.dat")

        let provider = IncrementalHistoryStub(
            checkpoints: [checkpoint(10), checkpoint(20)],
            events: [
                FileSystemEventRecord(
                    path: createdURL.path,
                    eventID: 15,
                    flags: [.itemCreated, .itemIsFile]
                )
            ]
        )
        let service = IncrementalScanService(eventHistoryProvider: provider)
        let target = ScanTarget(url: rootURL)
        var options = ScanOptions()
        options.autoSummarizeMinFileCount = 2
        options.autoSummarizeMaxAverageFileSize = 1_000_000
        options.autoSummarizeMinDepthForSummarization = 2
        let baseline = try await finishedIncrementalSnapshot(
            from: service.scan(target: target, options: options)
        )
        #expect(baseline.treeStore.node(id: candidateURL.path)?.isAutoSummarized == false)

        try Data([0x2]).write(to: createdURL)
        let incremental = try await finishedIncrementalSnapshot(
            from: service.rescan(target: target, options: options, from: baseline)
        )
        let full = try await finishedIncrementalSnapshot(
            from: ScanEngine().scan(target: target, options: options)
        )

        #expect(incremental.treeStore.node(id: createdURL.path) != nil)
        #expect(incremental.treeStore.node(id: candidateURL.path)?.isAutoSummarized == false)
        #expect(full.treeStore.node(id: candidateURL.path)?.isAutoSummarized == true)
        #expect(incremental.root.allocatedSize == full.root.allocatedSize)
        #expect(incremental.incrementalCheckpoint?.eventID == 20)
    }

    @MainActor
    @Test(arguments: ["incremental", "manual", "full fallback"])
    func testRefreshPreservesOnlyExplicitExpansions(route: String) async throws {
        let target = ScanTarget(url: try makeIncrementalTemporaryDirectory())
        defer { try? FileManager.default.removeItem(at: target.url) }
        let parent = target.url.appending(path: "Parent")
        let expanded = parent.appending(path: "Expanded")
        let ordinary = parent.appending(path: "Ordinary")
        for directory in [expanded, ordinary] {
            try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
            try Data([1]).write(to: directory.appending(path: "first"))
        }
        try Data([2]).write(to: expanded.appending(path: "second"))

        let nested = expanded.appending(path: "Nested")
        try FileManager.default.createDirectory(at: nested, withIntermediateDirectories: true)
        for name in ["one", "two"] { try Data([1]).write(to: nested.appending(path: name)) }

        let events = [expanded, ordinary].map { directory in
            FileSystemEventRecord(
                path: directory.appending(path: "new").path,
                eventID: 15, flags: [.itemCreated, .itemIsFile]
            )
        }
        let service = IncrementalScanService(eventHistoryProvider: IncrementalHistoryStub(
            checkpoints: [checkpoint(10), checkpoint(11), checkpoint(20), checkpoint(21)],
            events: route == "full fallback"
                ? [FileSystemEventRecord(path: target.id, eventID: 15, flags: [.userDropped])]
                : events
        ))
        var options = ScanOptions()
        options.autoSummarizeMinFileCount = 2
        options.autoSummarizeMaxAverageFileSize = 1_000_000
        options.autoSummarizeMinDepthForSummarization = 2
        let initial = try await finishedIncrementalSnapshot(from: service.scan(target: target, options: options))
        let summarized = try #require(initial.treeStore.node(id: expanded.path))
        #expect(summarized.isAutoSummarized)
        #expect(initial.treeStore.node(id: ordinary.path)?.isAutoSummarized == false)

        let coordinator = ScanCoordinator(scanService: service)
        defer { coordinator.stopScan() }
        coordinator.restoreCompletedSnapshot(initial)
        var expansionOptions = options
        expansionOptions.autoSummarizeDirectories = false
        let expansion = await withCheckedContinuation { continuation in
            coordinator.expandSummarizedNode(summarized, options: expansionOptions) {
                continuation.resume(returning: $0)
            }
        }
        guard case .expanded = expansion else {
            Issue.record("The fixture's dense directory could not be expanded")
            return
        }
        let baseline = try #require(coordinator.snapshot)
        for directory in [expanded, ordinary] {
            try Data([3]).write(to: directory.appending(path: "new"))
        }
        let newDense = expanded.appending(path: "New Dense")
        try FileManager.default.createDirectory(at: newDense, withIntermediateDirectories: true)
        for name in ["one", "two"] { try Data([4]).write(to: newDense.appending(path: name)) }
        let late = expanded.appending(path: "Late")
        try FileManager.default.createDirectory(at: late, withIntermediateDirectories: true)
        try Data([1]).write(to: late.appending(path: "first"))
        let refreshed: ScanSnapshot
        if route == "manual" {
            var result: FolderRescanResult?
            coordinator.onFolderRescanFinished = { _, value in result = value }
            try #require(coordinator.rescanFolder(id: parent.path))
            try await waitUntil { result != nil }
            #expect(result == .updated)
            refreshed = try #require(coordinator.snapshot)
        } else {
            let result = try await incrementalScanResult(
                from: service.rescan(target: target, options: options, from: baseline)
            )
            #expect(result.executionModes == [.incremental]
                + (route == "incremental" ? [] : [.fullFallback(.userDroppedEvents)]))
            refreshed = result.snapshot
            #expect(refreshed.incrementalCheckpoint != nil)
        }
        #expect(refreshed.treeStore.node(id: expanded.appending(path: "new").path) != nil)
        #expect(refreshed.treeStore.node(id: nested.appending(path: "one").path) != nil)
        #expect(refreshed.treeStore.node(id: newDense.path)?.isAutoSummarized == true)
        if route == "incremental" {
            // Quick rescans leave it to the next full scan to group a folder that grew.
            #expect(refreshed.treeStore.node(id: ordinary.appending(path: "new").path) != nil)
            #expect(refreshed.treeStore.node(id: late.appending(path: "first").path) != nil)
        } else {
            #expect(refreshed.treeStore.node(id: ordinary.path)?.isAutoSummarized == true)
            #expect(refreshed.treeStore.children(of: ordinary.path).isEmpty)
        }
    }

    @Test
    func testFullScanCapturesCheckpointAndIncrementalRescanRelistsChangedDirectory() async throws {
        let rootURL = try makeIncrementalTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }
        let changedURL = rootURL.appending(path: "Changed", directoryHint: .isDirectory)
        let untouchedURL = rootURL.appending(path: "Untouched", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: changedURL, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: untouchedURL, withIntermediateDirectories: true)
        try Data([0x1]).write(to: changedURL.appending(path: "before.dat"))
        try Data([0x2]).write(to: untouchedURL.appending(path: "stable.dat"))

        let provider = IncrementalHistoryStub(
            checkpoints: [checkpoint(10), checkpoint(20)],
            events: [
                FileSystemEventRecord(
                    path: changedURL.appending(path: "after.dat").path,
                    eventID: 15,
                    flags: [.itemCreated, .itemIsFile]
                )
            ]
        )
        let service = IncrementalScanService(eventHistoryProvider: provider)
        let target = ScanTarget(url: rootURL)
        let options = ScanOptions()
        let baseline = try await finishedIncrementalSnapshot(
            from: service.scan(target: target, options: options)
        )
        #expect(baseline.incrementalCheckpoint?.eventID == 10)

        let untouchedBefore = try #require(baseline.treeStore.node(id: untouchedURL.path))
        try Data([0x3]).write(to: changedURL.appending(path: "after.dat"))
        let rescanned = try await finishedIncrementalSnapshot(
            from: service.rescan(target: target, options: options, from: baseline)
        )

        #expect(rescanned.incrementalCheckpoint?.eventID == 20)
        #expect(rescanned.root.descendantFileCount == 3)
        #expect(rescanned.treeStore.node(id: changedURL.path)?.descendantFileCount == 2)
        #expect(rescanned.treeStore.node(id: untouchedURL.path) == untouchedBefore)
        #expect(provider.historyRequestCount == 1)
    }

    @Test(arguments: [("", ""), (".app", ".app"), (".app", ""), ("", ".app")])
    func testIncrementalRescanMatchesFullScanForHardLinksAcrossSubtrees(
        ownerSuffix: String, changedSuffix: String
    ) async throws {
        let rootURL = try makeIncrementalTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }
        let ownerDirectoryURL = rootURL.appending(path: "A-Owner" + ownerSuffix, directoryHint: .isDirectory)
        let changedDirectoryURL = rootURL.appending(path: "Z-Changed" + changedSuffix, directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: ownerDirectoryURL, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: changedDirectoryURL, withIntermediateDirectories: true)

        let ownerURL = ownerDirectoryURL.appending(path: "shared.dat")
        let changedLinkURL = changedDirectoryURL.appending(path: "shared.dat")
        try Data(repeating: 0x5A, count: 16_384).write(to: ownerURL)
        try FileManager.default.linkItem(at: ownerURL, to: changedLinkURL)

        let provider = IncrementalHistoryStub(
            checkpoints: [checkpoint(10), checkpoint(20)],
            events: [
                FileSystemEventRecord(
                    path: changedDirectoryURL.appending(path: "new.dat").path,
                    eventID: 15,
                    flags: [.itemCreated, .itemIsFile]
                )
            ]
        )
        let service = IncrementalScanService(eventHistoryProvider: provider)
        let target = ScanTarget(url: rootURL)
        let options = ScanOptions()
        let baseline = try await finishedIncrementalSnapshot(
            from: service.scan(target: target, options: options)
        )

        try Data([0x1]).write(to: changedDirectoryURL.appending(path: "new.dat"))
        let incremental = try await incrementalScanResult(
            from: service.rescan(target: target, options: options, from: baseline)
        )
        let full = try await finishedIncrementalSnapshot(
            from: ScanEngine().scan(target: target, options: options)
        )
        #expect(incremental.executionModes == [.incremental])
        try assertEquivalent(incremental.snapshot, full)

        // Removing the winner or scoping to its sibling gives the surviving link its allocation back.
        let sibling = ScanTarget(url: changedDirectoryURL)
        let siblingScan = try await finishedIncrementalSnapshot(
            from: ScanEngine().scan(target: sibling, options: options)
        )
        let scoped = try #require(try incremental.snapshot.scoped(to: sibling, cancellationCheck: {}))
        try assertEquivalent(scoped, siblingScan)
        let removed = try #require(try incremental.snapshot.removingNodes(
            ids: [ownerDirectoryURL.path], cancellationCheck: {}
        ))
        #expect(removed.root.allocatedSize == siblingScan.root.allocatedSize)
        #expect(removed.treeStore.node(id: changedDirectoryURL.path) == siblingScan.root)
    }

    @Test
    func testOrdinaryDirectoryEventIgnoresUnrelatedPackageHardLinks() async throws {
        let root = try makeIncrementalTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: root) }
        let ordinary = root.appending(path: "Ordinary", directoryHint: .isDirectory)
        let package = root.appending(path: "Opaque.app", directoryHint: .isDirectory)
        for directory in [ordinary, package] {
            try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false)
            let file = directory.appending(path: "first.dat")
            try Data([1]).write(to: file)
            try FileManager.default.linkItem(at: file, to: directory.appending(path: "second.dat"))
        }

        let target = ScanTarget(url: root)
        let options = ScanOptions()
        let service = IncrementalScanService(eventHistoryProvider: IncrementalHistoryStub(
            checkpoints: [checkpoint(10), checkpoint(20)],
            events: [FileSystemEventRecord(path: ordinary.path, eventID: 15, flags: [.itemIsDirectory, .itemMetadataModified])]
        ))
        let baseline = try await finishedIncrementalSnapshot(from: service.scan(target: target, options: options))
        try FileManager.default.setAttributes([.modificationDate: Date(timeIntervalSince1970: 100)], ofItemAtPath: ordinary.path)

        let result = try await incrementalScanResult(from: service.rescan(target: target, options: options, from: baseline))
        let fresh = try await finishedIncrementalSnapshot(from: ScanEngine().scan(target: target, options: options))
        #expect(result.executionModes == [.incremental])
        try assertEquivalent(result.snapshot, fresh)
    }

    enum PackageLinkChange: CaseIterable {
        case writeHidden, createHidden, createVisible
    }

    @Test(arguments: PackageLinkChange.allCases)
    func testChangingPackageHardLinkRefreshesAliases(change: PackageLinkChange) async throws {
        let root = try makeIncrementalTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: root) }
        let package = root.appending(path: "Z.app", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: package, withIntermediateDirectories: false)
        let visible = root.appending(path: "A.dat")
        let hidden = package.appending(path: "shared.dat")
        let original = change == .createVisible ? hidden : visible
        let alias = change == .createVisible ? visible : hidden
        try Data(repeating: 1, count: change == .writeHidden ? 0 : 4096).write(to: original)
        if change == .writeHidden { try FileManager.default.linkItem(at: original, to: alias) }

        let target = ScanTarget(url: root)
        let options = ScanOptions()
        let service = IncrementalScanService(eventHistoryProvider: IncrementalHistoryStub(
            checkpoints: [checkpoint(10), checkpoint(20), checkpoint(30)],
            events: [FileSystemEventRecord(
                path: alias.path,
                eventID: 15,
                flags: change == .writeHidden ? [.itemModified, .itemIsFile] : [.itemCreated, .itemIsFile]
            )]
        ))
        let baseline = try await finishedIncrementalSnapshot(from: service.scan(target: target, options: options))
        if change == .writeHidden {
            let handle = try FileHandle(forWritingTo: alias)
            try handle.write(contentsOf: Data(repeating: 2, count: 32_768))
            try handle.close()
        } else {
            try FileManager.default.linkItem(at: original, to: alias)
        }

        let updated = try await incrementalScanResult(from: service.rescan(target: target, options: options, from: baseline))
        let fresh = try await finishedIncrementalSnapshot(from: ScanEngine().scan(target: target, options: options))
        try assertEquivalent(updated.snapshot, fresh)
    }

    @Test
    func testProgressCountsFoldersRead() async throws {
        let rootURL = try makeIncrementalTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }
        let directoryURLs = ["First", "Second"].map {
            rootURL.appending(path: $0, directoryHint: .isDirectory)
        }
        for directoryURL in directoryURLs {
            try FileManager.default.createDirectory(
                at: directoryURL,
                withIntermediateDirectories: false
            )
            for index in 0..<4 {
                try Data([UInt8(index)]).write(
                    to: directoryURL.appending(path: "file-\(index).dat")
                )
            }
        }

        let provider = IncrementalHistoryStub(
            checkpoints: [checkpoint(10), checkpoint(20)],
            events: directoryURLs.enumerated().map { index, url in
                FileSystemEventRecord(
                    path: url.path,
                    eventID: UInt64(14 + index),
                    flags: [.itemModified, .itemIsDirectory]
                )
            }
        )
        let service = IncrementalScanService(eventHistoryProvider: provider)
        let target = ScanTarget(url: rootURL)
        let options = ScanOptions()
        let baseline = try await finishedIncrementalSnapshot(
            from: service.scan(target: target, options: options)
        )

        let result = try await incrementalScanResult(
            from: service.rescan(target: target, options: options, from: baseline)
        )
        let readingProgress = result.progressMetrics.filter { !$0.isFinalizing }
        let directoryCounts = readingProgress.map(\.directoriesVisited)

        #expect(result.executionModes == [.incremental])
        #expect(directoryCounts == directoryCounts.sorted())
        let fractions = result.progressMetrics.map(\.progressFraction)
        #expect(fractions == fractions.sorted())
        #expect(fractions.last ?? 0 > 0.5)
        #expect(directoryCounts.last ?? 0 >= 2)
        #expect(readingProgress.last?.filesVisited == directoryURLs.count * 4)
        // The counts stay on screen while the tree is updated.
        #expect(result.progressMetrics.last?.filesVisited == readingProgress.last?.filesVisited)
        #expect(result.progressMetrics.last?.isFinalizing == true)
        #expect(result.progressMetrics.last?.directoriesVisited == directoryCounts.last)
    }

    @Test
    func testForcedSourceParentRelistCapturesMoveBeforeEventsArrive() async throws {
        let rootURL = try makeIncrementalTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }
        let destinationURL = try makeIncrementalTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: destinationURL) }
        let sourceParent = rootURL.appending(path: "Source", directoryHint: .isDirectory)
        let stableParent = rootURL.appending(path: "Stable", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: sourceParent, withIntermediateDirectories: false)
        try FileManager.default.createDirectory(at: stableParent, withIntermediateDirectories: false)
        let sourceURL = sourceParent.appending(path: "moved.dat")
        try Data(repeating: 0x5A, count: 16_384).write(to: sourceURL)
        try Data([0x1]).write(to: stableParent.appending(path: "stable.dat"))
        let provider = IncrementalHistoryStub(
            checkpoints: [checkpoint(10), checkpoint(20)],
            events: []
        )
        let service = IncrementalScanService(eventHistoryProvider: provider)
        let target = ScanTarget(url: rootURL)
        let options = ScanOptions()
        let baseline = try await finishedIncrementalSnapshot(
            from: service.scan(target: target, options: options)
        )
        let stableBefore = baseline.treeStore.node(id: stableParent.path)

        try FileManager.default.moveItem(
            at: sourceURL,
            to: destinationURL.appending(path: sourceURL.lastPathComponent)
        )
        let result = try await incrementalScanResult(
            from: service.rescan(
                target: target,
                options: options,
                from: baseline,
                relistingDirectoryPaths: [sourceParent.path]
            )
        )
        let full = try await finishedIncrementalSnapshot(
            from: ScanEngine().scan(target: target, options: options)
        )

        #expect(result.executionModes == [.incremental])
        #expect(result.snapshot.treeStore.node(id: sourceURL.path) == nil)
        #expect(result.snapshot.root.descendantFileCount == 1)
        #expect(result.snapshot.treeStore.node(id: stableParent.path) == stableBefore)
        #expect(result.snapshot.incrementalCheckpoint?.eventID == 20)
        #expect(provider.historyRequestCount == 1)
        try assertEquivalent(result.snapshot, full)
    }

    @Test
    func testForcedRelistReadsReplacedSourceParent() async throws {
        let rootURL = try makeIncrementalTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }
        let destinationURL = try makeIncrementalTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: destinationURL) }
        let sourceParent = rootURL.appending(path: "Source", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: sourceParent, withIntermediateDirectories: false)
        try Data([0x1]).write(to: sourceParent.appending(path: "old.dat"))
        let provider = IncrementalHistoryStub(
            checkpoints: [checkpoint(10), checkpoint(20), checkpoint(30)],
            events: []
        )
        let service = IncrementalScanService(eventHistoryProvider: provider)
        let target = ScanTarget(url: rootURL)
        let options = ScanOptions()
        let baseline = try await finishedIncrementalSnapshot(
            from: service.scan(target: target, options: options)
        )

        try FileManager.default.moveItem(at: sourceParent, to: destinationURL.appending(path: "Source"))
        try FileManager.default.createDirectory(at: sourceParent, withIntermediateDirectories: false)
        let replacementURL = sourceParent.appending(path: "new.dat")
        try Data([0x2]).write(to: replacementURL)
        let result = try await incrementalScanResult(
            from: service.rescan(
                target: target,
                options: options,
                from: baseline,
                relistingDirectoryPaths: [sourceParent.path]
            )
        )

        #expect(result.executionModes == [.incremental])
        #expect(result.snapshot.treeStore.node(id: sourceParent.appending(path: "old.dat").path) == nil)
        #expect(result.snapshot.treeStore.node(id: replacementURL.path) != nil)
        #expect(result.snapshot.incrementalCheckpoint?.eventID == 20)
    }

    @Test
    func testForcedRelistFallsBackWhenHardLinkLeavesTheScan() async throws {
        let rootURL = try makeIncrementalTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }
        let destinationURL = try makeIncrementalTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: destinationURL) }
        let sourceParent = rootURL.appending(path: "Source", directoryHint: .isDirectory)
        let otherParent = rootURL.appending(path: "Other", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: sourceParent, withIntermediateDirectories: false)
        try FileManager.default.createDirectory(at: otherParent, withIntermediateDirectories: false)
        let sourceURL = sourceParent.appending(path: "shared.dat")
        try Data(repeating: 0x5A, count: 16_384).write(to: sourceURL)
        try FileManager.default.linkItem(at: sourceURL, to: otherParent.appending(path: "shared.dat"))
        let provider = IncrementalHistoryStub(
            checkpoints: [checkpoint(10), checkpoint(20), checkpoint(30)],
            events: []
        )
        let service = IncrementalScanService(eventHistoryProvider: provider)
        let target = ScanTarget(url: rootURL)
        let options = ScanOptions()
        let baseline = try await finishedIncrementalSnapshot(
            from: service.scan(target: target, options: options)
        )

        try FileManager.default.moveItem(at: sourceURL, to: destinationURL.appending(path: "shared.dat"))
        let result = try await incrementalScanResult(
            from: service.rescan(
                target: target,
                options: options,
                from: baseline,
                relistingDirectoryPaths: [sourceParent.path]
            )
        )
        let full = try await finishedIncrementalSnapshot(
            from: ScanEngine().scan(target: target, options: options)
        )

        #expect(result.executionModes == [.incremental, .fullFallback(.sharedAllocationTopologyChanged)])
        try assertEquivalent(result.snapshot, full)
    }

    @Test
    func testForcedRelistFollowsNewHardLinkWithoutEvents() async throws {
        let rootURL = try makeIncrementalTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }
        let sourceParent = rootURL.appending(path: "Source", directoryHint: .isDirectory)
        let otherParent = rootURL.appending(path: "Other", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: sourceParent, withIntermediateDirectories: false)
        try FileManager.default.createDirectory(at: otherParent, withIntermediateDirectories: false)
        let ownerURL = otherParent.appending(path: "shared.dat")
        try Data(repeating: 0x5A, count: 16_384).write(to: ownerURL)
        let provider = IncrementalHistoryStub(
            checkpoints: [checkpoint(10), checkpoint(20), checkpoint(30)],
            events: []
        )
        let service = IncrementalScanService(eventHistoryProvider: provider)
        let target = ScanTarget(url: rootURL)
        let options = ScanOptions()
        let baseline = try await finishedIncrementalSnapshot(
            from: service.scan(target: target, options: options)
        )

        try FileManager.default.linkItem(at: ownerURL, to: sourceParent.appending(path: "shared.dat"))
        let result = try await incrementalScanResult(
            from: service.rescan(
                target: target,
                options: options,
                from: baseline,
                relistingDirectoryPaths: [sourceParent.path]
            )
        )
        let full = try await finishedIncrementalSnapshot(
            from: ScanEngine().scan(target: target, options: options)
        )

        #expect(result.executionModes == [.incremental])
        try assertEquivalent(result.snapshot, full)
    }

    @Test
    func testNoChangeRescanAdvancesCheckpointWithoutChangingTree() async throws {
        let rootURL = try makeIncrementalTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }
        try Data([0x1]).write(to: rootURL.appending(path: "stable.dat"))

        let provider = IncrementalHistoryStub(
            checkpoints: [checkpoint(30), checkpoint(40)],
            events: []
        )
        let service = IncrementalScanService(eventHistoryProvider: provider)
        let target = ScanTarget(url: rootURL)
        let baseline = try await finishedIncrementalSnapshot(
            from: service.scan(target: target, options: ScanOptions())
        )
        let result = try await incrementalScanResult(
            from: service.rescan(
                target: target,
                options: ScanOptions(),
                from: baseline
            )
        )
        let rescanned = result.snapshot

        #expect(result.executionModes == [.incremental, .incrementalNoChanges])
        #expect(rescanned.incrementalCheckpoint?.eventID == 40)
        #expect(rescanned.treeStore.contentID == baseline.treeStore.contentID)
        #expect(rescanned.id != baseline.id)
    }

    @Test
    func testFolderDisappearingAfterHistoryRequestIsLeftOut() async throws {
        let rootURL = try makeIncrementalTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }
        let changedURL = rootURL.appending(path: "Changed", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: changedURL, withIntermediateDirectories: true)
        try Data([0x1]).write(to: changedURL.appending(path: "payload.dat"))

        let provider = IncrementalHistoryStub(
            checkpoints: [checkpoint(10), checkpoint(20), checkpoint(30)],
            events: [
                FileSystemEventRecord(
                    path: changedURL.path,
                    eventID: 15,
                    flags: [.itemModified, .itemIsDirectory]
                )
            ],
            beforeReturningHistory: {
                try FileManager.default.removeItem(at: changedURL)
            }
        )
        let service = IncrementalScanService(eventHistoryProvider: provider)
        let target = ScanTarget(url: rootURL)
        let options = ScanOptions()
        let baseline = try await finishedIncrementalSnapshot(
            from: service.scan(target: target, options: options)
        )

        let result = try await incrementalScanResult(
            from: service.rescan(target: target, options: options, from: baseline)
        )
        let rescanned = result.snapshot

        #expect(result.executionModes == [.incremental])
        #expect(rescanned.treeStore.node(id: changedURL.path) == nil)
        #expect(rescanned.incrementalCheckpoint?.eventID == 20)
        #expect(provider.historyRequestCount == 1)
    }

    private func checkpoint(_ eventID: UInt64) -> ScanIncrementalCheckpoint {
        ScanIncrementalCheckpoint(volumeUUID: "test-volume", eventID: eventID)
    }

    private func assertEquivalent(
        _ incremental: ScanSnapshot,
        _ full: ScanSnapshot,
        sourceLocation: SourceLocation = #_sourceLocation
    ) throws {
        let incrementalNodeIDs = incremental.treeStore.indexedNodeIDs()
        let fullNodeIDs = full.treeStore.indexedNodeIDs()
        #expect(incrementalNodeIDs == fullNodeIDs, sourceLocation: sourceLocation)
        for nodeID in fullNodeIDs {
            #expect(
                try #require(incremental.treeStore.node(id: nodeID)) == (try #require(full.treeStore.node(id: nodeID))),
                Comment(rawValue: nodeID), sourceLocation: sourceLocation)
            #expect(
                incremental.treeStore.childIDs(of: nodeID) == full.treeStore.childIDs(of: nodeID),
                Comment(rawValue: nodeID), sourceLocation: sourceLocation)
        }
        #expect(incremental.aggregateStats.fileCount == full.aggregateStats.fileCount, sourceLocation: sourceLocation)
        #expect(
            incremental.aggregateStats.directoryCount == full.aggregateStats.directoryCount,
            sourceLocation: sourceLocation)
        #expect(
            incremental.aggregateStats.accessibleItemCount == full.aggregateStats.accessibleItemCount,
            sourceLocation: sourceLocation)
        #expect(
            incremental.aggregateStats.inaccessibleItemCount == full.aggregateStats.inaccessibleItemCount,
            sourceLocation: sourceLocation)
        #expect(
            incremental.scanWarnings.map { "\($0.category.rawValue)|\($0.path)|\($0.message)" }.sorted()
                == full.scanWarnings.map { "\($0.category.rawValue)|\($0.path)|\($0.message)" }.sorted(),
            sourceLocation: sourceLocation)
    }
}

private final class IncrementalHistoryStub: FileSystemEventHistoryProviding, @unchecked Sendable {
    private let lock = NSLock()
    private var checkpoints: [ScanIncrementalCheckpoint]
    private let events: [FileSystemEventRecord]
    private let beforeReturningHistory: @Sendable () throws -> Void
    private var historyRequests = 0
    private var checkpointThreadObservations: [Bool] = []

    init(
        checkpoints: [ScanIncrementalCheckpoint],
        events: [FileSystemEventRecord],
        beforeReturningHistory: @escaping @Sendable () throws -> Void = {}
    ) {
        self.checkpoints = checkpoints
        self.events = events
        self.beforeReturningHistory = beforeReturningHistory
    }

    var historyRequestCount: Int {
        lock.lock()
        defer { lock.unlock() }
        return historyRequests
    }

    var checkpointMainThreadObservations: [Bool] {
        lock.lock()
        defer { lock.unlock() }
        return checkpointThreadObservations
    }

    func currentCheckpoint(for targetURL: URL) throws -> ScanIncrementalCheckpoint {
        _ = targetURL
        lock.lock()
        defer { lock.unlock() }
        checkpointThreadObservations.append(Thread.isMainThread)
        guard !checkpoints.isEmpty else {
            throw FileSystemEventHistoryError.eventIDUnavailable(targetURL.path)
        }
        return checkpoints.removeFirst()
    }

    func history(
        for targetURL: URL,
        since: ScanIncrementalCheckpoint,
        through: ScanIncrementalCheckpoint
    ) async throws -> FileSystemEventHistory {
        _ = targetURL
        lock.withLock {
            historyRequests += 1
        }
        try beforeReturningHistory()
        return FileSystemEventHistory(since: since, through: through, events: events)
    }
}

private func makeIncrementalTemporaryDirectory() throws -> URL {
    let url = FileManager.default.temporaryDirectory
        .appending(path: "radix-incremental-\(UUID().uuidString)", directoryHint: .isDirectory)
    try FileManager.default.createDirectory(at: url, withIntermediateDirectories: true)
    return url
}

private func makeIncrementalFSEventDirectory() throws -> URL {
    let packageRootURL = URL(filePath: #filePath)
        .deletingLastPathComponent()
        .deletingLastPathComponent()
    let url =
        packageRootURL
        .appending(path: ".build/radix-fsevents-\(UUID().uuidString)", directoryHint: .isDirectory)
    try FileManager.default.createDirectory(at: url, withIntermediateDirectories: true)
    return url
}

private func finishedIncrementalSnapshot(
    from stream: AsyncThrowingStream<ScanProgressEvent, Error>
) async throws -> ScanSnapshot {
    try await incrementalScanResult(from: stream).snapshot
}

private struct IncrementalScanResult {
    let snapshot: ScanSnapshot
    let executionModes: [ScanExecutionMode]
    let progressMetrics: [ScanMetrics]
}

private func incrementalScanResult(
    from stream: AsyncThrowingStream<ScanProgressEvent, Error>
) async throws -> IncrementalScanResult {
    var executionModes: [ScanExecutionMode] = []
    var progressMetrics: [ScanMetrics] = []
    for try await event in stream {
        switch event {
        case .executionMode(let mode):
            executionModes.append(mode)
        case .finished(let snapshot):
            return IncrementalScanResult(
                snapshot: snapshot,
                executionModes: executionModes,
                progressMetrics: progressMetrics
            )
        case .progress(let metrics):
            progressMetrics.append(metrics)
        case .warning:
            break
        }
    }
    Issue.record("Expected a finished incremental scan snapshot")
    throw CancellationError()
}

private func incrementalHistoryContaining(
    _ paths: Set<String>,
    provider: DarwinFileSystemEventHistoryProvider,
    rootURL: URL,
    since: ScanIncrementalCheckpoint
) async throws -> FileSystemEventHistory {
    while true {
        try Task.checkCancellation()
        let through = try provider.currentCheckpoint(for: rootURL)
        if through.eventID > since.eventID {
            let history = try await provider.history(for: rootURL, since: since, through: through)
            if paths.isSubset(of: Set(history.events.map(\.path))) {
                return history
            }
        }
        try await Task.sleep(for: .milliseconds(25))
    }
}
