import Darwin
import Foundation

/// Deletes confirmed items in Rust (`crates/radix-platform/src/deletion.rs`).
/// `PermanentDeletion.remove` checks what may be deleted at all, and calls this
/// for what is left; the steps and their order are the same as there.
nonisolated final class RustDeletion: Sendable {
    /// Must match the codes in `crates/radix-ffi/src/deletion.rs`.
    private nonisolated enum Code {
        static let cancelled: Int32 = -1
        static let entryChanged: Int32 = -2
        static let contentsChanged: Int32 = -3
        static let otherVolume: Int32 = -4
    }

    /// `ItemIdentity`, with the same layout.
    private nonisolated struct Identity {
        var device: UInt64 = 0
        var inode: UInt64 = 0
        var birthSeconds: Int64 = 0
        var birthNanoseconds: Int64 = 0

        var fileIdentity: FileIdentity {
            FileIdentity(
                device: device,
                inode: inode,
                birthTime: FileIdentity.birthTime(
                    from: timespec(tv_sec: Int(birthSeconds), tv_nsec: Int(birthNanoseconds))
                )
            )
        }
    }

    /// `ItemInspection`, with the same layout.
    private nonisolated struct Inspection {
        var seconds: Int64 = 0
        var nanoseconds: Int64 = 0
        var usesLocalClock: Int64 = 0
        var movedWhileRead: Int64 = 0
    }

    fileprivate typealias CancelledCallback = @convention(c) (UnsafeMutableRawPointer?) -> Bool
    fileprivate typealias InspectFunction = @convention(c) (
        UnsafePointer<UInt8>?, Int, UnsafePointer<UInt8>?, Int, UnsafeMutableRawPointer?, CancelledCallback,
        UnsafeMutableRawPointer?
    ) -> Int32
    fileprivate typealias OpenFunction = @convention(c) (
        UnsafePointer<UInt8>?, Int, UnsafePointer<UInt8>?, Int, UnsafeMutablePointer<UnsafeMutableRawPointer?>?,
        UnsafeMutableRawPointer?
    ) -> Int32
    fileprivate typealias FreeFunction = @convention(c) (UnsafeMutableRawPointer?) -> Void
    fileprivate typealias FolderFunction = @convention(c) (
        UnsafeRawPointer?, UnsafeMutableRawPointer?,
        @convention(c) (UnsafeMutableRawPointer?, Bool, UnsafePointer<UInt8>?, Int) -> Void
    ) -> Int32
    fileprivate typealias FindFunction = @convention(c) (
        UnsafeRawPointer?, UnsafePointer<UInt8>?, Int, UnsafeMutableRawPointer?
    ) -> Bool
    fileprivate typealias NewChangesFunction = @convention(c) () -> UnsafeMutableRawPointer?
    fileprivate typealias CheckFunction = @convention(c) (
        UnsafeRawPointer?, UnsafeRawPointer?, Int64, Int64, UnsafeMutableRawPointer?, CancelledCallback
    ) -> Int32
    fileprivate typealias DeleteFunction = @convention(c) (
        UnsafeRawPointer?, UnsafeMutableRawPointer?, Int64, Int64, UnsafeMutableRawPointer?, CancelledCallback,
        UnsafeMutablePointer<Bool>?
    ) -> Int32

    /// The library is never unloaded, so these stay valid. They hold no state.
    fileprivate nonisolated struct Functions: @unchecked Sendable {
        let inspect: InspectFunction
        let open: OpenFunction
        let close: FreeFunction
        let folder: FolderFunction
        let find: FindFunction
        let newChanges: NewChangesFunction
        let freeChanges: FreeFunction
        let check: CheckFunction
        let delete: DeleteFunction
    }

    private let functions: Functions

    init?(library: UnsafeMutableRawPointer) {
        guard let inspect = dlsym(library, "radix_deletion_inspect"),
              let open = dlsym(library, "radix_deletion_open"),
              let close = dlsym(library, "radix_deletion_close"),
              let folder = dlsym(library, "radix_deletion_folder"),
              let find = dlsym(library, "radix_deletion_find"),
              let newChanges = dlsym(library, "radix_deletion_changes_new"),
              let freeChanges = dlsym(library, "radix_deletion_changes_free"),
              let check = dlsym(library, "radix_deletion_check"),
              let delete = dlsym(library, "radix_deletion_delete") else { return nil }
        functions = Functions(
            inspect: unsafeBitCast(inspect, to: InspectFunction.self),
            open: unsafeBitCast(open, to: OpenFunction.self),
            close: unsafeBitCast(close, to: FreeFunction.self),
            folder: unsafeBitCast(folder, to: FolderFunction.self),
            find: unsafeBitCast(find, to: FindFunction.self),
            newChanges: unsafeBitCast(newChanges, to: NewChangesFunction.self),
            freeChanges: unsafeBitCast(freeChanges, to: FreeFunction.self),
            check: unsafeBitCast(check, to: CheckFunction.self),
            delete: unsafeBitCast(delete, to: DeleteFunction.self)
        )
    }

    /// What one batch changed itself. Its deletions run one after the other.
    nonisolated final class Changes: @unchecked Sendable {
        fileprivate let handle: UnsafeMutableRawPointer?
        private let functions: Functions

        fileprivate init(_ functions: Functions) {
            self.functions = functions
            handle = functions.newChanges()
        }

        deinit { functions.freeChanges(handle) }
    }

    func newChanges() -> Changes { Changes(functions) }

    /// An open item. Only `remove` uses it, on one thread.
    private nonisolated final class Item {
        let handle: UnsafeMutableRawPointer
        let functions: Functions

        init(_ handle: UnsafeMutableRawPointer, _ functions: Functions) {
            self.handle = handle
            self.functions = functions
        }

        deinit { functions.close(handle) }
    }

    /// Folder and name without their terminators.
    private static func withNames<Value>(
        _ folder: [CChar], _ name: [CChar],
        _ body: (UnsafePointer<UInt8>?, Int, UnsafePointer<UInt8>?, Int) -> Value
    ) -> Value {
        folder.withUnsafeBytes { folder in
            name.withUnsafeBytes { name in
                body(
                    folder.bindMemory(to: UInt8.self).baseAddress, strlen(folder.bindMemory(to: CChar.self).baseAddress!),
                    name.bindMemory(to: UInt8.self).baseAddress, strlen(name.bindMemory(to: CChar.self).baseAddress!)
                )
            }
        }
    }

    private static func error(for code: Int32, path: String? = nil) -> any Error {
        switch code {
        case Code.cancelled: CancellationError()
        case Code.entryChanged, Code.contentsChanged: PermanentDeletion.EntryChanged()
        case Code.otherVolume: FileActionError.unsupported
        case 1...: PermanentDeletion.posixError(code, path: path)
        default: RustEngineError.other("The Rust engine failed.")
        }
    }

    /// `PermanentDeletion.inspect`. `folder` and `name` are terminated.
    func inspect(folder: [CChar], name: [CChar], url: URL) throws -> PermanentDeletion.Inspection {
        var inspection = Inspection()
        let code = Self.withNames(folder, name) { folder, folderLength, name, nameLength in
            withUnsafeMutablePointer(to: &inspection) {
                functions.inspect(
                    folder, folderLength, name, nameLength, nil, rustDeletionIsCancelled, UnsafeMutableRawPointer($0)
                )
            }
        }
        switch code {
        case 0:
            return PermanentDeletion.Inspection(
                newestChange: PermanentDeletion.StatusTime(
                    timespec(tv_sec: Int(inspection.seconds), tv_nsec: Int(inspection.nanoseconds))
                ),
                usesLocalClock: inspection.usesLocalClock != 0,
                movedWhileRead: inspection.movedWhileRead != 0
            )
        case Code.entryChanged:
            throw FileActionError.unavailable(path: url.path)
        default:
            throw Self.error(for: code, path: url.path)
        }
    }

    func remove(
        _ node: FileNodeRecord,
        at confirmedURL: URL,
        folder: [CChar],
        scanned: FileIdentity,
        birthTime: Date,
        policy: TrashSafetyPolicy,
        unchangedAfter limit: PermanentDeletion.StatusTime,
        changes: Changes,
        verifiedCoveredMarks: PermanentDeletion.VerifyCoveredMarks
    ) throws -> PermanentDeletion.Outcome {
        let leaf = confirmedURL.lastPathComponent
        var handle: UnsafeMutableRawPointer?
        var identity = Identity()
        let opened = Self.withNames(folder, Array(leaf.utf8CString)) { folder, folderLength, name, nameLength in
            withUnsafeMutablePointer(to: &identity) {
                functions.open(folder, folderLength, name, nameLength, &handle, UnsafeMutableRawPointer($0))
            }
        }
        if opened == Code.entryChanged { return .unchanged(.missingCurrentItem) }
        guard opened == 0, let handle else { throw Self.error(for: opened, path: confirmedURL.path) }
        let item = Item(handle, functions)

        let answer = RustAnswer()
        let located = functions.folder(
            item.handle, Unmanaged.passUnretained(answer).toOpaque(), receiveRustAnswer
        )
        guard located == 0 || located == Code.otherVolume else { throw Self.error(for: located) }
        let actualFolder = (answer.data + [0]).withUnsafeBytes { bytes in
            URL(
                fileURLWithFileSystemRepresentation: bytes.bindMemory(to: CChar.self).baseAddress!,
                isDirectory: true, relativeTo: nil
            )
        }
        let actualURL = actualFolder.appending(path: leaf)
        guard !policy.blocksPermanentDeletion(
            at: actualURL, isDirectory: node.isDirectory && !node.isSymbolicLink
        ) else { throw FileActionError.unsupported }

        let current = identity.fileIdentity
        guard current == scanned, current.birthTime == birthTime else { return .unchanged(.mismatch) }
        let verification = SystemIntegration.verifyTrashIdentity(node, at: actualURL)
        guard verification == .matches else { return .unchanged(verification) }
        guard located == 0 else { throw FileActionError.unsupported }

        let checked = functions.check(
            item.handle, changes.handle, Int64(limit.seconds), Int64(limit.nanoseconds), nil, rustDeletionIsCancelled
        )
        if checked == Code.contentsChanged { return .changedAfterConfirmation }
        guard checked == 0 else { throw Self.error(for: checked) }

        let coveredMarks = verifiedCoveredMarks { mark, relativePath in matches(mark, relativePath, in: item) }

        var removedContents = true
        let deleted = functions.delete(
            item.handle, changes.handle, Int64(limit.seconds), Int64(limit.nanoseconds), nil,
            rustDeletionIsCancelled, &removedContents
        )
        guard deleted != 0 else {
            return .removed(coveredMarks: coveredMarks.filter {
                let current = SystemIntegration.verifyTrashIdentity($0)
                return current == .missingCurrentItem || current == .mismatch
            })
        }
        let error = Self.error(for: deleted)
        guard removedContents else {
            if deleted == Code.contentsChanged { return .changedAfterConfirmation }
            if deleted == Code.entryChanged { return .unchanged(.mismatch) }
            throw error
        }
        if error is CancellationError { return .incomplete(error: error) }
        return .incomplete(error: PermanentDeletion.PartialDeletion(path: confirmedURL.path, cause: error))
    }

    private func matches(_ mark: FileNodeRecord, _ relativePath: String, in item: Item) -> Bool {
        guard let scan = mark.fileIdentity?.scanFileSystemIdentity, let birthTime = scan.birthTime else { return false }
        var identity = Identity()
        var path = relativePath
        let isFound = path.withUTF8 { bytes in
            withUnsafeMutablePointer(to: &identity) {
                functions.find(item.handle, bytes.baseAddress, bytes.count, UnsafeMutableRawPointer($0))
            }
        }
        let current = identity.fileIdentity
        return isFound && current == scan && current.birthTime == birthTime
    }
}

/// The calls run on the task's own thread, which knows whether it is cancelled.
private nonisolated func rustDeletionIsCancelled(context: UnsafeMutableRawPointer?) -> Bool {
    Task.isCancelled
}
