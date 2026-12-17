//! The file table (Swift `FileBrowserTableView` and its search bar): the
//! focused folder's contents, or whole-scan search results, filtered by
//! text and kind and sorted by any column.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;
use radix_charts::loader::{ChartLayoutError, ChartLayoutLoader};
use radix_core::browser::{
    FileBrowserQuery, FileNodeTableComparator, FileSearchService, ItemKindFilter, SortField, SortOrder,
    filtered_and_sorted_current_contents, visible_nodes,
};
use radix_core::format;
use radix_core::labels::item_kind;
use radix_core::record::FileNodeRecord;
use radix_core::snapshot::ScanSnapshot;

use crate::discard_pile::PileDrag;

/// Swift `FileBrowserModel.searchDebounceDuration`.
const SEARCH_DEBOUNCE: Duration = Duration::from_millis(180);

/// Where the search looks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchScope {
    CurrentFolder,
    EntireScan,
}

/// What the user did in the table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TableAction {
    Select(String),
    /// ⌘-click or ⇧-click: the new selection and its primary item.
    SelectMany(HashSet<String>, String),
    Focus(String),
    /// Show an item from the search results in its folder.
    Reveal(String),
    AddToPile(String),
    /// Reveal the item (by path) in Finder.
    RevealInFinder(String),
}

/// What the rows were computed for.
#[derive(Clone, Debug, PartialEq, Eq)]
struct RowsKey {
    snapshot_id: u128,
    focus_id: String,
    query: FileBrowserQuery,
    scope: SearchScope,
    sort: Vec<FileNodeTableComparator>,
    /// Discard Pile items, hidden from the rows (sorted).
    hidden: Vec<String>,
}

pub struct FileTable {
    query: FileBrowserQuery,
    scope: SearchScope,
    sort: Vec<FileNodeTableComparator>,
    rows: Vec<FileNodeRecord>,
    rows_key: Option<RowsKey>,
    /// A whole-scan search waiting for typing to pause.
    pending_search: Option<(RowsKey, Instant)>,
    /// The whole-scan search running in the background, and its key.
    search: ChartLayoutLoader<Vec<FileNodeRecord>>,
    searching: Option<RowsKey>,
    search_service: Arc<Mutex<FileSearchService>>,
    /// Focus the search field on the next frame (⌘F, ⇧⌘F).
    focus_search_field: bool,
}

impl std::fmt::Debug for FileTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileTable")
            .field("query", &self.query)
            .field("scope", &self.scope)
            .field("rows", &self.rows.len())
            .finish_non_exhaustive()
    }
}

impl FileTable {
    pub fn new(ctx: egui::Context) -> Self {
        Self {
            query: FileBrowserQuery::default(),
            scope: SearchScope::CurrentFolder,
            sort: vec![FileNodeTableComparator::with_order(
                SortField::AllocatedSize,
                SortOrder::Reverse,
            )],
            rows: Vec::new(),
            rows_key: None,
            pending_search: None,
            search: ChartLayoutLoader::new().with_notify(move || ctx.request_repaint()),
            searching: None,
            search_service: Arc::new(Mutex::new(FileSearchService::new())),
            focus_search_field: false,
        }
    }

    /// Forgets the previous scan's rows and search index.
    pub fn reset(&mut self) {
        self.rows.clear();
        self.rows_key = None;
        self.pending_search = None;
        self.search.cancel_current();
        self.searching = None;
        if let Ok(mut service) = self.search_service.lock() {
            service.prune_indexes(None);
        }
    }

    /// Clears the search and shows the focused folder (Swift
    /// `FileBrowserModel.showCurrentContents`).
    pub fn show_current_contents(&mut self) {
        self.query = FileBrowserQuery::default();
        self.scope = SearchScope::CurrentFolder;
        self.pending_search = None;
    }

    /// Swift "Search Current Contents" and "Search Entire Scan": sets the
    /// scope and focuses the search field.
    pub const fn focus_search(&mut self, scope: SearchScope) {
        self.scope = scope;
        self.focus_search_field = true;
    }

