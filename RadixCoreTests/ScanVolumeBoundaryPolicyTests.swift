import Foundation
import Testing

@testable import RadixCore

struct ScanVolumeBoundaryPolicyTests {

    @Test(
        .enabled(
            if: ProcessInfo.processInfo.environment["RADIX_MOUNT_TESTS"] == "1",
            "Set RADIX_MOUNT_TESTS=1 to mount a RAM disk. macOS asks for access to each new volume."),
        .timeLimit(.minutes(5)))
    func testMountedVolumeInsideScannedFolderBecomesLeaf() async throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }
        let mountURL = rootURL.appending(path: "Mounted", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: mountURL, withIntermediateDirectories: false)
        let volume: RAMDiskVolume
        do {
            volume = try await RAMDiskVolume(mountedAt: mountURL)
        } catch {
            try Test.cancel("This test needs to mount a RAM disk: \(error)")
        }
        defer { volume.detach() }
        try Data(repeating: 0x5A, count: 64 * 1_024).write(to: mountURL.appending(path: "foreign.bin"))

        var finalSnapshot: ScanSnapshot?
        for try await event in ScanEngine().scan(target: ScanTarget(url: rootURL), options: ScanOptions()) {
            if case .finished(let snapshot) = event {
                finalSnapshot = snapshot
            }
        }

        let snapshot = try #require(finalSnapshot)
        let mountNode = try #require(snapshot.treeStore.children(of: snapshot.root.id).first { $0.name == "Mounted" })
        #expect(!snapshot.treeStore.containsChildren(id: mountNode.id))
        #expect(snapshot.root.allocatedSize == 0)
        let boundaryMessage = ScanWarningFactory.makeWarning(
            for: mountURL,
            error: NSError(domain: NSPOSIXErrorDomain, code: Int(EXDEV))
        ).message
        #expect(snapshot.scanWarnings.map(\.message) == [boundaryMessage])
        #expect(snapshot.scanWarnings.map { URL(filePath: $0.path).lastPathComponent } == ["Mounted"])
    }

    @Test(
        .enabled(
            if: ProcessInfo.processInfo.environment["RADIX_MOUNT_TESTS"] == "1",
            "Set RADIX_MOUNT_TESTS=1 to mount a RAM disk. macOS asks for access to each new volume."),
        .timeLimit(.minutes(5)))
    func testSameContainerMountInsideScannedFolderBecomesLeaf() async throws {
        let volumes: NestedAPFSVolumes
        do {
            volumes = try await NestedAPFSVolumes()
        } catch {
            try Test.cancel("This test needs to create an APFS container on a RAM disk: \(error)")
        }
        defer { volumes.detach() }
        try Data(repeating: 0x5A, count: 64 * 1_024).write(to: volumes.innerURL.appending(path: "inner.bin"))

        var finalSnapshot: ScanSnapshot?
        for try await event in ScanEngine().scan(target: ScanTarget(url: volumes.scannedURL), options: ScanOptions()) {
            if case .finished(let snapshot) = event {
                finalSnapshot = snapshot
            }
        }

        let snapshot = try #require(finalSnapshot)
        let mountNode = try #require(
            snapshot.treeStore.children(of: snapshot.root.id).first { $0.name == volumes.innerURL.lastPathComponent })
        #expect(!snapshot.treeStore.containsChildren(id: mountNode.id))
        #expect(snapshot.root.allocatedSize == 0)
        let boundaryMessage = ScanWarningFactory.makeWarning(
            for: volumes.innerURL,
            error: NSError(domain: NSPOSIXErrorDomain, code: Int(EXDEV))
        ).message
        #expect(snapshot.scanWarnings.map(\.message) == [boundaryMessage])
    }

}

struct RAMDiskVolume {
    private let device: String

    init(mountedAt mountURL: URL, fileSystem: String = "hfs", megabytes: Int = 2) async throws {
        let attachOutput = try await Self.run(
            "/usr/bin/hdiutil", "attach", "-nomount", "ram://\(megabytes * 2_048)")
        guard let device = attachOutput.split(whereSeparator: \.isWhitespace).first else {
            throw TestFixtureError("hdiutil attach printed no device: \(attachOutput)")
        }
        self.device = String(device)
        do {
            try await Self.run("/sbin/newfs_\(fileSystem)", self.device)
            try await Self.run("/usr/sbin/diskutil", "mount", "-mountPoint", mountURL.path, self.device)
        } catch {
            detach()
            throw error
        }
    }

