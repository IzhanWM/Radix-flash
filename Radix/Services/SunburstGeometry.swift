import SwiftUI

nonisolated struct SunburstSegment: Identifiable, Hashable, Sendable {
    let id: String
    let nodeID: String?
    let containerNodeID: String
    let label: String
    let startAngle: Angle
    let endAngle: Angle
    var innerRadius: CGFloat
    var outerRadius: CGFloat
    let depth: Int
    let colorToken: SunburstColorToken
    let totalSize: Int64
    let isAggregate: Bool
    /// How many items an aggregate stands for.
    var groupedItemCount: Int?
}

nonisolated enum SunburstLayout {
    /// How large the middle is around a single ring, as in `sunburst.rs`.
    static let centerRadiusOfOneRing: CGFloat = 0.52

    /// Lays out the map in Rust (`crates/radix-charts/src/sunburst.rs`).
    static func segments(
        in treeStore: DiskMapTreeStore,
        rootID: String,
        depthLimit: Int,
        minimumAngle: Double = .pi / 90,
        cancellationCheck: () throws -> Void
    ) throws -> [SunburstSegment] {
        try RustTree.sunburstSegments(
            in: treeStore, rootID: rootID, depthLimit: depthLimit, minimumAngle: minimumAngle,
            cancellationCheck: cancellationCheck
        )
    }

    static func segments(
        in treeStore: DiskMapTreeStore,
        rootID: String,
        depthLimit: Int,
        minimumAngle: Double = .pi / 90
    ) -> [SunburstSegment] {
        (try? segments(
            in: treeStore, rootID: rootID, depthLimit: depthLimit, minimumAngle: minimumAngle,
            cancellationCheck: {}
        )) ?? []
    }
}

enum SunburstRenderer {
    nonisolated static func path(for segment: SunburstSegment, in size: CGSize) -> Path {
        path(for: segment, outerRadius: segment.outerRadius, in: size)
    }

    /// A segment together with everything it contains.
    nonisolated static func branchPath(for segment: SunburstSegment, in size: CGSize) -> Path {
        path(for: segment, outerRadius: 1, in: size)
    }

    nonisolated static func discPath(in size: CGSize) -> Path {
        let side = min(size.width, size.height)
        return Path(ellipseIn: CGRect(
            x: (size.width - side) / 2, y: (size.height - side) / 2, width: side, height: side
        ))
    }

    private nonisolated static func path(
        for segment: SunburstSegment,
        outerRadius: CGFloat,
        in size: CGSize
    ) -> Path {
        let center = CGPoint(x: size.width / 2, y: size.height / 2)
        let maxRadius = min(size.width, size.height) / 2
        let innerRadius = maxRadius * segment.innerRadius
        let outerRadius = maxRadius * outerRadius

        let start = segment.startAngle.radians - (.pi / 2)
        let end = segment.endAngle.radians - (.pi / 2)

        var path = Path()
        path.addArc(
            center: center,
            radius: outerRadius,
            startAngle: .radians(start),
            endAngle: .radians(end),
            clockwise: false
        )
        path.addArc(
            center: center,
            radius: innerRadius,
            startAngle: .radians(end),
            endAngle: .radians(start),
            clockwise: true
        )
        path.closeSubpath()
        return path
    }
}

nonisolated enum SunburstCenterHitTester {
    nonisolated static func contains(
        point: CGPoint,
        in size: CGSize,
        radius: CGFloat
    ) -> Bool {
        let center = CGPoint(x: size.width / 2, y: size.height / 2)
        let maxRadius = min(size.width, size.height) / 2
        guard maxRadius > 0, radius > 0 else { return false }

        let dx = point.x - center.x
        let dy = point.y - center.y
        let distance = sqrt((dx * dx) + (dy * dy))
        return (distance / maxRadius) < radius
    }
}