    fn search_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let field = ui.add(
                egui::TextEdit::singleline(&mut self.query.text)
                    .hint_text("Search")
                    .desired_width(200.0),
            );
            if self.focus_search_field {
                field.request_focus();
                self.focus_search_field = false;
            }
            egui::ComboBox::from_id_salt("kind-filter")
                .selected_text(match self.query.item_kind {
                    None => "Any Kind",
                    Some(ItemKindFilter::File) => "Files",
                    Some(ItemKindFilter::Folder) => "Folders",
                    Some(ItemKindFilter::Package) => "Packages",
                })
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.query.item_kind, None, "Any Kind");
                    ui.selectable_value(&mut self.query.item_kind, Some(ItemKindFilter::File), "Files");
                    ui.selectable_value(&mut self.query.item_kind, Some(ItemKindFilter::Folder), "Folders");
                    ui.selectable_value(
                        &mut self.query.item_kind,
                        Some(ItemKindFilter::Package),
                        "Packages",
                    );
                });
            ui.selectable_value(&mut self.scope, SearchScope::CurrentFolder, "This Folder");
            ui.selectable_value(&mut self.scope, SearchScope::EntireScan, "Entire Scan");
            if self.query.is_active() && ui.small_button("Clear").clicked() {
                self.query = FileBrowserQuery::default();
            }
        });
    }

    /// Recomputes the rows when the folder, query, scope or sort changed.
    fn update_rows(
        &mut self,
        ui: &egui::Ui,
        snapshot: &Arc<ScanSnapshot>,
        focus_id: &str,
        hidden_ids: &HashSet<String>,
    ) {
        let mut hidden: Vec<String> = hidden_ids.iter().cloned().collect();
        hidden.sort_unstable();
        let key = RowsKey {
            snapshot_id: snapshot.id,
            focus_id: focus_id.to_owned(),
            query: self.query.clone(),
            scope: if self.query.is_active() {
                self.scope
            } else {
                SearchScope::CurrentFolder
            },
            sort: self.sort.clone(),
            hidden,
        };

        if let Some(outcome) = self.search.poll()
            && let Some(searched) = self.searching.take()
            && let radix_charts::loader::ChartLayoutOutcome::Success(rows) = outcome
        {
            self.rows = rows;
            self.rows_key = Some(searched);
        }
        if self.rows_key.as_ref() == Some(&key) || self.searching.as_ref() == Some(&key) {
            return;
        }

        if key.scope == SearchScope::CurrentFolder {
            self.pending_search = None;
            self.search.cancel_current();
            self.searching = None;
            let children: Vec<FileNodeRecord> = snapshot
                .tree_store
                .children(Some(focus_id))
                .into_iter()
                .cloned()
                .collect();
            // Swift hides Discard Pile items from the folder view.
            let children = visible_nodes(children, hidden_ids, Some(&snapshot.tree_store), || Ok(()))
                .unwrap_or_default();
            if let Ok(rows) = filtered_and_sorted_current_contents(
                children,
                &key.query,
                &key.sort,
                Some(&snapshot.tree_store),
                || Ok(()),
            ) {
                self.rows = rows;
                self.rows_key = Some(key);
            }
            return;
        }

        // Whole-scan search: wait for typing to pause, then search in the
        // background (Swift debounces text queries by 180 ms).
        let now = Instant::now();
        let ready_at = match &self.pending_search {
            Some((pending, ready_at)) if *pending == key => *ready_at,
            _ => {
                let delay = if key.query.has_text() {
                    SEARCH_DEBOUNCE
                } else {
                    Duration::ZERO
                };
                self.pending_search = Some((key.clone(), now + delay));
                now + delay
            }
        };
        if now < ready_at {
            ui.ctx().request_repaint_after(ready_at - now);
            return;
        }
        self.pending_search = None;
        let snapshot = Arc::clone(snapshot);
        let service = Arc::clone(&self.search_service);
        let query = key.query.clone();
        let sort = key.sort.clone();
        let hidden_ids = hidden_ids.clone();
        self.search.start(move |check| {
            let mut service = service
                .lock()
                .map_err(|_| ChartLayoutError::Failed("search unavailable".to_owned()))?;
            Ok(service.search(
                snapshot.id,
                &snapshot.tree_store,
                &query,
                &sort,
                &hidden_ids,
                check,
            )?)
        });
        self.searching = Some(key);
    }

    fn toggle_sort(&mut self, field: SortField) {
        let order = match self.sort.first() {
            Some(current) if current.field == field => match current.order {
                SortOrder::Forward => SortOrder::Reverse,
                SortOrder::Reverse => SortOrder::Forward,
            },
            // Sizes, counts and dates read best largest or newest first.
            _ if matches!(field, SortField::Name | SortField::ItemKind) => SortOrder::Forward,
            _ => SortOrder::Reverse,
        };
        self.sort = vec![FileNodeTableComparator::with_order(field, order)];
    }

    /// Draws the search bar and table; returns what the user did.
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        snapshot: &Arc<ScanSnapshot>,
        focus_id: &str,
        selected_id: Option<&str>,
        selected_ids: &HashSet<String>,
        hidden_ids: &HashSet<String>,
    ) -> Option<TableAction> {
        self.search_bar(ui);
        self.update_rows(ui, snapshot, focus_id, hidden_ids);
        let is_search = self.query.is_active() && self.scope == SearchScope::EntireScan;
        if self.searching.is_some() || self.pending_search.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Searching…");
            });
        } else if self.query.is_active() {
            ui.label(egui::RichText::new(format!("{} matches", self.rows.len())).weak());
        }

        let mut action = None;
        let row_height =
            ui.text_style_height(&egui::TextStyle::Body) * if is_search { 2.2 } else { 1.0 } + 6.0;
        let columns = [
            ("Name", SortField::Name),
            ("Allocated", SortField::AllocatedSize),
            ("Kind", SortField::ItemKind),
            ("Files", SortField::DescendantFileCount),
            ("Modified", SortField::LastModified),
        ];
        let sort = self.sort.first().copied();
        let mut clicked_header = None;
        let rows = &self.rows;
        let store = &snapshot.tree_store;
        let header_height = ui_header_height(ui);
        egui_extras::TableBuilder::new(ui)
            .striped(true)
            .sense(egui::Sense::click_and_drag())
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .column(egui_extras::Column::remainder().at_least(160.0).clip(true))
            .column(egui_extras::Column::auto().at_least(72.0))
            .column(egui_extras::Column::auto().at_least(64.0))
            .column(egui_extras::Column::auto().at_least(48.0))
            .column(egui_extras::Column::auto().at_least(150.0))
            .header(header_height, |mut header| {
                for (title, field) in columns {
                    header.col(|ui| {
                        let arrow = match sort {
                            Some(current) if current.field == field => match current.order {
                                SortOrder::Forward => " ▲",
                                SortOrder::Reverse => " ▼",
                            },
                            _ => "",
                        };
                        if ui
                            .add(
                                egui::Button::new(egui::RichText::new(format!("{title}{arrow}")).strong())
                                    .frame(false),
                            )
                            .clicked()
                        {
                            clicked_header = Some(field);
                        }
                    });
                }
            })
            .body(|body| {
                body.rows(row_height, rows.len(), |mut row| {
                    let node = &rows[row.index()];
                    row.set_selected(selected_ids.contains(&node.id));
                    row.col(|ui| {
                        if is_search {
                            ui.vertical(|ui| {
                                cell(ui, &node.name);
                                let parent = store.parent_id(&node.id).unwrap_or_default();
                                ui.add(
                                    egui::Label::new(egui::RichText::new(parent).small().weak()).truncate(),
                                );
                            });
                        } else {
                            cell(ui, &node.name);
                        }
                    });
                    row.col(|ui| {
                        cell(ui, &format::size(node.allocated_size));
                    });
                    row.col(|ui| {
                        cell(ui, item_kind(node));
                    });
                    row.col(|ui| {
                        if node.is_directory {
                            cell(ui, &node.descendant_file_count.to_string());
                        }
                    });
                    row.col(|ui| {
                        if node.last_modified.is_some() {
                            cell(ui, &format::date(node.last_modified));
                        }
                    });
                    let response = row.response();
                    // Rows drag to the Discard Pile: the whole selection when
                    // the row is in it, else just the row.
                    if response.drag_started() {
                        let ids = if selected_ids.contains(&node.id) {
                            selected_ids.iter().cloned().collect()
                        } else {
                            vec![node.id.clone()]
                        };
                        egui::DragAndDrop::set_payload(&response.ctx, PileDrag(ids));
                    }
                    if response.double_clicked() && node.is_directory {
                        action = Some(TableAction::Focus(node.id.clone()));
                    } else if response.double_clicked() && is_search {
                        action = Some(TableAction::Reveal(node.id.clone()));
                    } else if response.clicked() {
                        let modifiers = response.ctx.input(|input| input.modifiers);
                        action = Some(click_selection(
                            rows,
                            row.index(),
                            selected_id,
                            selected_ids,
                            modifiers,
                        ));
                    }
                    response.context_menu(|ui| {
                        if ui.button("Add to Discard Pile").clicked() {
                            action = Some(TableAction::AddToPile(node.id.clone()));
                            ui.close();
                        }
                        ui.separator();
                        // Swift `FileNodeActionAvailability`: saved scans
                        // only reveal and copy where their paths allow it.
                        let live = !node.is_synthetic && snapshot.source.allows_live_path_actions();
                        if ui
                            .add_enabled(live, egui::Button::new("Reveal in Finder"))
                            .clicked()
                        {
                            action = Some(TableAction::RevealInFinder(node.path.clone()));
                            ui.close();
                        }
                        let copyable = !node.is_synthetic && snapshot.source.allows_archived_path_copy();
                        if ui.add_enabled(copyable, egui::Button::new("Copy Path")).clicked() {
                            ui.ctx().copy_text(node.path.clone());
                            ui.close();
                        }
                    });
                });
            });
        if let Some(field) = clicked_header {
            self.toggle_sort(field);
        }
        action
    }
}

