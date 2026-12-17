//! The disk map: lays out the focused folder on a background thread
//! (`radix_charts::loader`), draws the sunburst from a mesh cached per layout
//! and size, draws the treemap tiles, and turns hover, clicks and double
//! clicks into tooltips, selection and focus changes.

use std::collections::HashSet;
use std::sync::Arc;

use eframe::egui;
use radix_charts::color::ColorComponents;
use radix_charts::geometry::{Point, Rect, Size};
use radix_charts::loader::{ChartLayoutError, ChartLayoutLoader, ChartLayoutPipeline};
use radix_charts::overlay::DiscardPileVisualizationOverlayRole;
use radix_charts::source::{
    DiskMapTreeReading, DiskMapTreeStore, is_free_space_node_id, visualization_input,
};
use radix_charts::sunburst::{self, SunburstSegment};
use radix_charts::sunburst_model::{SunburstChartModel, SunburstSelectionRole};
use radix_charts::tooltip::TreemapTooltipContent;
use radix_charts::treemap::{self, display_rect};
use radix_charts::treemap_model::{TreemapChartLayout, TreemapChartModel};
use radix_core::format;
use radix_core::snapshot::ScanSnapshot;

/// The Discard Pile's mark colour.
const PILE_COLOR: egui::Color32 = egui::Color32::from_rgb(255, 149, 0);

/// What the disk map draws (Settings > Disk Maps).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChartSettings {
    pub max_rendered_depth: usize,
    pub show_free_space: bool,
}
/// Treemap layouts are redone when the chart size changes by this much.
const TREEMAP_SIZE_STEP: f32 = 8.0;
/// Angular step of the tessellated sunburst arcs, in radians.
const ARC_STEP: f64 = 0.03;

/// A cached mesh's key: the model's layout version and the size in points.
type MeshKey = (u64, [u32; 2]);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChartKind {
    Sunburst,
    Treemap,
}

impl ChartKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Sunburst => "Sunburst",
            Self::Treemap => "Treemap",
        }
    }
}

/// What the user did in the chart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChartAction {
    Select(String),
    /// ⌘-click: add the item to the selection or take it out.
    ToggleSelect(String),
    Focus(String),
    FocusParent,
}

pub struct ChartView {
    pub kind: ChartKind,
    sunburst_pipeline: ChartLayoutPipeline<Vec<SunburstSegment>>,
    treemap_pipeline: ChartLayoutPipeline<TreemapChartLayout>,
    sunburst: SunburstChartModel,
    treemap: TreemapChartModel,
    requested_layout_id: Option<String>,
    /// The sunburst mesh, keyed by the model's layout version and the size.
    sunburst_mesh: Option<(MeshKey, Arc<egui::Mesh>)>,
    tree: Option<DiskMapTreeStore>,
    settings: ChartSettings,
}

impl std::fmt::Debug for ChartView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChartView")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

fn color32(components: ColorComponents) -> egui::Color32 {
    let [r, g, b] = components.rgb();
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let channel = |value: f64| (value.clamp(0.0, 1.0) * 255.0).round() as u8;
    egui::Color32::from_rgb(channel(r), channel(g), channel(b))
}

fn to_rect(rect: egui::Rect) -> Rect {
    Rect::new(
        f64::from(rect.min.x),
        f64::from(rect.min.y),
        f64::from(rect.width()),
        f64::from(rect.height()),
    )
}

#[allow(clippy::cast_possible_truncation)]
fn to_egui(rect: Rect) -> egui::Rect {
    egui::Rect::from_min_size(
        egui::pos2(rect.x as f32, rect.y as f32),
        egui::vec2(rect.width as f32, rect.height as f32),
    )
}

impl ChartView {
    pub fn new(ctx: egui::Context, settings: ChartSettings) -> Self {
        let sunburst_ctx = ctx.clone();
        Self {
            kind: ChartKind::Sunburst,
            sunburst_pipeline: ChartLayoutPipeline::new(
                ChartLayoutLoader::new().with_notify(move || sunburst_ctx.request_repaint()),
            ),
            treemap_pipeline: ChartLayoutPipeline::new(
                ChartLayoutLoader::new().with_notify(move || ctx.request_repaint()),
            ),
            sunburst: SunburstChartModel::new(),
            treemap: TreemapChartModel::new(),
            requested_layout_id: None,
            sunburst_mesh: None,
            tree: None,
            settings,
        }
    }