nonisolated final class SunburstSegmentIndex: Sendable {
    private struct NodeEntry: Sendable {
        let segment: SunburstSegment
        let layoutIndex: Int
    }

    let depths: [Int]
    let segmentCount: Int

    private let segmentsByDepth: [Int: [SunburstSegment]]
    private let segmentByID: [SunburstSegment.ID: SunburstSegment]
    private let nodeEntryByID: [String: NodeEntry]
    private let groupByFolderID: [String: SunburstSegment]

    nonisolated init(segments: [SunburstSegment]) {
        var segmentsByDepth: [Int: [SunburstSegment]] = [:]
        var segmentByID: [SunburstSegment.ID: SunburstSegment] = [:]
        segmentByID.reserveCapacity(segments.count)
        var nodeEntryByID: [String: NodeEntry] = [:]
        nodeEntryByID.reserveCapacity(segments.count)
        var groupByFolderID: [String: SunburstSegment] = [:]
        for (index, segment) in segments.enumerated() {
            segmentsByDepth[segment.depth, default: []].append(segment)
            segmentByID[segment.id] = segment
            if segment.isAggregate { groupByFolderID[segment.containerNodeID] = segment }
            if let nodeID = segment.nodeID {
                nodeEntryByID[nodeID] = NodeEntry(
                    segment: segment,
                    layoutIndex: index
                )
            }
        }

        depths = segmentsByDepth.keys.sorted()
        segmentCount = segments.count
        self.segmentsByDepth = segmentsByDepth
        self.segmentByID = segmentByID
        self.nodeEntryByID = nodeEntryByID
        self.groupByFolderID = groupByFolderID
    }

    /// The folder's items that are too small to draw on their own.
    nonisolated func group(inFolder folderID: String) -> SunburstSegment? {
        groupByFolderID[folderID]
    }

    nonisolated func segments(atDepth depth: Int) -> [SunburstSegment] {
        segmentsByDepth[depth] ?? []
    }

    nonisolated func segment(id: SunburstSegment.ID) -> SunburstSegment? {
        segmentByID[id]
    }

    nonisolated func segment(nodeID: String) -> SunburstSegment? {
        nodeEntryByID[nodeID]?.segment
    }

    nonisolated func indexedSegment(
        nodeID: String
    ) -> (layoutIndex: Int, segment: SunburstSegment)? {
        guard let entry = nodeEntryByID[nodeID] else { return nil }
        return (entry.layoutIndex, entry.segment)
    }
}

nonisolated struct SunburstHitTestIndex: Sendable {
    private let rings: [Ring]

    nonisolated init(segmentIndex: SunburstSegmentIndex) {
        rings = segmentIndex.depths.map { depth in
            Ring(segments: segmentIndex.segments(atDepth: depth))
        }
    }

    nonisolated func segment(at point: CGPoint, in size: CGSize) -> SunburstSegment? {
        guard !rings.isEmpty else { return nil }

        let center = CGPoint(x: size.width / 2, y: size.height / 2)
        let dx = point.x - center.x
        let dy = point.y - center.y
        let maxRadius = min(size.width, size.height) / 2
        guard maxRadius > 0 else { return nil }

        let distance = sqrt((dx * dx) + (dy * dy))
        let normalizedDistance = distance / maxRadius
        guard let ring = rings.first(where: { $0.contains(normalizedDistance) }) else {
            return nil
        }

        var radians = atan2(dy, dx) + (.pi / 2)
        if radians < 0 {
            radians += (.pi * 2)
        }

        return ring.segment(containing: radians)
    }

    private struct Ring: Sendable {
        let minInnerRadius: CGFloat
        let maxOuterRadius: CGFloat
        let segments: [SunburstSegment]

        nonisolated init(segments: [SunburstSegment]) {
            self.segments = segments.sorted { lhs, rhs in
                lhs.startAngle.radians < rhs.startAngle.radians
            }

            var minInnerRadius = CGFloat.greatestFiniteMagnitude
            var maxOuterRadius: CGFloat = 0
            for segment in segments {
                minInnerRadius = min(minInnerRadius, segment.innerRadius)
                maxOuterRadius = max(maxOuterRadius, segment.outerRadius)
            }

            self.minInnerRadius = minInnerRadius == .greatestFiniteMagnitude ? 0 : minInnerRadius
            self.maxOuterRadius = maxOuterRadius
        }

        nonisolated func contains(_ normalizedDistance: CGFloat) -> Bool {
            normalizedDistance >= minInnerRadius && normalizedDistance <= maxOuterRadius
        }

        nonisolated func segment(containing radians: Double) -> SunburstSegment? {
            guard !segments.isEmpty else { return nil }

            var lowerBound = 0
            var upperBound = segments.count
            while lowerBound < upperBound {
                let midpoint = lowerBound + ((upperBound - lowerBound) / 2)
                if segments[midpoint].startAngle.radians <= radians {
                    lowerBound = midpoint + 1
                } else {
                    upperBound = midpoint
                }
            }

            let candidate = segments[max(lowerBound - 1, 0)]
            guard radians >= candidate.startAngle.radians,
                  radians <= candidate.endAngle.radians else {
                return nil
            }
            return candidate
        }
    }
}