/// What a click on `rows[index]` selects: ⌘ toggles the row, ⇧ extends
/// the selection from the primary row to it (Finder-style), and a plain
/// click selects only the row.
fn click_selection(
    rows: &[FileNodeRecord],
    index: usize,
    primary: Option<&str>,
    selected: &HashSet<String>,
    modifiers: egui::Modifiers,
) -> TableAction {
    let id = rows[index].id.clone();
    if modifiers.command {
        let mut ids = selected.clone();
        if !ids.remove(&id) {
            ids.insert(id.clone());
        }
        return if ids.is_empty() {
            TableAction::Select(id)
        } else {
            let primary = if ids.contains(&id) {
                id
            } else {
                primary
                    .filter(|primary| ids.contains(*primary))
                    .map_or_else(|| ids.iter().next().cloned().unwrap_or_default(), str::to_owned)
            };
            TableAction::SelectMany(ids, primary)
        };
    }
    if modifiers.shift
        && let Some(anchor) = primary.and_then(|primary| rows.iter().position(|row| row.id == primary))
    {
        let (start, end) = if anchor <= index {
            (anchor, index)
        } else {
            (index, anchor)
        };
        let mut ids = selected.clone();
        ids.extend(rows[start..=end].iter().map(|row| row.id.clone()));
        // The anchor stays the primary item, so further ⇧-clicks extend
        // from it.
        return TableAction::SelectMany(ids, rows[anchor].id.clone());
    }
    TableAction::Select(id)
}

