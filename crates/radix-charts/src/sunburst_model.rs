//! The synchronous core of Swift `SunburstChartModel`: the rendered
//! segments with colours, hit testing, hover and a layout version,
//! ring-based arrow-key selection, selection highlight segments, and Discard
//! Pile marks. As with the treemap, loading layouts off the UI thread is the
//! app shell's job; it calls [`SunburstChartModel::apply_segments`].

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};

use radix_core::text::swift_string_cmp;

use crate::color::{ColorComponents, sunburst_components};
use crate::geometry::{Point, Rect, Size};
use crate::overlay::{DiscardPileVisualizationOverlay, DiscardPileVisualizationOverlayCache};
use crate::source::{DiskMapTreeStore, is_free_space_node_id};
use crate::spatial::ChartSpatialSelectionDirection;
use crate::sunburst::{SunburstHitTestIndex, SunburstSegment, SunburstSegmentIndex};

/// Swift `SunburstSelectionRole`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SunburstSelectionRole {
    Ancestor,
    Selected,
}

/// Swift `SunburstSelectionOverlaySegment`: a segment drawn highlighted.
#[derive(Clone, Debug, PartialEq)]
pub struct SunburstSelectionOverlaySegment {
    pub segment: SunburstSegment,
    pub role: SunburstSelectionRole,
}

/// Swift `SunburstSelectionIndex`: each ring's selectable segments in
/// angle order, and where each node sits.
#[derive(Clone, Debug, Default)]
struct SelectionIndex {
    rings_by_depth: BTreeMap<usize, Vec<SunburstSegment>>,
    location_by_node_id: HashMap<String, (usize, usize)>,
    entry_segment: Option<SunburstSegment>,
}

impl SelectionIndex {
    fn new(segment_index: &SunburstSegmentIndex) -> Self {
        let mut rings_by_depth = BTreeMap::new();
        let mut location_by_node_id = HashMap::with_capacity(segment_index.segment_count());
        let mut entry_segment = None;
        for depth in segment_index.depths() {
            let mut ring: Vec<SunburstSegment> = segment_index
                .segments_at_depth(depth)
                .iter()
                .filter(|segment| {
                    segment
                        .node_id
                        .as_deref()
                        .is_some_and(|id| !is_free_space_node_id(Some(id)))
                })
                .cloned()
                .collect();
            ring.sort_by(precedes);
            for (index, segment) in ring.iter().enumerate() {
                if let Some(node_id) = &segment.node_id {
                    location_by_node_id
                        .entry(node_id.clone())
                        .or_insert((depth, index));
                }
            }
            if entry_segment.is_none() {
                entry_segment = ring.first().cloned();
            }
            rings_by_depth.insert(depth, ring);
        }
        Self {
            rings_by_depth,
            location_by_node_id,
            entry_segment,
        }
    }

    fn keyboard_selection(
        &self,
        selected_node_id: Option<&str>,
        direction: ChartSpatialSelectionDirection,
        excluded: &HashSet<String>,
    ) -> Option<&SunburstSegment> {
        let location = selected_node_id
            .filter(|id| !excluded.contains(*id))
            .and_then(|id| self.location_by_node_id.get(id));
        let Some(&(depth, index)) = location else {
            return self.first_available_segment(excluded);
        };
        let Some(ring) = self.rings_by_depth.get(&depth).filter(|ring| index < ring.len()) else {
            return self.first_available_segment(excluded);
        };
        let current = &ring[index];
        match direction {
            ChartSpatialSelectionDirection::Left | ChartSpatialSelectionDirection::Right => {
                if ring.len() <= 1 {
                    return None;
                }
                let count = ring.len();
                (1..count)
                    .map(|offset| {
                        if direction == ChartSpatialSelectionDirection::Left {
                            &ring[(index + count - offset) % count]
                        } else {
                            &ring[(index + offset) % count]
                        }
                    })
                    .find(|candidate| is_available(candidate, excluded))
            }
            ChartSpatialSelectionDirection::Up => current
                .depth
                .checked_sub(1)
                .and_then(|depth| self.segment_at_same_angle(current, depth, excluded)),
            ChartSpatialSelectionDirection::Down => {
                self.segment_at_same_angle(current, current.depth + 1, excluded)
            }
        }
    }

