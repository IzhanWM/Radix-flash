import os

typealias CancellationCheck = @Sendable () throws -> Void

/// Carries task cancellation into synchronous work on threads that have no
/// current task. Set it from `withTaskCancellationHandler`.
nonisolated final class ParallelCancellation: Sendable {
    private let isCancelled = OSAllocatedUnfairLock(initialState: false)

    func cancel() {
        isCancelled.withLock { $0 = true }
    }

    func check() throws {
        if isCancelled.withLock({ $0 }) {
            throw CancellationError()
        }
    }
}
