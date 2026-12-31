import Foundation

/// The hues both disk maps share. `crates/radix-charts/src/color.rs` says which one
/// each item gets, and has to know how many there are.
nonisolated enum DiskMapPalette {
    static let hues: [Double] = [
        0.58, // blue
        0.08, // orange
        0.38, // green
        0.76, // purple
        0.49, // teal
        0.94, // pink
        0.14, // yellow
        0.66  // indigo
    ]

    /// Indigo is dark at full strength. Softening it keeps its small segments, and its
    /// mark in the list, visible on a dark window.
    static func saturationScale(at index: Int) -> Double {
        index % hues.count == hues.count - 1 ? 0.76 : 1
    }

    static func hue(at index: Int) -> Double {
        hues[index % hues.count]
    }
}
