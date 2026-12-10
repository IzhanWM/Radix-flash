//! User-facing labels derived from records (Swift `FileNodeRecord.displayName`
//! and `itemKind`).
//!
//! These are the English strings. Search matches against them, as Swift
//! matches against its localized strings; localization arrives with the app
//! (M6) as a lookup keyed by these values.

use crate::record::FileNodeRecord;

/// The name shown for a node. Synthetic nodes keep their archive names
/// ("Excluded & Unattributed", "System & Unattributed"), which are also the
/// English display names.
#[must_use]
pub fn display_name(node: &FileNodeRecord) -> &str {
    &node.name
}

/// The Kind column label.
#[must_use]
pub const fn item_kind(node: &FileNodeRecord) -> &'static str {
    if node.is_synthetic {
        "System Data"
    } else if node.is_auto_summarized {
        "Summarized"
    } else if node.is_symbolic_link {
        "Alias"
    } else if node.is_package {
        "Package"
    } else if node.is_directory {
        "Folder"
    } else {
        "File"
    }
}
