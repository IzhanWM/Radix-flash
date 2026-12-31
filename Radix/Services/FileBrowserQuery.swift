import Foundation

nonisolated struct FileBrowserQuery: Hashable, Sendable {
    var text = ""
    var itemKind: FileBrowserItemKindFilter?
    var allocatedSize: FileBrowserAllocatedSizeFilter?

    var isActive: Bool {
        hasText || itemKind != nil || allocatedSize != nil
    }

    var hasText: Bool {
        !trimmedText.isEmpty
    }

    var trimmedText: String {
        text.trimmingCharacters(in: .whitespacesAndNewlines)
    }
}

nonisolated enum FileBrowserItemKindFilter: Hashable, Sendable {
    case file
    case folder
    case package
}

nonisolated struct FileBrowserAllocatedSizeFilter: Hashable, Sendable {
    var relation: FileBrowserSizeRelation
    var bytes: Int64
}

nonisolated enum FileBrowserSizeRelation: Hashable, Sendable {
    case greaterThan
    case atLeast
    case lessThan
    case atMost
}

nonisolated enum FileBrowserSizeUnit: CaseIterable, Hashable, Identifiable, Sendable {
    case kilobytes
    case megabytes
    case gigabytes
    case terabytes

    var id: Self { self }

    var title: String {
        switch self {
        case .kilobytes: String(localized: "KB", comment: "Decimal file-size unit in the search filter.")
        case .megabytes: String(localized: "MB", comment: "Decimal file-size unit in the search filter.")
        case .gigabytes: String(localized: "GB", comment: "Decimal file-size unit in the search filter.")
        case .terabytes: String(localized: "TB", comment: "Decimal file-size unit in the search filter.")
        }
    }

    var bytes: Int64 {
        switch self {
        case .kilobytes: 1_000
        case .megabytes: 1_000_000
        case .gigabytes: 1_000_000_000
        case .terabytes: 1_000_000_000_000
        }
    }

    func byteCount(for value: Double) -> Int64? {
        guard value.isFinite, value >= 0 else { return nil }
        return Int64(exactly: (value * Double(bytes)).rounded())
    }

    static let editingFractionDigits = 2
    private static let editingScale: Int64 = (0..<editingFractionDigits).reduce(1) { scale, _ in scale * 10 }

    static func bestUnit(for bytes: Int64) -> Self {
        guard bytes > 0 else { return .megabytes }

        for unit in allCases.reversed()
        where bytes >= unit.bytes &&
            bytes.isMultiple(of: unit.bytes / editingScale) {
            return unit
        }
        return .kilobytes
    }
}