    /// Forgets layouts of the previous scan.
    pub fn reset(&mut self) {
        self.sunburst_pipeline.cancel();
        self.treemap_pipeline.cancel();
        self.sunburst = SunburstChartModel::new();
        self.treemap = TreemapChartModel::new();
        self.requested_layout_id = None;
        self.sunburst_mesh = None;
        self.tree = None;
    }

    /// Changes what is drawn; the next frame lays out again.
    pub fn set_settings(&mut self, settings: ChartSettings) {
        self.settings = settings;
    }

    fn layout_id(&self, snapshot: &ScanSnapshot, focus_id: &str, size: egui::Vec2) -> String {
        let base = format!(
            "{:032X}|{focus_id}|{}|free-space:{}",
            snapshot.id,
            self.settings.max_rendered_depth,
            u8::from(self.settings.show_free_space)
        );
        match self.kind {
            ChartKind::Sunburst => format!("sunburst|{base}"),
            ChartKind::Treemap => {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let step = |value: f32| ((value / TREEMAP_SIZE_STEP).round() * TREEMAP_SIZE_STEP) as u32;
                format!("treemap|{base}|{}x{}", step(size.x), step(size.y))
            }
        }
    }

    fn request_layout(&mut self, snapshot: &ScanSnapshot, focus_id: &str, size: egui::Vec2, layout_id: &str) {
        // Swift `DiskMapFreeSpaceVisualization.input`: a volume's root can show
        // the free space recorded at scan time beside what was scanned.
        let focus = snapshot
            .tree_store
            .node_by_id(focus_id)
            .unwrap_or_else(|| snapshot.root());
        let input = visualization_input(snapshot, focus, self.settings.show_free_space);
        let tree = input.tree_store.clone();
        self.tree = Some(input.tree_store);
        let depth = self.settings.max_rendered_depth;
        let focus_id = input.root_node.id.as_str();
        let root_id = focus_id.to_owned();
        match self.kind {
            ChartKind::Sunburst => self.sunburst_pipeline.load(layout_id, move |check| {
                sunburst::segments(&tree, &root_id, depth, sunburst::DEFAULT_MINIMUM_ANGLE, check)
                    .map_err(ChartLayoutError::from)
            }),
            ChartKind::Treemap => {
                let size = Size::new(f64::from(size.x), f64::from(size.y));
                self.treemap_pipeline.load(layout_id, move |check| {
                    let segments = treemap::segments(
                        &tree,
                        &root_id,
                        depth,
                        size,
                        treemap::DEFAULT_MINIMUM_TILE_AREA,
                        &mut *check,
                    )?;
                    Ok(TreemapChartLayout::new(segments, check)?)
                });
            }
        }
        self.requested_layout_id = Some(layout_id.to_owned());
    }

