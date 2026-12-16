//! Go to Path (⇧⌘G): type a path in the scan, completed from the scanned
//! tree with Tab, like Swift `GoToPathSheet`.

use std::sync::Arc;

use eframe::egui;
use egui::text::{CCursor, CCursorRange, LayoutJob, TextFormat};
use radix_core::record::FileNodeRecord;
use radix_core::snapshot::ScanSnapshot;
use radix_scan::path_resolver::{CompletionMatch, ScanPathResolver};
use unicode_segmentation::UnicodeSegmentation;

/// Swift `ScanPathResolver.completions(limit:)`'s default.
const COMPLETION_LIMIT: usize = 8;
/// Swift `GoToPathSheet`'s size.
const SHEET_WIDTH: f32 = 520.0;
const LIST_HEIGHT: f32 = 212.0;
const ROW_HEIGHT: f32 = 24.0;

/// One completion row.
#[derive(Debug, Clone)]
struct Completion {
    id: String,
    /// What accepting it puts in the field (directories end in `/`).
    path: String,
    components: Vec<String>,
    matched: Option<CompletionMatch>,
}

/// The completions for one input, with the selected row (Swift
/// `CompletionBatch`).
#[derive(Debug, Default)]
struct CompletionBatch {
    input: String,
    rows: Vec<Completion>,
    selected: Option<usize>,
}

impl CompletionBatch {
    fn new(input: String, rows: Vec<Completion>, preferred: Option<&str>) -> Self {
        let selected = preferred
            .and_then(|id| rows.iter().position(|row| row.id == id))
            .or_else(|| (!rows.is_empty()).then_some(0));
        Self {
            input,
            rows,
            selected,
        }
    }

    fn selected_id(&self) -> Option<&str> {
        self.selected.map(|index| self.rows[index].id.as_str())
    }
}

/// Where Go to Path took the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoToPathAction {
    /// Focus a directory whose contents are shown.
    Focus(String),
    /// Select a file (or a folder without shown contents) in its parent.
    Reveal(String),
}

/// What a key press in the path field asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Command {
    MoveSelection(isize),
    Complete,
    Submit,
    Cancel,
}

/// The open sheet.
struct Sheet {
    snapshot: Arc<ScanSnapshot>,
    base_id: String,
    path: String,
    batch: CompletionBatch,
    shows_error: bool,
    /// Move the caret to the end of the field on the next frame.
    caret_to_end: bool,
    focus: bool,
}

impl Sheet {
    fn resolver(&self) -> ScanPathResolver<'_> {
        ScanPathResolver::new(
            &self.snapshot.tree_store,
            std::iter::empty::<&str>(),
            Some(&self.base_id),
        )
    }

    fn has_current_completions(&self) -> bool {
        self.batch.input == self.path
    }

    /// Recomputes the completions when the input changed. Completion only
    /// walks one directory's children, so it runs on the UI thread.
    fn refresh_completions(&mut self) {
        if self.has_current_completions() {
            return;
        }
        self.shows_error = false;
        let input = self.path.clone();
        let rows = if input.is_empty() {
            Vec::new()
        } else {
            let resolver = self.resolver();
            resolver
                .completions(&input, COMPLETION_LIMIT, &mut || Ok(()))
                .unwrap_or_default()
                .into_iter()
                .map(|node| completion(&resolver, &input, node))
                .collect()
        };
        let preferred = self.batch.selected_id().map(str::to_owned);
        self.batch = CompletionBatch::new(input, rows, preferred.as_deref());
    }

    fn move_selection(&mut self, offset: isize) {
        if !self.has_current_completions() || self.batch.rows.is_empty() {
            return;
        }
        let last = self.batch.rows.len() - 1;
        let next = match self.batch.selected {
            Some(index) => index.saturating_add_signed(offset).min(last),
            None if offset > 0 => 0,
            None => last,
        };
        self.batch.selected = Some(next);
    }

    /// Puts the completion at `index` in the field.
    fn accept(&mut self, index: usize) -> bool {
        if !self.has_current_completions() || index >= self.batch.rows.len() {
            return false;
        }
        self.batch.selected = Some(index);
        self.path.clone_from(&self.batch.rows[index].path);
        self.caret_to_end = true;
        true
    }

    fn complete(&mut self) {
        if self.has_current_completions() {
            self.accept(self.batch.selected.unwrap_or(0));
        }
    }

    /// Resolves the selected completion, or the typed path (Swift
    /// `AppModel.goToPath`).
    fn submit(&mut self) -> Option<GoToPathAction> {
        let input = self
            .has_current_completions()
            .then(|| {
                self.batch
                    .selected
                    .map(|index| self.batch.rows[index].path.clone())
            })
            .flatten()
            .unwrap_or_else(|| self.path.clone());
        let resolver = self.resolver();
        let action = resolver
            .resolve(&input, &mut || Ok(()))
            .ok()
            .flatten()
            .map(|node| navigation(&self.snapshot, node));
        self.shows_error = action.is_none();
        action
    }

    fn clear(&mut self) {
        self.path.clear();
        self.batch = CompletionBatch::default();
        self.shows_error = false;
        self.caret_to_end = true;
    }
}

