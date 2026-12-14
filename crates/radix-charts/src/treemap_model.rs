//! The synchronous core of Swift `TreemapChartModel`: the prepared layout
//! (`TreemapChartLayout`: segments, paint, lookups and hit testing), the
//! rendered state with hover and a layout version, arrow-key selection
//! candidates, and Discard Pile marks.
//!
//! Loading layouts off the main thread, dropping stale results and the
//! readiness state belong to the app shell, which owns the threads; it
//! calls [`TreemapChartModel::apply_layout`] with each finished layout.

use std::collections::{HashMap, HashSet};

use radix_core::Cancelled;
use radix_core::format;
use unicode_segmentation::UnicodeSegmentation;

use crate::color::{Appearance, ColorComponents, treemap_components};
use crate::geometry::{Point, Rect, Size};
use crate::overlay::{DiscardPileVisualizationOverlay, DiscardPileVisualizationOverlayCache};
use crate::source::{DiskMapTreeStore, is_free_space_node_id};
use crate::spatial::{ChartRectangleSelectionCandidate, ChartSpatialSelectionDirection, next_node_id};
use crate::treemap::{TreemapHitTestIndex, TreemapSegment, navigation_rect};

/// Swift `TreemapSegmentPaint`: what drawing a tile needs besides geometry.
#[derive(Clone, Debug, PartialEq)]
pub struct TreemapSegmentPaint {
    pub light_fill: ColorComponents,
    pub dark_fill: ColorComponents,
    pub size_label: String,
    pub label_character_count: usize,
}

/// Swift `TreemapChartLayout`: immutable geometry, paint data and lookup
/// tables, prepared together off the UI thread.
#[derive(Clone, Debug)]
pub struct TreemapChartLayout {
    segments: Vec<TreemapSegment>,
    paint: Vec<TreemapSegmentPaint>,
    index_by_id: HashMap<String, usize>,
    index_by_node_id: HashMap<String, usize>,
    hit_test_index: TreemapHitTestIndex,
}

impl Default for TreemapChartLayout {
    fn default() -> Self {
        Self::empty()
    }
}

impl TreemapChartLayout {
    #[must_use]
    pub fn empty() -> Self {
        Self {
            segments: Vec::new(),
            paint: Vec::new(),
            index_by_id: HashMap::new(),
            index_by_node_id: HashMap::new(),
            hit_test_index: TreemapHitTestIndex::new(Vec::new(), || Ok(()))
                .unwrap_or_else(|_| unreachable!()),
        }
    }

    /// Prepares paint and lookups for `segments`.
    ///
    /// # Errors
    /// [`Cancelled`] when `check` cancels (checked once per segment).
    pub fn new(
        segments: Vec<TreemapSegment>,
        mut check: impl FnMut() -> Result<(), Cancelled>,
    ) -> Result<Self, Cancelled> {
        let mut index_by_id = HashMap::with_capacity(segments.len());
        let mut index_by_node_id = HashMap::with_capacity(segments.len());
        let mut paint = Vec::with_capacity(segments.len());
        let mut size_labels: HashMap<i64, String> = HashMap::new();
        check()?;
        for (index, segment) in segments.iter().enumerate() {
            check()?;
            index_by_id.insert(segment.id.clone(), index);
            if let Some(node_id) = &segment.node_id {
                index_by_node_id.insert(node_id.clone(), index);
            }
            let size_label = size_labels
                .entry(segment.total_size)
                .or_insert_with(|| format::size(segment.total_size))
                .clone();
            paint.push(TreemapSegmentPaint {
                light_fill: treemap_components(&segment.color_token, Appearance::Light),
                dark_fill: treemap_components(&segment.color_token, Appearance::Dark),
                size_label,
                label_character_count: segment.label.graphemes(true).count(),
            });
        }
        let hit_test_index = TreemapHitTestIndex::new(segments.clone(), check)?;
        Ok(Self {
            segments,
            paint,
            index_by_id,
            index_by_node_id,
            hit_test_index,
        })
    }

    #[must_use]
    pub fn segments(&self) -> &[TreemapSegment] {
        &self.segments
    }

    /// Paint for each segment, in segment order.
    #[must_use]
    pub fn paint(&self) -> &[TreemapSegmentPaint] {
        &self.paint
    }

    #[must_use]
    pub fn segment_with_id(&self, id: &str) -> Option<&TreemapSegment> {
        self.index_by_id.get(id).map(|&index| &self.segments[index])
    }

    #[must_use]
    pub fn segment_for_node(&self, node_id: Option<&str>) -> Option<&TreemapSegment> {
        self.index_by_node_id
            .get(node_id?)
            .map(|&index| &self.segments[index])
    }

    /// The deepest tile under `point` in a chart of `size`.
    #[must_use]
    pub fn segment_at(&self, point: Point, size: Size) -> Option<&TreemapSegment> {
        self.hit_test_index.segment_at(point, size)
    }
}

#[derive(Clone, Debug, Default)]
struct SpatialSelectionCache {
    size: Option<Size>,
    candidates: Vec<ChartRectangleSelectionCandidate>,
    entry_candidates: Vec<ChartRectangleSelectionCandidate>,
}