    fn segment_at_same_angle(
        &self,
        current: &SunburstSegment,
        target_depth: usize,
        excluded: &HashSet<String>,
    ) -> Option<&SunburstSegment> {
        const TOLERANCE: f64 = 0.000_000_001;
        let midpoint = (current.start_angle + current.end_angle) / 2.0;
        self.rings_by_depth.get(&target_depth)?.iter().find(|segment| {
            is_available(segment, excluded)
                && midpoint >= segment.start_angle - TOLERANCE
                && midpoint <= segment.end_angle + TOLERANCE
        })
    }

    fn first_available_segment(&self, excluded: &HashSet<String>) -> Option<&SunburstSegment> {
        if excluded.is_empty() {
            return self.entry_segment.as_ref();
        }
        self.rings_by_depth
            .values()
            .find_map(|ring| ring.iter().find(|segment| is_available(segment, excluded)))
    }
}

fn is_available(segment: &SunburstSegment, excluded: &HashSet<String>) -> bool {
    segment.node_id.as_ref().is_some_and(|id| !excluded.contains(id))
}

/// Swift `precedes`: by start angle, then by segment ID.
fn precedes(lhs: &SunburstSegment, rhs: &SunburstSegment) -> Ordering {
    if lhs.start_angle == rhs.start_angle {
        swift_string_cmp(&lhs.id, &rhs.id)
    } else if lhs.start_angle < rhs.start_angle {
        Ordering::Less
    } else {
        Ordering::Greater
    }
}

type SelectionOverlayKey = (Option<String>, Vec<String>);

/// Swift `SunburstChartModel` without its asynchronous loading.
#[derive(Clone, Debug, Default)]
pub struct SunburstChartModel {
    segments: Vec<SunburstSegment>,
    colors: Vec<ColorComponents>,
    hovered_segment_id: Option<String>,
    version: u64,
    segment_index: SunburstSegmentIndex,
    hit_test_index: Option<SunburstHitTestIndex>,
    selection_index: SelectionIndex,
    selection_overlay_cache: Option<(SelectionOverlayKey, Vec<SunburstSelectionOverlaySegment>)>,
    discard_pile_overlay_cache: DiscardPileVisualizationOverlayCache,
}

impl SunburstChartModel {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces the rendered segments (Swift `apply(_:)`).
    pub fn apply_segments(&mut self, segments: Vec<SunburstSegment>) {
        let segment_index = SunburstSegmentIndex::new(segments.clone());
        self.colors = segments
            .iter()
            .map(|segment| sunburst_components(&segment.color_token))
            .collect();
        self.hit_test_index = Some(SunburstHitTestIndex::new(&segment_index));
        self.selection_index = SelectionIndex::new(&segment_index);
        self.segment_index = segment_index;
        self.segments = segments;
        self.version += 1;
        self.hovered_segment_id = None;
        self.selection_overlay_cache = None;
    }

    #[must_use]
    pub fn rendered_segments(&self) -> &[SunburstSegment] {
        &self.segments
    }

    /// Fill colours, in segment order.
    #[must_use]
    pub fn rendered_colors(&self) -> &[ColorComponents] {
        &self.colors
    }

    #[must_use]
    pub const fn rendered_layout_version(&self) -> u64 {
        self.version
    }

    #[must_use]
    pub fn hovered_segment_id(&self) -> Option<&str> {
        self.hovered_segment_id.as_deref()
    }

    #[must_use]
    pub fn hovered_segment(&self) -> Option<&SunburstSegment> {
        self.segment_index.segment(self.hovered_segment_id.as_deref()?)
    }

    /// Sets the hovered segment; `false` when unchanged.
    pub fn set_hovered_segment_id(&mut self, segment_id: Option<String>) -> bool {
        if self.hovered_segment_id == segment_id {
            return false;
        }
        self.hovered_segment_id = segment_id;
        true
    }

    #[must_use]
    pub fn segment_at(&self, point: Point, size: Size) -> Option<&SunburstSegment> {
        self.hit_test_index.as_ref()?.segment_at(point, size)
    }

