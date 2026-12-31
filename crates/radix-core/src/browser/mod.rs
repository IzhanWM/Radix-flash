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
pub use results::{TableOrder, folder_contents, package_contents_are_hidden, sorted};
pub use search::{FileSearchService, node_matches, normalize, normalize_path_component, query_includes_path};
pub use sorting::{FileNodeTableComparator, SortField, SortOrder};
