import CoreGraphics
import Foundation

nonisolated struct TreemapSegment: Identifiable, Hashable, Sendable {
    let id: String
    let nodeID: String?
    let containerNodeID: String
    let label: String
    /// A unit-space rectangle. The renderer scales it to the current chart size.
    let rect: CGRect
    let depth: Int
    let colorToken: SunburstColorToken
    let totalSize: Int64
    let isAggregate: Bool
    let groupedItemCount: Int?
    let showsContainerHeader: Bool

    /// The ID of the tile for the items of a folder that are too small to draw.
    static func groupID(inFolder folderID: String) -> String {
        "treemap-aggregate-\(folderID)"
    }
}

nonisolated enum TreemapLayout {
    // As in `crates/radix-charts/src/treemap.rs`.
    fileprivate nonisolated static let containerInset: CGFloat = 2
    fileprivate nonisolated static let containerHeaderHeight: CGFloat = 18

    /// Lays out the map in Rust (`crates/radix-charts/src/treemap.rs`).
    static func segments(
        in treeStore: DiskMapTreeStore,
        rootID: String,
        depthLimit: Int,
        size: CGSize,
        minimumTileArea: CGFloat = 120,
        cancellationCheck: () throws -> Void
    ) throws -> [TreemapSegment] {
        try RustTree.treemapSegments(
            in: treeStore, rootID: rootID, depthLimit: depthLimit, size: size, minimumTileArea: minimumTileArea,
            cancellationCheck: cancellationCheck
        )
    }

    static func segments(
        in treeStore: DiskMapTreeStore,
        rootID: String,
        depthLimit: Int,
        size: CGSize,
        minimumTileArea: CGFloat = 120
    ) -> [TreemapSegment] {
        (try? segments(
            in: treeStore, rootID: rootID, depthLimit: depthLimit, size: size, minimumTileArea: minimumTileArea,
            cancellationCheck: {}
        )) ?? []
    }
}

nonisolated enum TreemapRenderer {
    private nonisolated static let displayInset: CGFloat = 0.75

    nonisolated static func rect(
        for segment: TreemapSegment,
        in contentFrame: CGRect
    ) -> CGRect {
        CGRect(
            x: contentFrame.minX + (segment.rect.minX * contentFrame.width),
            y: contentFrame.minY + (segment.rect.minY * contentFrame.height),
            width: segment.rect.width * contentFrame.width,
            height: segment.rect.height * contentFrame.height
        )
    }

    nonisolated static func displayRect(for segment: TreemapSegment, in size: CGSize) -> CGRect {
        displayRect(
            for: segment,
            in: CGRect(origin: .zero, size: size)
        )
    }

    nonisolated static func displayRect(
        for segment: TreemapSegment,
        in contentFrame: CGRect
    ) -> CGRect {
        displayRect(for: rect(for: segment, in: contentFrame))
    }

    nonisolated static func navigationRect(
        for segment: TreemapSegment,
        in size: CGSize
    ) -> CGRect {
        navigationRect(
            for: segment,
            in: CGRect(origin: .zero, size: size)
        )
    }

    nonisolated static func navigationRect(
        for segment: TreemapSegment,
        in contentFrame: CGRect
    ) -> CGRect {
        let segmentRect = rect(for: segment, in: contentFrame)
        guard segment.showsContainerHeader else {
            return displayRect(for: segmentRect)
        }

        let headerHeight = min(
            TreemapLayout.containerInset + TreemapLayout.containerHeaderHeight,
            segmentRect.height
        )
        return displayRect(for: CGRect(
            x: segmentRect.minX,
            y: segmentRect.minY,
            width: segmentRect.width,
            height: headerHeight
        ))
    }

    private nonisolated static func displayRect(for rect: CGRect) -> CGRect {
        let inset = min(
            displayInset,
            min(rect.width, rect.height) * 0.12
        )
        return rect.insetBy(dx: inset, dy: inset)
    }

    nonisolated static func strokeRect(
        for segment: TreemapSegment,
        in contentFrame: CGRect,
        lineWidth: CGFloat
    ) -> CGRect? {
        let displayRect = displayRect(for: segment, in: contentFrame)
        let effectiveLineWidth = max(lineWidth, 0)
        guard min(displayRect.width, displayRect.height) >= effectiveLineWidth else {
            return nil
        }

        return displayRect.insetBy(
            dx: effectiveLineWidth / 2,
            dy: effectiveLineWidth / 2
        )
    }
}

nonisolated struct TreemapHitTestIndex: Sendable {
    private nonisolated static let columnCount = 32
    private nonisolated static let rowCount = 24

    private let segments: [TreemapSegment]
    private let segmentIndexesByBucket: [[Int]]

    nonisolated init(segments: [TreemapSegment]) {
        self.init(segments: segments, cancellationCheck: {})
    }

    nonisolated init(
        segments: [TreemapSegment],
        cancellationCheck: () throws -> Void
    ) rethrows {
        try cancellationCheck()
        self.segments = segments
        var buckets = Array(
            repeating: [Int](),
            count: Self.columnCount * Self.rowCount
        )

        for (segmentIndex, segment) in segments.enumerated() {
            if segmentIndex.isMultiple(of: 256) { try cancellationCheck() }
            let columns = Self.bucketRange(
                minimum: segment.rect.minX,
                maximum: segment.rect.maxX,
                count: Self.columnCount
            )
            let rows = Self.bucketRange(
                minimum: segment.rect.minY,
                maximum: segment.rect.maxY,
                count: Self.rowCount
            )
            for row in rows {
                for column in columns {
                    buckets[(row * Self.columnCount) + column].append(segmentIndex)
                }
            }
        }

        for bucketIndex in buckets.indices {
            try cancellationCheck()
            buckets[bucketIndex].sort { lhs, rhs in
                let left = segments[lhs]
                let right = segments[rhs]
                if left.depth == right.depth { return lhs > rhs }
                return left.depth > right.depth
            }
        }
        segmentIndexesByBucket = buckets
    }

    nonisolated func segment(at point: CGPoint, in size: CGSize) -> TreemapSegment? {
        guard size.width > 0, size.height > 0 else { return nil }
        let unitPoint = CGPoint(x: point.x / size.width, y: point.y / size.height)
        guard unitPoint.x >= 0, unitPoint.x <= 1,
              unitPoint.y >= 0, unitPoint.y <= 1 else {
            return nil
        }

        let column = min(Int(unitPoint.x * CGFloat(Self.columnCount)), Self.columnCount - 1)
        let row = min(Int(unitPoint.y * CGFloat(Self.rowCount)), Self.rowCount - 1)
        let candidates = segmentIndexesByBucket[(row * Self.columnCount) + column]

        for index in candidates {
            let segment = segments[index]
            guard segment.rect.containsInclusively(unitPoint) else { continue }
            if TreemapRenderer.displayRect(for: segment, in: size).contains(point) {
                return segment
            }
        }
        return nil
    }

    private nonisolated static func bucketRange(
        minimum: CGFloat,
        maximum: CGFloat,
        count: Int
    ) -> ClosedRange<Int> {
        let lower = min(max(Int(floor(minimum * CGFloat(count))), 0), count - 1)
        let adjustedMaximum = max(maximum - CGFloat.ulpOfOne, minimum)
        let upper = min(max(Int(floor(adjustedMaximum * CGFloat(count))), 0), count - 1)
        return lower...max(lower, upper)
    }
}

private extension CGRect {
    nonisolated func containsInclusively(_ point: CGPoint) -> Bool {
        point.x >= minX && point.x <= maxX && point.y >= minY && point.y <= maxY
    }
}
