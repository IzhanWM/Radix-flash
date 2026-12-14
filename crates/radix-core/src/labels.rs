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

/// Swift `FileNodeRecord.systemImageName`: the SF Symbol for the item.
#[must_use]
pub const fn system_image_name(node: &FileNodeRecord) -> &'static str {
    if node.is_synthetic {
        "internaldrive.fill"
    } else if node.is_symbolic_link {
        "arrowshape.turn.up.right.circle.fill"
    } else if node.is_package {
        "shippingbox.fill"
    } else if node.is_directory {
        "folder.fill"
    } else {
        "doc.fill"
    }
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