    /// Draws the chart in the available space; returns what the user did.
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        snapshot: &ScanSnapshot,
        focus_id: &str,
        selected_id: Option<&str>,
        queued_ids: &HashSet<String>,
    ) -> Option<ChartAction> {
        if let Some(segments) = self.sunburst_pipeline.poll() {
            self.sunburst.apply_segments(segments);
        }
        if let Some(layout) = self.treemap_pipeline.poll() {
            self.treemap.apply_layout(layout);
        }

        let (response, painter) = ui.allocate_painter(ui.available_size(), egui::Sense::click());
        let rect = response.rect;
        let layout_id = self.layout_id(snapshot, focus_id, rect.size());
        if self.requested_layout_id.as_deref() != Some(layout_id.as_str())
            && rect.width() > 1.0
            && rect.height() > 1.0
        {
            self.request_layout(snapshot, focus_id, rect.size(), &layout_id);
        }
        let presentation = match self.kind {
            ChartKind::Sunburst => self.sunburst_pipeline.presentation(&layout_id),
            ChartKind::Treemap => self.treemap_pipeline.presentation(&layout_id),
        };
        if presentation.shows_failure {
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "The disk map could not be drawn.",
                egui::FontId::proportional(14.0),
                ui.visuals().error_fg_color,
            );
            return None;
        }
        if !presentation.can_use_rendered_layout {
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "Laying out…",
                egui::FontId::proportional(14.0),
                ui.visuals().weak_text_color(),
            );
            return None;
        }
        match self.kind {
            ChartKind::Sunburst => {
                self.show_sunburst(ui, &response, &painter, snapshot, selected_id, queued_ids)
            }
            ChartKind::Treemap => {
                self.show_treemap(ui, &response, &painter, snapshot, selected_id, queued_ids)
            }
        }
    }

    fn sunburst_mesh(&mut self, rect: egui::Rect) -> Arc<egui::Mesh> {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let key: MeshKey = (
            self.sunburst.rendered_layout_version(),
            [rect.width().round() as u32, rect.height().round() as u32],
        );
        if let Some((cached_key, mesh)) = &self.sunburst_mesh
            && *cached_key == key
        {
            return Arc::clone(mesh);
        }
        let size = Size::new(f64::from(rect.width()), f64::from(rect.height()));
        let mut mesh = egui::Mesh::default();
        for (segment, color) in self
            .sunburst
            .rendered_segments()
            .iter()
            .zip(self.sunburst.rendered_colors())
        {
            add_arc(&mut mesh, segment, size, color32(*color));
        }
        let mesh = Arc::new(mesh);
        self.sunburst_mesh = Some((key, Arc::clone(&mesh)));
        mesh
    }

    fn show_sunburst(
        &mut self,
        ui: &egui::Ui,
        response: &egui::Response,
        painter: &egui::Painter,
        snapshot: &ScanSnapshot,
        selected_id: Option<&str>,
        queued_ids: &HashSet<String>,
    ) -> Option<ChartAction> {
        let rect = response.rect;
        let mesh = self.sunburst_mesh(rect);
        let mut placed = (*mesh).clone();
        placed.translate(rect.min.to_vec2());
        painter.add(egui::Shape::mesh(placed));

        let size = Size::new(f64::from(rect.width()), f64::from(rect.height()));
        let outline = |segment: &SunburstSegment, stroke: egui::Stroke| {
            let points: Vec<egui::Pos2> = sunburst::screen_arc(segment, size)
                .outline(ARC_STEP)
                .into_iter()
                .map(|point| to_pos(point) + rect.min.to_vec2())
                .collect();
            painter.add(egui::Shape::closed_line(points, stroke));
        };

        // Discard Pile marks: a veil and outline on marked segments, a thin
        // outline on those that contain marked items.
        if let Some(tree) = &self.tree {
            let marks = self
                .sunburst
                .discard_pile_overlay(queued_ids, &HashSet::new(), tree);
            let mut veil = egui::Mesh::default();
            for segment in self.sunburst.rendered_segments() {
                let role = marks.role_with_aggregate(
                    segment.node_id.as_deref(),
                    segment.is_aggregate.then_some(segment.container_node_id.as_str()),
                );
                match role {
                    Some(
                        DiscardPileVisualizationOverlayRole::QueuedRoot
                        | DiscardPileVisualizationOverlayRole::QueuedDescendant,
                    ) => {
                        add_arc(&mut veil, segment, size, egui::Color32::from_black_alpha(150));
                        outline(segment, egui::Stroke::new(1.5, PILE_COLOR));
                    }
                    Some(DiscardPileVisualizationOverlayRole::ContainsQueuedItem) => {
                        outline(segment, egui::Stroke::new(1.0, PILE_COLOR));
                    }
                    _ => {}
                }
            }
            veil.translate(rect.min.to_vec2());
            painter.add(egui::Shape::mesh(veil));
        }

        let ancestors: HashSet<String> = selected_id
            .map(|id| {
                snapshot
                    .tree_store
                    .path_to(Some(id))
                    .into_iter()
                    .map(|node| node.id.clone())
                    .collect()
            })
            .unwrap_or_default();
        for overlay in self.sunburst.selection_overlay_segments(selected_id, &ancestors) {
            let stroke = match overlay.role {
                SunburstSelectionRole::Selected => {
                    egui::Stroke::new(2.5, ui.visuals().selection.stroke.color)
                }
                SunburstSelectionRole::Ancestor => egui::Stroke::new(1.0, ui.visuals().weak_text_color()),
            };
            outline(&overlay.segment, stroke);
        }

        let pointer = response.hover_pos().map(|position| local_point(position, rect));
        let hovered = pointer
            .and_then(|point| self.sunburst.segment_at(point, size))
            .cloned();
        self.sunburst
            .set_hovered_segment_id(hovered.as_ref().map(|segment| segment.id.clone()));
        if let Some(segment) = &hovered {
            outline(segment, egui::Stroke::new(1.5, ui.visuals().strong_text_color()));
            let root = snapshot
                .tree_store
                .node_by_id(&segment.container_node_id)
                .unwrap_or_else(|| snapshot.root());
            let share = format::percentage(segment.total_size, root.allocated_size)
                .map(|percentage| format!(" · {percentage} of {}", root.name))
                .unwrap_or_default();
            let text = format!("{}\n{}{share}", segment.label, format::size(segment.total_size));
            response.clone().on_hover_text_at_pointer(text);
        }

        let center_radius = self
            .sunburst
            .rendered_segments()
            .iter()
            .filter(|segment| segment.depth == 0)
            .map(|segment| segment.inner_radius)
            .fold(f64::INFINITY, f64::min);
        let in_center = pointer.is_some_and(|point| {
            center_radius.is_finite() && sunburst::center_contains(point, size, center_radius)
        });
        click_action(
            response,
            hovered.as_ref().and_then(|segment| segment.node_id.as_deref()),
            snapshot,
            in_center,
        )
    }

    fn show_treemap(
        &mut self,
        ui: &egui::Ui,
        response: &egui::Response,
        painter: &egui::Painter,
        snapshot: &ScanSnapshot,
        selected_id: Option<&str>,
        queued_ids: &HashSet<String>,
    ) -> Option<ChartAction> {
        let rect = response.rect;
        let frame = to_rect(rect);
        let dark = ui.visuals().dark_mode;
        let label_color = if dark {
            egui::Color32::WHITE
        } else {
            egui::Color32::BLACK
        };
        let font = egui::FontId::proportional(11.0);
        let layout = self.treemap.rendered_layout();
        for (segment, paint) in layout.segments().iter().zip(layout.paint()) {
            let tile = to_egui(display_rect(segment, frame));
            if tile.width() < 0.5 || tile.height() < 0.5 {
                continue;
            }
            let fill = color32(if dark { paint.dark_fill } else { paint.light_fill });
            painter.rect_filled(tile, 2.0, fill);
            if tile.width() > 48.0 && tile.height() > 16.0 {
                let galley = painter.layout_no_wrap(segment.label.clone(), font.clone(), label_color);
                let clip = painter.with_clip_rect(tile.shrink(2.0));
                clip.galley(tile.min + egui::vec2(4.0, 2.0), galley, label_color);
            }
        }
        if let Some(tree) = &self.tree {
            let marks = self
                .treemap
                .discard_pile_overlay(queued_ids, &HashSet::new(), tree);
            for segment in self.treemap.rendered_layout().segments() {
                let tile = to_egui(display_rect(segment, frame));
                let role = marks.role_with_aggregate(
                    segment.node_id.as_deref(),
                    segment.is_aggregate.then_some(segment.container_node_id.as_str()),
                );
                match role {
                    Some(DiscardPileVisualizationOverlayRole::QueuedRoot) => {
                        painter.rect_filled(tile, 2.0, egui::Color32::from_black_alpha(150));
                        painter.rect_stroke(
                            tile,
                            2.0,
                            egui::Stroke::new(2.0, PILE_COLOR),
                            egui::StrokeKind::Inside,
                        );
                    }
                    Some(DiscardPileVisualizationOverlayRole::ContainsQueuedItem) => {
                        painter.rect_stroke(
                            tile,
                            2.0,
                            egui::Stroke::new(1.0, PILE_COLOR),
                            egui::StrokeKind::Inside,
                        );
                    }
                    _ => {}
                }
            }
        }
        if let Some(selected) = self.treemap.selected_segment(selected_id) {
            painter.rect_stroke(
                to_egui(display_rect(selected, frame)),
                2.0,
                egui::Stroke::new(2.5, ui.visuals().selection.stroke.color),
                egui::StrokeKind::Inside,
            );
        }

        let size = Size::new(f64::from(rect.width()), f64::from(rect.height()));
        let pointer = response.hover_pos().map(|position| local_point(position, rect));
        let hovered = pointer
            .and_then(|point| self.treemap.segment_at(point, size))
            .cloned();
        self.treemap
            .set_hovered_segment_id(hovered.as_ref().map(|segment| segment.id.clone()));
        if let (Some(segment), Some(tree)) = (&hovered, &self.tree) {
            painter.rect_stroke(
                to_egui(display_rect(segment, frame)),
                2.0,
                egui::Stroke::new(1.5, ui.visuals().strong_text_color()),
                egui::StrokeKind::Inside,
            );
            let root = tree
                .node(tree.root_id())
                .unwrap_or_else(|| snapshot.root().clone());
            let content = TreemapTooltipContent::new(segment, &root, tree, None);
            response.clone().on_hover_ui_at_pointer(|ui| {
                ui.strong(&content.title);
                ui.label(&content.size_and_significance);
                ui.label(egui::RichText::new(&content.location).weak());
                ui.label(egui::RichText::new(&content.metadata).weak());
            });
        }
        click_action(
            response,
            hovered.as_ref().and_then(|segment| segment.node_id.as_deref()),
            snapshot,
            false,
        )
    }
}