fn completion(resolver: &ScanPathResolver<'_>, input: &str, node: &FileNodeRecord) -> Completion {
    Completion {
        id: node.id.clone(),
        path: ScanPathResolver::completion_path(node),
        components: node
            .path
            .split('/')
            .filter(|component| !component.is_empty())
            .map(str::to_owned)
            .collect(),
        matched: resolver.completion_match(input, node),
    }
}

/// Focus a directory with shown contents; reveal anything else.
fn navigation(snapshot: &ScanSnapshot, node: &FileNodeRecord) -> GoToPathAction {
    let store = &snapshot.tree_store;
    let has_children = store.contains_children(Some(&node.id));
    // Swift `FileBrowserPackageContents.areHidden`.
    let package_contents_hidden = node.is_package
        && node.is_directory
        && !node.is_auto_summarized
        && (node.descendant_file_count > 0 || node.allocated_size > 0 || node.logical_size > 0)
        && !has_children;
    let contents_unavailable = package_contents_hidden || (node.is_auto_summarized && !has_children);
    if node.is_directory && !contents_unavailable {
        GoToPathAction::Focus(node.id.clone())
    } else {
        GoToPathAction::Reveal(node.id.clone())
    }
}

/// The Go to Path sheet; closed until [`GoToPath::open`].
#[derive(Default)]
pub struct GoToPath {
    sheet: Option<Sheet>,
}

impl std::fmt::Debug for GoToPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GoToPath")
            .field("is_open", &self.sheet.is_some())
            .finish_non_exhaustive()
    }
}

impl GoToPath {
    /// Opens the sheet at `base_id`'s path, where relative input starts.
    pub fn open(&mut self, snapshot: Arc<ScanSnapshot>, base_id: &str) {
        let base_id = base_id.to_owned();
        let path = ScanPathResolver::new(&snapshot.tree_store, std::iter::empty::<&str>(), Some(&base_id))
            .initial_path();
        self.sheet = Some(Sheet {
            snapshot,
            base_id,
            path,
            batch: CompletionBatch::default(),
            shows_error: false,
            caret_to_end: true,
            focus: true,
        });
    }

    #[must_use]
    pub const fn is_open(&self) -> bool {
        self.sheet.is_some()
    }

    /// Draws the sheet. It closes itself when the scan it was opened for is
    /// replaced, when cancelled, and after a successful go.
    pub fn show(&mut self, ctx: &egui::Context, current: &Arc<ScanSnapshot>) -> Option<GoToPathAction> {
        let sheet = self.sheet.as_mut()?;
        if !Arc::ptr_eq(&sheet.snapshot, current) {
            self.sheet = None;
            return None;
        }
        sheet.refresh_completions();

        let field_id = egui::Id::unique("go-to-path-field");
        // Every key press counts, even several in one frame.
        let mut commands = Vec::new();
        if ctx.memory(|memory| memory.has_focus(field_id)) {
            ctx.input_mut(|input| {
                input.events.retain(|event| {
                    let egui::Event::Key {
                        key,
                        pressed: true,
                        modifiers,
                        ..
                    } = event
                    else {
                        return true;
                    };
                    let command = match key {
                        _ if !modifiers.is_none() => None,
                        egui::Key::ArrowUp => Some(Command::MoveSelection(-1)),
                        egui::Key::ArrowDown => Some(Command::MoveSelection(1)),
                        egui::Key::Tab => Some(Command::Complete),
                        egui::Key::Enter => Some(Command::Submit),
                        egui::Key::Escape => Some(Command::Cancel),
                        _ => None,
                    };
                    commands.extend(command);
                    command.is_none()
                });
            });
        }

        let mut clicked_row = None;
        let mut double_clicked_row = None;
        let mut clear_or_cancel = false;
        let modal = egui::Modal::new(egui::Id::unique("go-to-path")).show(ctx, |ui| {
            ui.set_width(SHEET_WIDTH);
            ui.horizontal(|ui| {
                let clear_width = 28.0;
                let field = egui::TextEdit::singleline(&mut sheet.path)
                    .id(field_id)
                    .hint_text("Go to Path")
                    .font(egui::TextStyle::Heading)
                    .frame(egui::Frame::NONE)
                    .desired_width(ui.available_width() - clear_width);
                let response = ui.add(field);
                if sheet.focus {
                    response.request_focus();
                    sheet.focus = false;
                }
                if sheet.caret_to_end {
                    if let Some(mut state) = egui::TextEdit::load_state(ui.ctx(), field_id) {
                        let end = CCursor::new(sheet.path.chars().count());
                        state.cursor.set_char_range(Some(CCursorRange::one(end)));
                        state.store(ui.ctx(), field_id);
                    }
                    sheet.caret_to_end = false;
                }
                let label = if sheet.path.is_empty() { "Cancel" } else { "Clear" };
                if ui.small_button("✕").on_hover_text(label).clicked() {
                    clear_or_cancel = true;
                }
            });
            ui.separator();
            if sheet.shows_error {
                ui.colored_label(
                    ui.visuals().error_fg_color,
                    "This path is not available in the current scan.",
                );
                ui.add_space(4.0);
            }
            let current = sheet.has_current_completions();
            egui::ScrollArea::vertical()
                .max_height(LIST_HEIGHT)
                .min_scrolled_height(LIST_HEIGHT)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for (index, row) in sheet.batch.rows.iter().enumerate() {
                        let selected = sheet.batch.selected == Some(index);
                        let response = completion_row(ui, row, selected, current);
                        if selected && sheet.batch.input == sheet.path {
                            response.scroll_to_me(None);
                        }
                        if response.double_clicked() {
                            double_clicked_row = Some(index);
                        } else if response.clicked() {
                            clicked_row = Some(index);
                        }
                    }
                });
        });

        let mut action = None;
        if let Some(index) = double_clicked_row {
            // Swift: a double click goes there; a single click completes.
            if sheet.accept(index) {
                sheet.refresh_completions();
                action = sheet.submit();
            }
        } else if let Some(index) = clicked_row {
            sheet.accept(index);
            sheet.focus = true;
        }
        let mut cancelled = false;
        for command in &commands {
            // Text typed in the same frame is already in the field.
            sheet.refresh_completions();
            match *command {
                Command::MoveSelection(offset) => sheet.move_selection(offset),
                Command::Complete => sheet.complete(),
                Command::Submit => action = sheet.submit(),
                Command::Cancel => cancelled = true,
            }
            if cancelled || action.is_some() {
                break;
            }
        }
        if cancelled {
            self.sheet = None;
        }
        if let Some(sheet) = self.sheet.as_mut()
            && clear_or_cancel
        {
            if sheet.path.is_empty() {
                self.sheet = None;
            } else {
                sheet.clear();
                sheet.focus = true;
            }
        }
        if modal.should_close() && commands.is_empty() {
            self.sheet = None;
        }
        if action.is_some() {
            self.sheet = None;
        }
        action
    }
}