    func detach() {
        _ = try? Self.runBlocking("/usr/bin/hdiutil", ["detach", device, "-force"])
    }

    /// Waits for the command on a dispatch queue, so a slow mount does not hold
    /// a Swift concurrency thread that other tests need.
    @discardableResult
    static func run(_ executablePath: String, _ arguments: String...) async throws -> String {
        try await withCheckedThrowingContinuation { continuation in
            DispatchQueue.global(qos: .utility).async {
                continuation.resume(with: Result { try runBlocking(executablePath, arguments) })
            }
        }
    }

    static func runBlocking(_ executablePath: String, _ arguments: [String]) throws -> String {
        let process = Process()
        process.executableURL = URL(filePath: executablePath)
        process.arguments = arguments
        let output = Pipe()
        process.standardOutput = output
        process.standardError = FileHandle.nullDevice
        let exited = DispatchSemaphore(value: 0)
        process.terminationHandler = { _ in exited.signal() }
        try process.run()
        guard exited.wait(timeout: .now() + 60) == .success else {
            process.terminate()
            throw TestFixtureError("\(executablePath) \(arguments.joined(separator: " ")) did not exit within 60 s")
        }
        let data = output.fileHandleForReading.readDataToEndOfFile()
        guard process.terminationStatus == 0 else {
            throw TestFixtureError(
                "\(executablePath) \(arguments.joined(separator: " ")) exited with \(process.terminationStatus)")
        }
        return String(decoding: data, as: UTF8.self)
    }
}

/// Two APFS volumes of one RAM disk container: the inner volume is mounted on
/// a directory inside a folder of the outer volume.
private struct NestedAPFSVolumes {
    let scannedURL: URL
    let innerURL: URL
    private let device: String

    init() async throws {
        let attachOutput = try await RAMDiskVolume.run("/usr/bin/hdiutil", "attach", "-nomount", "ram://1056768")
        guard let device = attachOutput.split(whereSeparator: \.isWhitespace).first else {
            throw TestFixtureError("hdiutil attach printed no device: \(attachOutput)")
        }
        self.device = String(device)
        do {
            let container = try await Self.operationDisk(
                RAMDiskVolume.run("/usr/sbin/diskutil", "apfs", "createContainer", self.device))
            let name = "RadixBoundary-\(UUID().uuidString.prefix(8))"
            let outer = try await Self.operationDisk(
                RAMDiskVolume.run("/usr/sbin/diskutil", "apfs", "addVolume", container, "APFS", name, "-nomount"))
            let inner = try await Self.operationDisk(
                RAMDiskVolume.run("/usr/sbin/diskutil", "apfs", "addVolume", container, "APFS", name + "-Inner", "-nomount"))
            try await RAMDiskVolume.run("/usr/sbin/diskutil", "mount", "nobrowse", outer)
            let scannedURL = URL(filePath: "/Volumes/\(name)/Scanned", directoryHint: .isDirectory)
            let innerURL = scannedURL.appending(path: "Mounted", directoryHint: .isDirectory)
            try FileManager.default.createDirectory(at: innerURL, withIntermediateDirectories: true)
            try await RAMDiskVolume.run("/usr/sbin/diskutil", "mount", "nobrowse", "-mountPoint", innerURL.path, inner)
            self.scannedURL = scannedURL
            self.innerURL = innerURL
        } catch {
            Self.detach(self.device)
            throw error
        }
    }

    func detach() {
        Self.detach(device)
    }

    private static func detach(_ device: String) {
        _ = try? RAMDiskVolume.runBlocking("/usr/bin/hdiutil", ["detach", device, "-force"])
    }

    private static func operationDisk(_ output: String) throws -> String {
        guard let line = output.split(separator: "\n").first(where: { $0.hasPrefix("Disk from APFS operation: ") }),
              let disk = line.split(separator: " ").last else {
            throw TestFixtureError("diskutil apfs printed no disk: \(output)")
        }
        return String(disk)
    }
}
