import Darwin
import Foundation

/// Scans in Rust (`crates/radix-ffi`). What is left here are the questions that
/// the app asks about a scan before it starts one.
nonisolated final class ScanEngine: Sendable {
    typealias VolumeFileSystemTypeProvider = @Sendable (URL) -> String?

    /// The depth at which folders of many small files are grouped by default.
    private static let defaultMinimumSummaryDepth = 2

    private let volumeFileSystemTypeProvider: VolumeFileSystemTypeProvider

    init(
        volumeFileSystemTypeProvider: @escaping VolumeFileSystemTypeProvider = ScanEngine.defaultVolumeFileSystemType
    ) {
        self.volumeFileSystemTypeProvider = volumeFileSystemTypeProvider
    }

    func scan(target: ScanTarget, options: ScanOptions) -> AsyncThrowingStream<ScanProgressEvent, Error> {
        scan(target: target, options: options, preservingBehaviorOf: target)
    }

    func scan(
        target: ScanTarget,
        options: ScanOptions,
        preservingBehaviorOf scanTarget: ScanTarget,
        materialization: ScanDirectoryMaterialization = .automatic
    ) -> AsyncThrowingStream<ScanProgressEvent, Error> {
        do {
            return try RustScanEngine.loaded().scan(
                target: target, options: options, preservingBehaviorOf: scanTarget, materialization: materialization
            )
        } catch {
            return AsyncThrowingStream { $0.finish(throwing: error) }
        }
    }

    /// Whether the size of a volume is the sum of its files, so that a rescan of a few
    /// folders can update it.
    func supportsVolumeRescan(of url: URL) -> Bool {
        volumeFileSystemTypeProvider(url)?.lowercased() == "apfs"
    }

    static func subtreeScanOptions(
        _ options: ScanOptions,
        at subtreeURL: URL,
        scanTarget: ScanTarget
    ) -> ScanOptions {
        guard options.autoSummarizeDirectories,
              let depth = relativeDepth(of: subtreeURL, under: scanTarget.url) else {
            return options
        }
        var adjusted = options
        let minimumDepth = options.autoSummarizeMinDepthForSummarization
            ?? defaultMinimumSummaryDepth
        adjusted.autoSummarizeMinDepthForSummarization = max(minimumDepth - depth, 0)
        if depth >= 1,
           isNodeDependencyLayoutDirectory(at: subtreeURL) {
            adjusted.autoSummarizeMinDepthForSummarization = 0
        }
        return adjusted
    }

    private static func isNodeDependencyLayoutDirectory(at url: URL) -> Bool {
        let name = url.lastPathComponent
        if name == "node_modules" || name == ".pnpm" {
            return true
        }

        guard name.hasPrefix("@") else { return false }
        let parentName = url.deletingLastPathComponent().lastPathComponent
        return parentName == "node_modules" || parentName == ".pnpm"
    }

    private static func relativeDepth(
        of directoryURL: URL,
        under rootURL: URL
    ) -> Int? {
        // Standardizing would drop `/private` and count one level too few below `/`.
        let rootComponents = rootURL.pathComponents
        let directoryComponents = directoryURL.pathComponents
        guard directoryComponents.count >= rootComponents.count,
              directoryComponents.prefix(rootComponents.count).elementsEqual(rootComponents) else {
            return nil
        }
        return directoryComponents.count - rootComponents.count
    }

    static func defaultVolumeFileSystemType(for url: URL) -> String? {
        var fileSystemStats = statfs()
        let result = url.withUnsafeFileSystemRepresentation { path in
            guard let path else { return Int32(-1) }
            return statfs(path, &fileSystemStats)
        }
        guard result == 0 else { return nil }

        return withUnsafeBytes(of: fileSystemStats.f_fstypename) { rawBuffer -> String? in
            let buffer = rawBuffer.bindMemory(to: CChar.self)
            guard let baseAddress = buffer.baseAddress else { return nil }
            return String(cString: baseAddress)
        }
    }

    static func shouldReconcileVolumeCapacity(fileSystemType: String) -> Bool {
        let normalizedType = fileSystemType.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        guard !normalizedType.isEmpty else { return false }
        return normalizedType != "apfs"
    }
}
