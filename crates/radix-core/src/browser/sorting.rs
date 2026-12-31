use std::cmp::Ordering;

use crate::browser::results::package_contents_are_hidden;
use crate::record::{FileNodeRecord, Timestamp};

/// A sortable table column.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SortField {
    Name,
    AllocatedSize,
    ItemKind,
    DescendantFileCount,
    LastModified,
}

/// Ascending (`Forward`) or descending (`Reverse`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SortOrder {
    #[default]
    Forward,
    Reverse,
}

/// One sort descriptor of the browser table (Swift `FileNodeTableComparator`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FileNodeTableComparator {
    pub field: SortField,
    pub order: SortOrder,
}

impl FileNodeTableComparator {
    /// A forward descriptor for `field`.
    #[must_use]
    pub const fn new(field: SortField) -> Self {
        Self {
            field,
            order: SortOrder::Forward,
        }
    }

    /// A descriptor with an explicit order.
    #[must_use]
    pub const fn with_order(field: SortField, order: SortOrder) -> Self {
        Self { field, order }
    }
}

impl SortOrder {
    /// `result`, reversed for [`SortOrder::Reverse`].
    #[must_use]
    pub const fn apply(self, result: Ordering) -> Ordering {
        match self {
            Self::Forward => result,
            Self::Reverse => result.reverse(),
        }
    }
}

pub(crate) fn displayed_file_count(
    node: &FileNodeRecord,
    store: Option<&crate::store::FileTreeStore>,
) -> i64 {
    if package_contents_are_hidden(node, store) {
        0
    } else {
        node.descendant_file_count
    }
}

/// Missing dates sort first.
pub(crate) fn compare_optional_dates(lhs: Option<Timestamp>, rhs: Option<Timestamp>) -> Ordering {
    match (lhs, rhs) {
        (Some(lhs), Some(rhs)) => lhs
            .since_reference_date
            .partial_cmp(&rhs.since_reference_date)
            .unwrap_or(Ordering::Equal),
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
    }
}
