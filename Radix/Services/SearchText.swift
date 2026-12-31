import Foundation

enum SearchNormalizer {
    nonisolated static func normalize(_ value: String) -> String {
        value.folding(options: [.caseInsensitive, .diacriticInsensitive], locale: .current)
    }
}

/// What `SearchNormalizer.normalize` does to ASCII text in the current locale.
nonisolated struct SearchFolding: Sendable {
    /// Marks bytes whose text needs `SearchNormalizer`.
    private static let notPlain = UInt8.max

    private let bytes: [UInt8]

    init() {
        let ascii = (0..<UInt8(0x80)).map { String(UnicodeScalar($0)) }
        bytes = (0...UInt8.max).map { byte in
            guard byte < 0x80 else { return Self.notPlain }
            let folded = SearchNormalizer.normalize(ascii[Int(byte)]).utf8
            guard folded.count == 1, let result = folded.first, result < 0x80 else { return Self.notPlain }
            return result
        }
    }

    /// The result of `SearchNormalizer.normalize`, much sooner if the text is plain.
    func normalize(_ value: String) -> String {
        var value = value
        let folded = value.withUTF8 { text -> String? in
            guard text.allSatisfy({ bytes[Int($0)] != Self.notPlain }) else { return nil }
            return String(unsafeUninitializedCapacity: text.count) { buffer in
                for (offset, byte) in text.enumerated() { buffer[offset] = bytes[Int(byte)] }
                return text.count
            }
        }
        return folded ?? SearchNormalizer.normalize(value)
    }
}
