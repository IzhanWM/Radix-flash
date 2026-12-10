//! File browser queries, search, sorting and result shaping (Swift
//! `FileBrowserQuery`, `FileBrowserSearch`, `FileBrowserSorting`,
//! `FileBrowserResults`).

mod query;
mod results;
mod search;
mod sorting;

pub use query::{
    AllocatedSizeFilter, FileBrowserQuery, ItemKindFilter, PreparedQuery, SizeRelation, SizeUnit,
};
pub use results::{filtered_and_sorted_current_contents, package_contents_are_hidden, sorted, visible_nodes};
pub use search::{
    FileSearchService, SnapshotId, node_matches, normalize, normalize_path_component, query_includes_path,
};
pub use sorting::{FileNodeTableComparator, SortField, SortOrder};
