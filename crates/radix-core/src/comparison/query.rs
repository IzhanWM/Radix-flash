//! Searching, sorting and filtering comparison rows (Swift
//! `ScanComparisonQuery.swift`).

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use crate::browser::{SortOrder, normalize};
use crate::cancel::{Cancelled, check_every_256};
use crate::collation::localized_standard_compare;
use crate::path::has_character_prefix;
use crate::sort::sorted_by_index;
use crate::text::swift_string_cmp;

use super::model::{ScanComparisonChangeKind, ScanComparisonRow};

#[derive(Clone, Debug, PartialEq, Eq)]
struct SearchEntry {
    name: String,
    relative_path: String,
}

/// Normalized row names and paths, built once for repeated searches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanComparisonSearchIndex {
    entry_by_row_id: HashMap<String, SearchEntry>,
}

impl ScanComparisonSearchIndex {
    /// Indexes `rows`.
    ///
    /// # Errors
    /// Returns [`Cancelled`] when `check` does.
    pub fn new(
        rows: &[ScanComparisonRow],
        mut check: impl FnMut() -> Result<(), Cancelled>,
    ) -> Result<Self, Cancelled> {
        check()?;
        let mut entry_by_row_id = HashMap::with_capacity(rows.len());
        for (offset, row) in rows.iter().enumerate() {
            check_every_256(offset, &mut check)?;
            entry_by_row_id.insert(
                row.id.clone(),
                SearchEntry {
                    name: normalize(&row.name),
                    relative_path: normalize(&row.relative_path),
                },
            );
        }
        Ok(Self { entry_by_row_id })
    }

    /// Whether the indexed name or path of `row` contains `normalized_query`.
    #[must_use]
    pub fn row_matches(&self, row: &ScanComparisonRow, normalized_query: &str) -> bool {
        self.entry_by_row_id.get(&row.id).is_some_and(|entry| {
            entry.name.contains(normalized_query) || entry.relative_path.contains(normalized_query)
        })
    }
}

/// A sortable comparison column.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScanComparisonRowField {
    ChangeKind,
    RelativePath,
    BeforeAllocatedSize,
    AfterAllocatedSize,
    Increase,
    Decrease,
    AllocatedDelta,
    AbsoluteAllocatedDelta,
    ItemKind,
}

/// Missing values sort first (Swift `FileNodeSortComparison.compareOptional`).
fn compare_optional(lhs: Option<i64>, rhs: Option<i64>) -> Ordering {
    match (lhs, rhs) {
        (Some(lhs), Some(rhs)) => lhs.cmp(&rhs),
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
    }
}

/// Sorts comparison evidence independently from the service that builds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ScanComparisonRowComparator {
    pub field: ScanComparisonRowField,
    pub order: SortOrder,
}

impl ScanComparisonRowComparator {
    /// Largest absolute change first.
    pub const DEFAULT_ORDER: Self = Self {
        field: ScanComparisonRowField::AbsoluteAllocatedDelta,
        order: SortOrder::Reverse,
    };

    /// The service's row order.
    pub const DEFAULT_SORT_ORDER: [Self; 1] = [Self::DEFAULT_ORDER];

    /// A forward descriptor for `field`.
    #[must_use]
    pub const fn new(field: ScanComparisonRowField) -> Self {
        Self {
            field,
            order: SortOrder::Forward,
        }
    }

    /// A descriptor with an explicit order.
    #[must_use]
    pub const fn with_order(field: ScanComparisonRowField, order: SortOrder) -> Self {
        Self { field, order }
    }