/// A completion as "ancestor › ancestor › name", with the typed prefix in
/// the strong colour.
fn completion_row(ui: &mut egui::Ui, row: &Completion, selected: bool, current: bool) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), ROW_HEIGHT),
        if current {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        },
    );
    let visuals = ui.visuals();
    if selected {
        ui.painter()
            .rect_filled(rect.shrink2(egui::vec2(2.0, 1.0)), 6.0, visuals.selection.bg_fill);
    } else if response.hovered() {
        ui.painter().rect_filled(
            rect.shrink2(egui::vec2(2.0, 1.0)),
            6.0,
            visuals.widgets.hovered.weak_bg_fill,
        );
    }
    let font = egui::TextStyle::Body.resolve(ui.style());
    let primary = if selected {
        visuals.selection.stroke.color
    } else {
        visuals.text_color()
    };
    let secondary = if selected {
        primary
    } else {
        visuals.weak_text_color()
    };
    let strong = if selected {
        primary
    } else {
        visuals.strong_text_color()
    };

    let mut job = LayoutJob::default();
    let last = row.components.len().saturating_sub(1);
    for (index, component) in row.components.iter().enumerate() {
        let base = if index == last { primary } else { secondary };
        if index > 0 {
            let separator = if index == last { "  ›  " } else { " › " };
            job.append(separator, 0.0, TextFormat::simple(font.clone(), secondary));
        }
        let matched = row
            .matched
            .filter(|matched| matched.component_index == index)
            .map_or(0, |matched| {
                component
                    .grapheme_indices(true)
                    .nth(matched.matched_character_count)
                    .map_or(component.len(), |(offset, _)| offset)
            });
        if matched > 0 {
            let mut format = TextFormat::simple(font.clone(), strong);
            format.underline = egui::Stroke::new(1.0, strong);
            job.append(&component[..matched], 0.0, format);
        }
        job.append(&component[matched..], 0.0, TextFormat::simple(font.clone(), base));
    }
    if row.components.is_empty() {
        job.append("/", 0.0, TextFormat::simple(font.clone(), primary));
    }
    job.wrap = egui::text::TextWrapping::truncate_at_width(rect.width() - 20.0);
    let galley = ui.fonts_mut(|fonts| fonts.layout_job(job));
    let position = egui::pos2(rect.left() + 10.0, rect.center().y - galley.size().y / 2.0);
    ui.painter().galley(position, galley, primary);
    response.on_hover_text(&row.path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(ids: &[&str]) -> Vec<Completion> {
        ids.iter()
            .map(|id| Completion {
                id: (*id).to_owned(),
                path: format!("/{id}"),
                components: vec![(*id).to_owned()],
                matched: None,
            })
            .collect()
    }

    #[test]
    fn batch_keeps_the_preferred_selection_when_still_listed() {
        let batch = CompletionBatch::new("a".into(), rows(&["a", "b"]), Some("b"));
        assert_eq!(batch.selected_id(), Some("b"));
        let batch = CompletionBatch::new("a".into(), rows(&["a", "c"]), Some("b"));
        assert_eq!(batch.selected_id(), Some("a"));
        let batch = CompletionBatch::new("a".into(), Vec::new(), Some("b"));
        assert_eq!(batch.selected_id(), None);
    }
}
