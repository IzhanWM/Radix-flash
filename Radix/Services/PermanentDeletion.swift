import Darwin
import Foundation

/// What the app checks before Rust deletes an item for good
/// (`crates/radix-platform/src/deletion.rs`).
nonisolated enum PermanentDeletion {
    nonisolated enum Outcome: Sendable {
        case removed(coveredMarks: [FileNodeRecord])
        case unchanged(TrashIdentityVerificationResult)
        case changedAfterConfirmation
        case incomplete(error: any Error)
    }

    typealias VerifyCoveredMarks = @Sendable (_ matches: (FileNodeRecord, String) -> Bool) -> [FileNodeRecord]

    struct EntryChanged: LocalizedError {
        var errorDescription: String? {
            String(localized: "An item moved or changed during deletion.")
        }
    }

    struct PartialDeletion: LocalizedError {
        let path: String
        let cause: any Error

        var errorDescription: String? {
            String(localized: "Could not finish deleting \"\(path)\". Some contents may already have been deleted.", comment: "Error after a permanent deletion stops partway through a folder.")
                + "\n" + cause.localizedDescription
        }
    }

    /// A status-change time as a volume recorded it. A network server stamps
    /// these with its own clock, so they are compared only with each other.
    nonisolated struct StatusTime: Comparable, Sendable {
        let seconds: Int
        let nanoseconds: Int

        init(_ time: timespec) {
            seconds = time.tv_sec
            nanoseconds = time.tv_nsec
        }

        /// A time on this Mac's clock, which stamps only local volumes.
        fileprivate init(localClock date: Date) {
            let interval = date.timeIntervalSince1970
            let whole = interval.rounded(.down)
            if let exact = Int(exactly: whole) {
                seconds = exact
                nanoseconds = Int((interval - whole) * 1_000_000_000)
            } else {
                seconds = whole < 0 ? .min : .max
                nanoseconds = 0
            }
        }

        static func < (lhs: Self, rhs: Self) -> Bool {
            (lhs.seconds, lhs.nanoseconds) < (rhs.seconds, rhs.nanoseconds)
        }
    }

    /// What the confirmation read of an item before the user confirmed it.
    nonisolated struct Inspection: Sendable {
        /// The item's newest status change. Anything newer changed after the confirmation.
        let newestChange: StatusTime
        /// Whether this Mac's clock stamps the volume's status times.
        let usesLocalClock: Bool
        /// Whether an entry moved or disappeared while the item was read.
        let movedWhileRead: Bool

        /// Whether the item changed after `date` on this Mac's clock, or nil
        /// when the volume's clock cannot be compared with it.
        func changed(since date: Date) -> Bool? {
            guard usesLocalClock else { return nil }
            return movedWhileRead || newestChange > StatusTime(localClock: date)
        }
    }

    /// Recognizes the changes a batch makes itself, such as the status time of a
    /// file whose other link was removed.
    nonisolated struct ChangeCheck: Sendable {
        fileprivate let rustChanges = RustScanEngine.shared?.deletion.newChanges()
    }

    @concurrent
    static func remove(
        _ node: FileNodeRecord,
        at confirmedURL: URL,
        unchangedAfter limit: StatusTime,
        changeCheck: inout ChangeCheck,
        verifiedCoveredMarks: VerifyCoveredMarks
    ) async throws -> Outcome {
        try Task.checkCancellation()
        let policy = TrashSafetyPolicy.live()
        let isDirectory = node.isDirectory && !node.isSymbolicLink
        let leaf = confirmedURL.lastPathComponent
        guard node.supportsFileActions,
              !policy.blocksPermanentDeletion(at: node.url, isDirectory: isDirectory),
              !policy.blocksPermanentDeletion(at: confirmedURL, isDirectory: isDirectory),
              confirmedURL.isFileURL, !leaf.isEmpty, leaf != ".", leaf != "..", leaf != "/" else {
            throw FileActionError.unsupported
        }
        guard let scanned = node.fileIdentity?.scanFileSystemIdentity, let birthTime = scanned.birthTime else {
            return .unchanged(.missingScannedIdentity)
        }

        let parentURL = confirmedURL.deletingLastPathComponent()
        guard let parentPath = parentURL.withUnsafeFileSystemRepresentation({ path in
            path.map { Array(UnsafeBufferPointer(start: $0, count: strlen($0) + 1)) }
        }) else { throw FileActionError.unsupported }
        guard let changes = changeCheck.rustChanges else { throw RustEngineError.notLoaded }
        return try RustScanEngine.loaded().deletion.remove(
            node, at: confirmedURL, folder: parentPath, scanned: scanned, birthTime: birthTime, policy: policy,
            unchangedAfter: limit, changes: changes, verifiedCoveredMarks: verifiedCoveredMarks
        )
    }

    /// Reads the newest status change at or below `url`. A permanent deletion
    /// later stops at anything newer.
    static func inspect(at url: URL) throws -> Inspection {
        let leaf = Array(url.lastPathComponent.utf8CString)
        guard let parentPath = url.deletingLastPathComponent().withUnsafeFileSystemRepresentation({ path in
            path.map { Array(UnsafeBufferPointer(start: $0, count: strlen($0) + 1)) }
        }) else { throw FileActionError.unsupported }
        return try RustScanEngine.loaded().deletion.inspect(folder: parentPath, name: leaf, url: url)
    }

    static func posixError(_ code: Int32, path: String? = nil) -> NSError {
        NSError(domain: NSPOSIXErrorDomain, code: Int(code), userInfo: path.map { [NSFilePathErrorKey: $0] })
    }
}
