//! Port of `ChartSpatialSelection.swift`: arrow-key selection between
//! rectangular chart tiles (the treemap). The sunburst's angular version
//! lives with its chart model.

use crate::geometry::Rect;

/// Swift `ChartSpatialSelectionDirection`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChartSpatialSelectionDirection {
    Up,
    Down,
    Left,
    Right,
}

/// Swift `ChartRectangleSelectionCandidate`: a selectable tile on screen.
#[derive(Clone, Debug, PartialEq)]
pub struct ChartRectangleSelectionCandidate {
    pub node_id: String,
    pub frame: Rect,
}

impl ChartRectangleSelectionCandidate {
    #[must_use]
    pub fn new(node_id: impl Into<String>, frame: Rect) -> Self {
        Self {
            node_id: node_id.into(),
            frame,
        }
    }
}

/// Swift `ChartRectangleSpatialSelection.nextNodeID(from:moving:among:)`:
/// the nearest tile strictly beyond the selected one in `direction`, by
/// visible edge distance (cross-axis gap no larger than the forward gap),
/// then by centre alignment. With no selection (or a selection not among
/// the candidates), the tile nearest the edge the movement starts from.
/// `None` at the edge.
#[must_use]
pub fn next_node_id(
    selected_node_id: Option<&str>,
    direction: ChartSpatialSelectionDirection,
    candidates: &[ChartRectangleSelectionCandidate],
) -> Option<String> {
    if candidates.is_empty() {
        return None;
    }
    let Some(current) = selected_node_id
        .and_then(|selected| candidates.iter().find(|candidate| candidate.node_id == selected))
    else {
        return entry_node_id(direction, candidates);
    };

    let mut best: Option<(&ChartRectangleSelectionCandidate, Score)> = None;
    for candidate in candidates
        .iter()
        .filter(|candidate| candidate.node_id != current.node_id)
    {
        let Some(score) = score(current.frame, candidate.frame, direction) else {
            continue;
        };
        if best
            .as_ref()
            .is_some_and(|(_, best_score)| !score.is_less_than(best_score))
        {
            continue;
        }
        best = Some((candidate, score));
    }
    best.map(|(candidate, _)| candidate.node_id.clone())
}

fn entry_node_id(
    direction: ChartSpatialSelectionDirection,
    candidates: &[ChartRectangleSelectionCandidate],
) -> Option<String> {
    // Swift `min(by:)`: the first of equally minimal candidates.
    let mut best: Option<&ChartRectangleSelectionCandidate> = None;
    for candidate in candidates {
        let is_better = best.is_none_or(|best| {
            let (lhs, rhs) = (
                entry_coordinate(candidate.frame, direction),
                entry_coordinate(best.frame, direction),
            );
            if lhs == rhs {
                cross_axis_coordinate(candidate.frame, direction)
                    < cross_axis_coordinate(best.frame, direction)
            } else {
                lhs < rhs
            }
        });
        if is_better {
            best = Some(candidate);
        }
    }
    best.map(|candidate| candidate.node_id.clone())
}

/// Swift `SpatialCandidateScore`, ordered by distance, then alignment.
#[derive(Clone, Copy, Debug)]
struct Score {
    distance_squared: f64,
    cross_axis_distance: f64,
}

impl Score {
    fn is_less_than(&self, other: &Self) -> bool {
        if self.distance_squared == other.distance_squared {
            self.cross_axis_distance < other.cross_axis_distance
        } else {
            self.distance_squared < other.distance_squared
        }
    }
}

fn score(current: Rect, candidate: Rect, direction: ChartSpatialSelectionDirection) -> Option<Score> {
    let forward_gap = directional_gap(current, candidate, direction)?;
    let cross_axis_gap = cross_axis_gap(current, candidate, direction);
    if cross_axis_gap != 0.0 && cross_axis_gap > forward_gap {
        return None;
    }
    Some(Score {
        distance_squared: (forward_gap * forward_gap) + (cross_axis_gap * cross_axis_gap),
        cross_axis_distance: cross_axis_center_distance(current, candidate, direction),
    })
}

fn directional_gap(current: Rect, candidate: Rect, direction: ChartSpatialSelectionDirection) -> Option<f64> {
    use ChartSpatialSelectionDirection::{Down, Left, Right, Up};
    match direction {
        Up => (candidate.max_y() <= current.min_y()).then(|| current.min_y() - candidate.max_y()),
        Down => (candidate.min_y() >= current.max_y()).then(|| candidate.min_y() - current.max_y()),
        Left => (candidate.max_x() <= current.min_x()).then(|| current.min_x() - candidate.max_x()),
        Right => (candidate.min_x() >= current.max_x()).then(|| candidate.min_x() - current.max_x()),
    }
}

fn cross_axis_gap(current: Rect, candidate: Rect, direction: ChartSpatialSelectionDirection) -> f64 {
    use ChartSpatialSelectionDirection::{Down, Left, Right, Up};
    match direction {
        Up | Down => interval_gap(
            (current.min_x(), current.max_x()),
            (candidate.min_x(), candidate.max_x()),
        ),
        Left | Right => interval_gap(
            (current.min_y(), current.max_y()),
            (candidate.min_y(), candidate.max_y()),
        ),
    }
}

fn interval_gap(lhs: (f64, f64), rhs: (f64, f64)) -> f64 {
    if lhs.1 < rhs.0 {
        rhs.0 - lhs.1
    } else if rhs.1 < lhs.0 {
        lhs.0 - rhs.1
    } else {
        0.0
    }
}

fn cross_axis_center_distance(
    current: Rect,
    candidate: Rect,
    direction: ChartSpatialSelectionDirection,
) -> f64 {
    use ChartSpatialSelectionDirection::{Down, Left, Right, Up};
    match direction {
        Up | Down => (candidate.mid_x() - current.mid_x()).abs(),
        Left | Right => (candidate.mid_y() - current.mid_y()).abs(),
    }
}

fn entry_coordinate(frame: Rect, direction: ChartSpatialSelectionDirection) -> f64 {
    use ChartSpatialSelectionDirection::{Down, Left, Right, Up};
    match direction {
        Up => -frame.max_y(),
        Down => frame.min_y(),
        Left => -frame.max_x(),
        Right => frame.min_x(),
    }
}

fn cross_axis_coordinate(frame: Rect, direction: ChartSpatialSelectionDirection) -> f64 {
    use ChartSpatialSelectionDirection::{Down, Left, Right, Up};
    match direction {
        Up | Down => frame.mid_x(),
        Left | Right => frame.mid_y(),
    }
}