    /// Swift `keyboardSelection(from:moving:excludingMovingToTrashNodeIDs:)`:
    /// left and right walk the selected ring (wrapping), up and down move to
    /// the ring segment at the same angle. Without a usable selection, the
    /// first available segment of the innermost ring.
    #[must_use]
    pub fn keyboard_selection(
        &self,
        selected_node_id: Option<&str>,
        direction: ChartSpatialSelectionDirection,
        excluding_moving_to_trash_node_ids: &HashSet<String>,
    ) -> Option<&SunburstSegment> {
        self.selection_index.keyboard_selection(
            selected_node_id,
            direction,
            excluding_moving_to_trash_node_ids,
        )
    }

    /// Swift `keyboardSelectionPoint(for:in:)`: the segment's centre on
    /// screen, for revealing it in a zoomed viewport.
    #[must_use]
    pub fn keyboard_selection_point(segment: &SunburstSegment, frame: Rect) -> Point {
        let angle = (segment.start_angle + segment.end_angle) / 2.0 - std::f64::consts::FRAC_PI_2;
        let normalized_radius = (segment.inner_radius + segment.outer_radius) / 2.0;
        let radius = frame.width.min(frame.height) / 2.0;
        Point::new(
            frame.mid_x() + angle.cos() * normalized_radius * radius,
            frame.mid_y() + angle.sin() * normalized_radius * radius,
        )
    }

    /// Swift `selectionOverlaySegments(selectedNodeID:selectedAncestorIDs:)`:
    /// the rendered ancestors in layout order, then the selection; cached
    /// until the selection or the layout changes.
    pub fn selection_overlay_segments(
        &mut self,
        selected_node_id: Option<&str>,
        selected_ancestor_ids: &HashSet<String>,
    ) -> Vec<SunburstSelectionOverlaySegment> {
        let mut sorted_ancestors: Vec<String> = selected_ancestor_ids.iter().cloned().collect();
        sorted_ancestors.sort_unstable();
        let key = (selected_node_id.map(str::to_owned), sorted_ancestors);
        if let Some((cached_key, segments)) = &self.selection_overlay_cache
            && *cached_key == key
        {
            return segments.clone();
        }
        let segments = self.build_selection_overlay(selected_node_id, selected_ancestor_ids);
        self.selection_overlay_cache = Some((key, segments.clone()));
        segments
    }

    fn build_selection_overlay(
        &self,
        selected_node_id: Option<&str>,
        selected_ancestor_ids: &HashSet<String>,
    ) -> Vec<SunburstSelectionOverlaySegment> {
        let Some(selected_node_id) = selected_node_id else {
            return Vec::new();
        };
        let mut ancestors: Vec<(usize, &SunburstSegment)> = selected_ancestor_ids
            .iter()
            .filter(|id| id.as_str() != selected_node_id)
            .filter_map(|id| self.segment_index.indexed_segment(id))
            .collect();
        ancestors.sort_by_key(|(layout_index, _)| *layout_index);
        let mut overlay: Vec<SunburstSelectionOverlaySegment> = ancestors
            .into_iter()
            .map(|(_, segment)| SunburstSelectionOverlaySegment {
                segment: segment.clone(),
                role: SunburstSelectionRole::Ancestor,
            })
            .collect();
        if let Some(selected) = self.segment_index.segment_for_node(selected_node_id) {
            overlay.push(SunburstSelectionOverlaySegment {
                segment: selected.clone(),
                role: SunburstSelectionRole::Selected,
            });
        }
        overlay
    }

    /// Marks for the rendered segments, cached per layout and queue state.
    pub fn discard_pile_overlay(
        &mut self,
        queued_root_node_ids: &HashSet<String>,
        moving_to_trash_root_node_ids: &HashSet<String>,
        tree: &DiskMapTreeStore,
    ) -> DiscardPileVisualizationOverlay {
        self.discard_pile_overlay_cache.overlay(
            &self.segments,
            self.version,
            queued_root_node_ids,
            moving_to_trash_root_node_ids,
            tree,
        )
    }
}