/// A one-line cell that truncates instead of wrapping.
fn cell(ui: &mut egui::Ui, text: &str) {
    ui.add(egui::Label::new(text).truncate());
}

fn ui_header_height(ui: &egui::Ui) -> f32 {
    ui.text_style_height(&egui::TextStyle::Body) + 8.0
}

#[cfg(test)]
mod click_tests {
    use super::*;

    fn modifiers(command: bool, shift: bool) -> egui::Modifiers {
        egui::Modifiers {
            command,
            shift,
            ..egui::Modifiers::NONE
        }
    }

    fn ids(values: &[&str]) -> HashSet<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    fn select_many(
        rows: &[FileNodeRecord],
        index: usize,
        primary: Option<&str>,
        selected: &[&str],
        command: bool,
        shift: bool,
    ) -> TableAction {
        click_selection(rows, index, primary, &ids(selected), modifiers(command, shift))
    }

    #[test]
    fn clicks_select_toggle_and_extend() {
        let rows: Vec<FileNodeRecord> = ["/a", "/b", "/c", "/d"]
            .iter()
            .map(|path| {
                FileNodeRecord::new(radix_core::record::RecordSpec {
                    id: (*path).to_owned(),
                    path: (*path).to_owned(),
                    ..radix_core::record::RecordSpec::default()
                })
            })
            .collect();
        assert_eq!(
            select_many(&rows, 1, Some("/a"), &["/a"], false, false),
            TableAction::Select("/b".into())
        );
        assert_eq!(
            select_many(&rows, 2, Some("/a"), &["/a"], true, false),
            TableAction::SelectMany(ids(&["/a", "/c"]), "/c".into())
        );
        assert_eq!(
            select_many(&rows, 2, Some("/c"), &["/a", "/c"], true, false),
            TableAction::SelectMany(ids(&["/a"]), "/a".into())
        );
        assert_eq!(
            select_many(&rows, 3, Some("/b"), &["/b"], false, true),
            TableAction::SelectMany(ids(&["/b", "/c", "/d"]), "/b".into())
        );
        assert_eq!(
            select_many(&rows, 0, Some("/c"), &["/c"], false, true),
            TableAction::SelectMany(ids(&["/a", "/b", "/c"]), "/c".into())
        );
    }
}