/// Swift `TreemapChartModel` without its asynchronous loading.
#[derive(Clone, Debug, Default)]
pub struct TreemapChartModel {
    layout: TreemapChartLayout,
    hovered_segment_id: Option<String>,
    version: u64,
    spatial_selection_cache: SpatialSelectionCache,
    discard_pile_overlay_cache: DiscardPileVisualizationOverlayCache,
}

impl TreemapChartModel {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces the rendered layout (Swift `apply(_:)`): bumps the version
    /// and clears hover and the arrow-key cache.
    pub fn apply_layout(&mut self, layout: TreemapChartLayout) {
        self.layout = layout;
        self.version += 1;
        self.hovered_segment_id = None;
        self.spatial_selection_cache = SpatialSelectionCache::default();
    }

    #[must_use]
    pub const fn rendered_layout(&self) -> &TreemapChartLayout {
        &self.layout
    }

    #[must_use]
    pub fn rendered_segments(&self) -> &[TreemapSegment] {
        self.layout.segments()
    }

    /// Increases with every applied layout.
    #[must_use]
    pub const fn rendered_layout_version(&self) -> u64 {
        self.version
    }

    #[must_use]
    pub fn hovered_segment_id(&self) -> Option<&str> {
        self.hovered_segment_id.as_deref()
    }

    #[must_use]
    pub fn hovered_segment(&self) -> Option<&TreemapSegment> {
        self.layout.segment_with_id(self.hovered_segment_id.as_deref()?)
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
    pub fn segment_at(&self, point: Point, size: Size) -> Option<&TreemapSegment> {
        self.layout.segment_at(point, size)
    }

    #[must_use]
    pub fn selected_segment(&self, node_id: Option<&str>) -> Option<&TreemapSegment> {
        self.layout.segment_for_node(node_id)
    }

    /// Marks for the rendered tiles, cached per layout and queue state.
    pub fn discard_pile_overlay(
        &mut self,
        queued_root_node_ids: &HashSet<String>,
        moving_to_trash_root_node_ids: &HashSet<String>,
        tree: &DiskMapTreeStore,
    ) -> DiscardPileVisualizationOverlay {
        self.discard_pile_overlay_cache.overlay(
            self.layout.segments(),
            self.version,
            queued_root_node_ids,
            moving_to_trash_root_node_ids,
            tree,
        )
    }

    /// Swift `spatialSelectionNodeID(from:moving:in:excludingMovingToTrashNodeIDs:)`:
    /// the tile an arrow key moves to in a chart of `size`, measured on the
    /// displayed tiles (container headers for containers). Without a rendered
    /// selection, movement enters among the shallowest tiles. Free space and
    /// items moving to the Trash are never chosen.
    pub fn spatial_selection_node_id(
        &mut self,
        selected_node_id: Option<&str>,
        direction: ChartSpatialSelectionDirection,
        size: Size,
        excluding_moving_to_trash_node_ids: &HashSet<String>,
    ) -> Option<String> {
        self.prepare_spatial_selection_cache(size);
        let has_rendered_selection = selected_node_id.is_some_and(|id| {
            !is_free_space_node_id(Some(id))
                && !excluding_moving_to_trash_node_ids.contains(id)
                && self.layout.segment_for_node(Some(id)).is_some()
        });
        let base = if has_rendered_selection {
            &self.spatial_selection_cache.candidates
        } else {
            &self.spatial_selection_cache.entry_candidates
        };
        if excluding_moving_to_trash_node_ids.is_empty() {
            return next_node_id(selected_node_id, direction, base);
        }
        let candidates: Vec<ChartRectangleSelectionCandidate> = base
            .iter()
            .filter(|candidate| !excluding_moving_to_trash_node_ids.contains(&candidate.node_id))
            .cloned()
            .collect();
        next_node_id(selected_node_id, direction, &candidates)
    }

    fn prepare_spatial_selection_cache(&mut self, size: Size) {
        if self.spatial_selection_cache.size == Some(size) {
            return;
        }
        let mut candidates = Vec::with_capacity(self.layout.segments().len());
        let mut entry_candidates = Vec::new();
        let mut minimum_depth: Option<usize> = None;
        for segment in self.layout.segments() {
            let Some(node_id) = segment.node_id.as_deref() else {
                continue;
            };
            if is_free_space_node_id(Some(node_id)) {
                continue;
            }
            let candidate = ChartRectangleSelectionCandidate::new(
                node_id,
                navigation_rect(segment, Rect::from_size(size)),
            );
            candidates.push(candidate.clone());
            match minimum_depth {
                Some(depth) if segment.depth < depth => {
                    minimum_depth = Some(segment.depth);
                    entry_candidates.clear();
                    entry_candidates.push(candidate);
                }
                Some(depth) if segment.depth == depth => entry_candidates.push(candidate),
                Some(_) => {}
                None => {
                    minimum_depth = Some(segment.depth);
                    entry_candidates.push(candidate);
                }
            }
        }
        self.spatial_selection_cache = SpatialSelectionCache {
            size: Some(size),
            candidates,
            entry_candidates,
        };
    }
}
