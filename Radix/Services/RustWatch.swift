import Foundation

/// Watches a folder in Rust (`crates/radix-ffi/src/watch.rs`) until released.
nonisolated final class RustWatch: @unchecked Sendable {
    typealias StartFunction = @convention(c) (
        UnsafePointer<UInt8>?, Int, UnsafeMutableRawPointer?,
        @convention(c) (UnsafeMutableRawPointer?, UnsafePointer<UInt8>?, Int) -> Void,
        @convention(c) (UnsafeMutableRawPointer?) -> Void
    ) -> UnsafeMutableRawPointer?
    typealias StopFunction = @convention(c) (UnsafeMutableRawPointer?) -> Void

    private nonisolated struct Request: Encodable {
        let path: String
        let resolvedPath: String
        let since: UInt64
        let latency: Double
    }

    fileprivate nonisolated struct Change: Decodable {
        let path: String
        let eventId: UInt64
        let flags: UInt32
    }

    private let lock = NSLock()
    private var handle: UnsafeMutableRawPointer?
    private let stopFunction: StopFunction

    /// Puts what changes in `buffer`. `nil` when watching does not start.
    init?(
        _ targetURL: URL, since eventID: UInt64, latency: TimeInterval, into buffer: FSEventChangeBuffer,
        start: StartFunction, stop: StopFunction
    ) {
        stopFunction = stop
        let request = Request(
            path: targetURL.path,
            resolvedPath: targetURL.resolvingSymlinksInPath().path,
            since: eventID,
            latency: latency
        )
        guard let message = try? JSONEncoder().encode(request) else { return nil }
        // Rust releases the buffer after its last call, even if it never starts.
        let context = Unmanaged.passRetained(buffer).toOpaque()
        handle = message.withUnsafeBytes { bytes in
            start(
                bytes.bindMemory(to: UInt8.self).baseAddress, bytes.count, context,
                receiveRustChanges, releaseRustChangeBuffer
            )
        }
        guard handle != nil else { return nil }
    }

    deinit { stop() }

    func stop() {
        lock.lock()
        let handle = handle
        self.handle = nil
        lock.unlock()
        stopFunction(handle)
    }

    /// The stream of `DarwinFileSystemChangeWatcher`, which stops watching once
    /// it is cancelled or released.
    func changes(from buffer: FSEventChangeBuffer) -> AsyncThrowingStream<[FileSystemEventRecord], Error> {
        AsyncThrowingStream(unfolding: {
            try await withTaskCancellationHandler {
                try Task.checkCancellation()
                return await buffer.next()
            } onCancel: {
                buffer.cancel()
                self.stop()
            }
        })
    }
}

private nonisolated func receiveRustChanges(
    context: UnsafeMutableRawPointer?, bytes: UnsafePointer<UInt8>?, count: Int
) {
    guard let context, let bytes else { return }
    let buffer = Unmanaged<FSEventChangeBuffer>.fromOpaque(context).takeUnretainedValue()
    let data = Data(UnsafeRawBufferPointer(start: bytes, count: count))
    guard let changes = try? JSONDecoder().decode([RustWatch.Change].self, from: data) else {
        // Something changed, even if it can't be read.
        buffer.receive([buffer.overflowRecord(eventID: 0)])
        return
    }
    buffer.receive(changes.map {
        FileSystemEventRecord(path: $0.path, eventID: $0.eventId, flags: FileSystemEventFlags(rawValue: $0.flags))
    })
}

private nonisolated func releaseRustChangeBuffer(context: UnsafeMutableRawPointer?) {
    guard let context else { return }
    Unmanaged<FSEventChangeBuffer>.fromOpaque(context).release()
}