    /// Sorts `rows` stably by `comparators`, then name, path and ID; returns
    /// them unchanged when `comparators` is empty.
    ///
    /// # Errors
    /// Returns [`Cancelled`] when `check` does.
    pub fn sorted(
        rows: Vec<ScanComparisonRow>,
        comparators: &[Self],
        check: impl FnMut() -> Result<(), Cancelled>,
    ) -> Result<Vec<ScanComparisonRow>, Cancelled> {
        if comparators.is_empty() {
            return Ok(rows);
        }
        sorted_by_index(rows, check, |lhs, rhs| {
            if Self::sorts_before(lhs, rhs, comparators) {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        })
    }

    /// Compares two rows by this column.
    #[must_use]
    pub fn compare(&self, lhs: &ScanComparisonRow, rhs: &ScanComparisonRow) -> Ordering {
        let result = match self.field {
            ScanComparisonRowField::ChangeKind => lhs.kind.sort_rank().cmp(&rhs.kind.sort_rank()),
            ScanComparisonRowField::RelativePath => {
                localized_standard_compare(&lhs.relative_path, &rhs.relative_path)
            }
            ScanComparisonRowField::BeforeAllocatedSize => {
                compare_optional(lhs.before_allocated_size, rhs.before_allocated_size)
            }
            ScanComparisonRowField::AfterAllocatedSize => {
                compare_optional(lhs.after_allocated_size, rhs.after_allocated_size)
            }
            ScanComparisonRowField::Increase => {
                lhs.allocated_delta().max(0).cmp(&rhs.allocated_delta().max(0))
            }
            ScanComparisonRowField::Decrease => {
                rhs.allocated_delta().min(0).cmp(&lhs.allocated_delta().min(0))
            }
            ScanComparisonRowField::AllocatedDelta => lhs.allocated_delta().cmp(&rhs.allocated_delta()),
            ScanComparisonRowField::AbsoluteAllocatedDelta => lhs
                .absolute_allocated_delta()
                .cmp(&rhs.absolute_allocated_delta()),
            ScanComparisonRowField::ItemKind => localized_standard_compare(&lhs.item_kind, &rhs.item_kind),
        };
        self.order.apply(result)
    }

    /// Whether `lhs` sorts before `rhs`: the first unequal comparator decides,
    /// then name, relative path, and finally the row ID.
    #[must_use]
    pub fn sorts_before(lhs: &ScanComparisonRow, rhs: &ScanComparisonRow, comparators: &[Self]) -> bool {
        for comparator in comparators {
            match comparator.compare(lhs, rhs) {
                Ordering::Less => return true,
                Ordering::Greater => return false,
                Ordering::Equal => {}
            }
        }
        let fallback = localized_standard_compare(&lhs.name, &rhs.name)
            .then_with(|| localized_standard_compare(&lhs.relative_path, &rhs.relative_path));
        match fallback {
            Ordering::Equal => swift_string_cmp(&lhs.id, &rhs.id) == Ordering::Less,
            other => other == Ordering::Less,
        }
    }
}

/// Filters and orders comparison evidence for table presentation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanComparisonRowQuery {
    pub change_kinds: HashSet<ScanComparisonChangeKind>,
    pub search_text: String,
    pub sort_order: Vec<ScanComparisonRowComparator>,
    /// Limits evidence to one top-level contributor while retaining its full descendant rows.
    pub path_prefix: Option<String>,
}

impl ScanComparisonRowQuery {
    /// A query over every change kind without a path prefix.
    #[must_use]
    pub fn new(search_text: impl Into<String>, sort_order: Vec<ScanComparisonRowComparator>) -> Self {
        Self {
            change_kinds: ScanComparisonChangeKind::all(),
            search_text: search_text.into(),
            sort_order,
            path_prefix: None,
        }
    }

    /// Whether the search text has non-whitespace content.
    #[must_use]
    pub fn has_search_text(&self) -> bool {
        !self.search_text.trim().is_empty()
    }

    /// Whether both queries select the same rows (ignoring sort order).
    #[must_use]
    pub fn has_same_filters(&self, other: &Self) -> bool {
        self.change_kinds == other.change_kinds
            && self.search_text == other.search_text
            && self.path_prefix == other.path_prefix
    }

    /// The rows matching the kinds, path prefix and search text, sorted by
    /// `sort_order` (input order when it is empty).
    ///
    /// # Errors
    /// Returns [`Cancelled`] when `check` does.
    pub fn applying(
        &self,
        rows: &[ScanComparisonRow],
        search_index: Option<&ScanComparisonSearchIndex>,
        mut check: impl FnMut() -> Result<(), Cancelled>,
    ) -> Result<Vec<ScanComparisonRow>, Cancelled> {
        check()?;
        let query = normalize(self.search_text.trim());
        let prefix = self.path_prefix.as_deref().unwrap_or("");
        // Swift's fast path: nothing to filter, so only the sort remains.
        if query.is_empty()
            && prefix.is_empty()
            && self.change_kinds.len() == ScanComparisonChangeKind::ALL_CASES.len()
        {
            if self.sort_order.is_empty() {
                return Ok(rows.to_vec());
            }
            return ScanComparisonRowComparator::sorted(rows.to_vec(), &self.sort_order, &mut check);
        }
        let descendant_prefix = format!("{prefix}/");
        let mut filtered_rows = Vec::with_capacity(rows.len());
        for (offset, row) in rows.iter().enumerate() {
            check_every_256(offset, &mut check)?;
            if !self.change_kinds.contains(&row.kind) {
                continue;
            }
            if !prefix.is_empty()
                && row.relative_path != prefix
                && !has_character_prefix(&row.relative_path, &descendant_prefix)
            {
                continue;
            }
            if query.is_empty() {
                filtered_rows.push(row.clone());
                continue;
            }
            if let Some(search_index) = search_index {
                if search_index.row_matches(row, &query) {
                    filtered_rows.push(row.clone());
                }
                continue;
            }
            if normalize(&row.name).contains(&query) || normalize(&row.relative_path).contains(&query) {
                filtered_rows.push(row.clone());
            }
        }

        check()?;
        if self.sort_order.is_empty() {
            return Ok(filtered_rows);
        }
        let sorted_rows = ScanComparisonRowComparator::sorted(filtered_rows, &self.sort_order, &mut check)?;
        check()?;
        Ok(sorted_rows)
    }
}
