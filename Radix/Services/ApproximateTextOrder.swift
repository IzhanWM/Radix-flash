import Foundation
import os

/// Orders text almost like `localizedStandardCompare`: numbers by value, symbols as
/// the current locale orders them, and case only between otherwise equal texts.
///
/// It is certain about two texts whose first real difference is between ASCII
/// characters or short numbers, unless the locale sorts some letter groups as one.
nonisolated struct ApproximateTextOrder: Sendable {
    private static let firstCertainRank: UInt8 = 0x20
    private static let digitRankSource = 0x30
    /// Keeps numbers clear of any limit of the real comparison.
    private static let maximumCertainDigitCount = 15

    /// Sorts like the ASCII characters do when it is from `firstCertainRank` to 0x7F.
    private let ranks: [UInt8]
    private let lowercaseFirst: Bool
    private var canBeCertain = false

    private static let cached = OSAllocatedUnfairLock<(locale: Locale, order: Self)?>(initialState: nil)

    /// The order for the current locale, which takes about 10 milliseconds to examine.
    static var current: Self {
        let locale = Locale.current
        if let cached = cached.withLock({ $0 }), cached.locale == locale { return cached.order }
        let order = Self()
        cached.withLock { $0 = (locale, order) }
        return order
    }

    init() {
        let characters = (UInt8(0x20)...0x7E).filter { !(0x41...0x5A).contains($0) }
        let sorted = characters.map { (byte: $0, text: String(UnicodeScalar($0))) }
            .sorted { $0.text.localizedStandardCompare($1.text) == .orderedAscending }
        var ranks = (0...UInt8.max).map { $0 < 0x80 ? 1 : $0 }
        for (rank, character) in sorted.enumerated() {
            ranks[Int(character.byte)] = Self.firstCertainRank + UInt8(rank)
        }
        for byte in 0x41...0x5A { ranks[byte] = ranks[byte + 0x20] }
        self.ranks = ranks
        lowercaseFirst = "a".localizedStandardCompare("A") == .orderedAscending
        canBeCertain = sortsCharactersOneByOne()
    }

    /// Whether the locale sorts each ASCII character by itself. Danish, for example,
    /// sorts "aa" after "z", and Hungarian sorts "cs" and "dzs" as letters.
    private func sortsCharactersOneByOne() -> Bool {
        func isBefore(_ lhs: String, _ rhs: String) -> Bool {
            lhs.localizedStandardCompare(rhs) == .orderedAscending
        }
        // In Turkish, "I" and "i" are different letters.
        for lowercase in UInt8(0x61)...0x7A {
            let lower = String(UnicodeScalar(lowercase))
            let upper = String(UnicodeScalar(lowercase - 0x20))
            guard isBefore(upper + "a", lower + "b"), isBefore(lower + "a", upper + "b") else { return false }
        }

        let characters = (UInt8(0x20)...0x7E).map { String(UnicodeScalar($0)) }
        let letters = (UInt8(0x61)...0x7A).map { String(UnicodeScalar($0)) }
        let pairs = characters.flatMap { first in characters.map { first + $0 } }
        let triples = letters.flatMap { first in letters.flatMap { second in letters.map { first + second + $0 } } }
        var certain = self
        certain.canBeCertain = true
        let texts = (characters + pairs + triples).sorted { certain.compare($0, $1).order < 0 }
        return zip(texts, texts.dropFirst()).allSatisfy { lhs, rhs in
            !certain.compare(lhs, rhs).isCertain || isBefore(lhs, rhs)
        }
    }

    /// The order for comparing the texts of `count` items. It is `nil` if examining the
    /// locale would take longer than it saves.
    static func current(forComparing count: Int) -> Self? {
        count > 1_000 ? current : nil
    }

    /// The order is negative, zero or positive. It is zero only for identical texts.
    func compare(_ lhs: String, _ rhs: String) -> (order: Int, isCertain: Bool) {
        var lhs = lhs
        var rhs = rhs
        return withComparer { comparer in
            lhs.withUTF8 { lhs in rhs.withUTF8 { rhs in comparer.compare(lhs, rhs) } }
        }
    }

    func withComparer<Value>(_ body: (Comparer) throws -> Value) rethrows -> Value {
        try ranks.withUnsafeBufferPointer { ranks in
            try body(Comparer(ranks: ranks.baseAddress!, lowercaseFirst: lowercaseFirst, canBeCertain: canBeCertain))
        }
    }

    /// Does the work without owning the ranks. Many threads that count references to
    /// one array slow each other down more than the comparisons take.
    struct Comparer: @unchecked Sendable {
        fileprivate let ranks: UnsafePointer<UInt8>
        fileprivate let lowercaseFirst: Bool
        fileprivate let canBeCertain: Bool

        /// The start of the text as an integer. Unequal values sort like the texts.
        func prefix(of text: UnsafeBufferPointer<UInt8>) -> UInt64 {
            var result: UInt64 = 0
            var count = 0
            func append(_ value: UInt8) {
                guard count < 8 else { return }
                result |= UInt64(value) << UInt64(56 - count * 8)
                count += 1
            }
            var position = 0
            while position < text.count, count < 8 {
                if Self.isDigit(text[position]) {
                    let number = Self.number(in: text, at: &position)
                    append(ranks[ApproximateTextOrder.digitRankSource])
                    append(UInt8(clamping: number.count + 1))
                    for digit in number.prefix(8) { append(digit) }
                } else {
                    append(ranks[Int(text[position])])
                    position += 1
                }
            }
            return result
        }

        /// The order is negative, zero or positive. It is zero only for identical texts.
        func compare(
            _ lhs: UnsafeBufferPointer<UInt8>,
            _ rhs: UnsafeBufferPointer<UInt8>
        ) -> (order: Int, isCertain: Bool) {
            let sharedCount = min(lhs.count, rhs.count)
            let difference = Self.sharedPrefixCount(lhs, rhs)
            if difference == lhs.count, difference == rhs.count { return (0, true) }

            var lhsPosition = difference
            while lhsPosition > 0, Self.isDigit(lhs[lhsPosition - 1]) { lhsPosition -= 1 }
            var rhsPosition = lhsPosition
            var isCertain = canBeCertain && (lhsPosition == 0 || lhs[lhsPosition - 1] < 0x80)

            func isPlainAtPositions() -> Bool {
                isPlain(lhs, lhsPosition) && isPlain(lhs, lhsPosition + 1)
                    && isPlain(rhs, rhsPosition) && isPlain(rhs, rhsPosition + 1)
            }

            while lhsPosition < lhs.count, rhsPosition < rhs.count {
                if Self.isDigit(lhs[lhsPosition]), Self.isDigit(rhs[rhsPosition]) {
                    let starts = (lhs: lhsPosition, rhs: rhsPosition)
                    let lhsNumber = Self.number(in: lhs, at: &lhsPosition)
                    let rhsNumber = Self.number(in: rhs, at: &rhsPosition)
                    isCertain = isCertain
                        && lhsPosition - starts.lhs <= ApproximateTextOrder.maximumCertainDigitCount
                        && rhsPosition - starts.rhs <= ApproximateTextOrder.maximumCertainDigitCount
                        && isPlain(lhs, lhsPosition) && isPlain(rhs, rhsPosition)
                    if lhsNumber.count != rhsNumber.count { return (lhsNumber.count - rhsNumber.count, isCertain) }
                    for (lhsDigit, rhsDigit) in zip(lhsNumber, rhsNumber) where lhsDigit != rhsDigit {
                        return (Int(lhsDigit) - Int(rhsDigit), isCertain)
                    }
                    // Equal numbers with different leading zeros.
                    if lhsPosition - starts.lhs != rhsPosition - starts.rhs { isCertain = false }
                } else {
                    let lhsRank = rank(of: lhs[lhsPosition])
                    let rhsRank = rank(of: rhs[rhsPosition])
                    if lhsRank != rhsRank {
                        return (Int(lhsRank) - Int(rhsRank), isCertain && isPlainAtPositions())
                    }
                    isCertain = isCertain && isPlain(lhs, lhsPosition)
                    lhsPosition += 1
                    rhsPosition += 1
                }
            }
            if lhsPosition < lhs.count || rhsPosition < rhs.count {
                return (lhsPosition < lhs.count ? 1 : -1, isCertain && isPlainAtPositions())
            }
            // The texts differ in case or leading zeros only.
            guard difference < sharedCount else { return (lhs.count - rhs.count, false) }
            let order = Int(lhs[difference]) - Int(rhs[difference])
            return (lowercaseFirst ? -order : order, false)
        }

        /// Paths often share a long start, so this skips it in words.
        private static func sharedPrefixCount(
            _ lhs: UnsafeBufferPointer<UInt8>,
            _ rhs: UnsafeBufferPointer<UInt8>
        ) -> Int {
            let sharedCount = min(lhs.count, rhs.count)
            var count = 0
            let lhsBytes = UnsafeRawBufferPointer(lhs)
            let rhsBytes = UnsafeRawBufferPointer(rhs)
            while count + 8 <= sharedCount,
                  lhsBytes.loadUnaligned(fromByteOffset: count, as: UInt64.self)
                    == rhsBytes.loadUnaligned(fromByteOffset: count, as: UInt64.self) {
                count += 8
            }
            while count < sharedCount, lhs[count] == rhs[count] { count += 1 }
            return count
        }

        /// A following character outside ASCII can change how the one before it sorts.
        private func isPlain(_ text: UnsafeBufferPointer<UInt8>, _ position: Int) -> Bool {
            position >= text.count
                || (ApproximateTextOrder.firstCertainRank..<0x80).contains(ranks[Int(text[position])])
        }

        private func rank(of byte: UInt8) -> UInt8 {
            ranks[Self.isDigit(byte) ? ApproximateTextOrder.digitRankSource : Int(byte)]
        }

        private static func isDigit(_ byte: UInt8) -> Bool { (0x30...0x39).contains(byte) }

        /// The digits of a number without its leading zeros.
        private static func number(
            in text: UnsafeBufferPointer<UInt8>,
            at position: inout Int
        ) -> Slice<UnsafeBufferPointer<UInt8>> {
            while position < text.count, text[position] == 0x30 { position += 1 }
            let start = position
            while position < text.count, isDigit(text[position]) { position += 1 }
            return text[start..<position]
        }
    }
}

nonisolated extension ApproximateTextOrder? {
    /// The same result as the real comparison, which runs only if there is doubt.
    func localizedStandardCompare(_ lhs: String, _ rhs: String) -> ComparisonResult {
        guard let result = self?.compare(lhs, rhs), result.isCertain else { return lhs.localizedStandardCompare(rhs) }
        return result.order == 0 ? .orderedSame : result.order < 0 ? .orderedAscending : .orderedDescending
    }
}