#[allow(clippy::cast_possible_truncation)]
fn to_pos(point: Point) -> egui::Pos2 {
    egui::pos2(point.x as f32, point.y as f32)
}

fn local_point(position: egui::Pos2, rect: egui::Rect) -> Point {
    Point::new(
        f64::from(position.x - rect.min.x),
        f64::from(position.y - rect.min.y),
    )
}

/// Triangulates a sunburst sector into `mesh`: the outline is the outer arc
/// forwards then the inner arc back, so point `i` pairs with `n - 1 - i`.
fn add_arc(mesh: &mut egui::Mesh, segment: &SunburstSegment, size: Size, color: egui::Color32) {
    let outline = sunburst::screen_arc(segment, size).outline(ARC_STEP);
    let half = outline.len() / 2;
    if half < 2 {
        return;
    }
    let base = u32::try_from(mesh.vertices.len()).unwrap_or(u32::MAX);
    for point in &outline {
        mesh.colored_vertex(to_pos(*point), color);
    }
    let last = u32::try_from(outline.len() - 1).unwrap_or(0);
    for index in 0..u32::try_from(half - 1).unwrap_or(0) {
        let (outer, next_outer) = (base + index, base + index + 1);
        let (inner, next_inner) = (base + last - index, base + last - index - 1);
        mesh.add_triangle(outer, next_outer, inner);
        mesh.add_triangle(next_outer, next_inner, inner);
    }
}

/// Click selects, double-click on a folder focuses it, and a click in the
/// sunburst's centre goes up a level.
fn click_action(
    response: &egui::Response,
    node_id: Option<&str>,
    snapshot: &ScanSnapshot,
    in_center: bool,
) -> Option<ChartAction> {
    if in_center && response.clicked() {
        return Some(ChartAction::FocusParent);
    }
    // Free space is drawn but is not an item to select or open.
    let node_id = node_id.filter(|id| !is_free_space_node_id(Some(id)))?;
    if response.double_clicked() {
        let is_directory = snapshot
            .tree_store
            .node_by_id(node_id)
            .is_some_and(|node| node.is_directory);
        return is_directory.then(|| ChartAction::Focus(node_id.to_owned()));
    }
    response.clicked().then(|| {
        if response.ctx.input(|input| input.modifiers.command) {
            ChartAction::ToggleSelect(node_id.to_owned())
        } else {
            ChartAction::Select(node_id.to_owned())
        }
    })
}
