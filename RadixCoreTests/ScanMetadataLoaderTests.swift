import Darwin
import Foundation
import Testing

@testable import RadixCore

struct ScanMetadataLoaderTests {
    @Test
    func testStatIdentityPreservesSignedDeviceIDs() {
        let cases: [(dev_t, UInt64)] = [
            (0, 0),
            (42, 42),
            (.max, 0x7FFF_FFFF),
            (.min, 0xFFFF_FFFF_8000_0000),
            (-1, UInt64.max),
        ]
        for (device, expectedDevice) in cases {
            var status = stat()
            status.st_dev = device
            status.st_ino = 42
            #expect(FileIdentity(fileSystemStatus: status) == FileIdentity(device: expectedDevice, inode: 42))
        }
    }

    @Test
    func testLogicalSizeIncludesResourceForkData() throws {
        let rootURL = try makeTemporaryDirectory()
        defer { try? FileManager.default.removeItem(at: rootURL) }

        let fileURL = rootURL.appending(path: "resource-fork.bin")
        try Data(repeating: 0xA5, count: 4_096).write(to: fileURL)
        try setExtendedAttribute(
            named: "com.apple.ResourceFork",
            data: Data(repeating: 0x5A, count: 10),
            at: fileURL
        )
        let values = try fileURL.resourceValues(forKeys: [.fileSizeKey, .totalFileSizeKey])
        let totalFileSize = try #require(values.totalFileSize)

        let metadata = try ScanMetadataLoader().metadata(for: fileURL)

        #expect(totalFileSize > values.fileSize ?? 0)
        #expect(metadata.logicalSize == Int64(totalFileSize))
    }

    @Test
    func testVolumeTokenDoesNotSplitNativeHardLinkIdentity() {
        let native = FileIdentity(device: 7, inode: 42)
        let enriched = FileIdentity(device: 7, inode: 42, volumeToken: 123)
        #expect(native == enriched)
        #expect(Set([native, enriched]).count == 1)
        #expect([native: "owner"][enriched] == "owner")
    }

    @Test
    func testVolumeTokenPreservationRequiresMatchingFileIDAndKnownEncoding() {
        let native = FileIdentity(device: 7, inode: 42)
        let data = [UInt64(42).littleEndian, UInt64(123).littleEndian].withUnsafeBytes { Data($0) }
        let resource = FileIdentity(resourceIdentifier: data)
        #expect(
            native.preservingResourceIdentity(from: resource, isDirectory: false).darwinIdentity
                == FileIdentity.DarwinIdentity(fileID: 42, volumeToken: 123))
        #expect(FileIdentity(device: 7, inode: 43).preservingResourceIdentity(from: resource, isDirectory: false) == resource)
        #expect(native.preservingResourceIdentity(from: nil, isDirectory: false).darwinIdentity == nil)
        for length in [0, 8, 15, 17, 32] {
            let unfamiliar = FileIdentity(resourceIdentifier: Data(repeating: 0, count: length))
            #expect(unfamiliar.darwinIdentity == nil)
            #expect(native.preservingResourceIdentity(from: unfamiliar, isDirectory: false).darwinIdentity == nil)
        }
    }
}
