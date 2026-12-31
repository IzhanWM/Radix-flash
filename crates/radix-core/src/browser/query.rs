use crate::browser::search::{node_matches, normalize, query_includes_path};
use crate::labels::KindTitles;
use crate::record::FileNodeRecord;

/// What the user typed and picked in the search field.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct FileBrowserQuery {
    pub text: String,
    pub item_kind: Option<ItemKindFilter>,
    pub allocated_size: Option<AllocatedSizeFilter>,
}

impl FileBrowserQuery {
    /// Whether any criterion is set.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.has_text() || self.item_kind.is_some() || self.allocated_size.is_some()
    }

    /// Whether the text is non-blank.
    #[must_use]
    pub fn has_text(&self) -> bool {
        !self.trimmed_text().is_empty()
    }

    /// The text without surrounding whitespace and newlines.
    #[must_use]
    pub fn trimmed_text(&self) -> &str {
        self.text.trim()
    }

    /// Normalizes the text once for matching many nodes.
    #[must_use]
    pub fn prepared(&self) -> PreparedQuery {
        let trimmed = self.trimmed_text();
        let normalized_text = normalize(trimmed);
        PreparedQuery {
            normalized_path_text: normalized_text.replace('\\', "/"),
            normalized_text,
            includes_path: query_includes_path(trimmed),
            item_kind: self.item_kind,
            allocated_size: self.allocated_size,
        }
    }
}

/// The Kind filter.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ItemKindFilter {
    File,
    Folder,
    Package,
}

impl ItemKindFilter {
    /// The filter class of a node; symlinks and synthetic nodes have none.
    #[must_use]
    pub const fn classification(node: &FileNodeRecord) -> Option<Self> {
        if node.is_symbolic_link || node.is_synthetic {
            None
        } else if node.is_package {
            Some(Self::Package)
        } else if node.is_directory {
            Some(Self::Folder)
        } else {
            Some(Self::File)
        }
    }
}

/// The size filter: a relation to a byte count.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AllocatedSizeFilter {
    pub relation: SizeRelation,
    pub bytes: i64,
}

impl AllocatedSizeFilter {
    /// Whether `allocated_size` satisfies the filter.
    #[must_use]
    pub const fn matches(&self, allocated_size: i64) -> bool {
        match self.relation {
            SizeRelation::GreaterThan => allocated_size > self.bytes,
            SizeRelation::AtLeast => allocated_size >= self.bytes,
            SizeRelation::LessThan => allocated_size < self.bytes,
            SizeRelation::AtMost => allocated_size <= self.bytes,
        }
    }
}

/// How the size filter compares.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SizeRelation {
    GreaterThan,
    AtLeast,
    LessThan,
    AtMost,
}

/// Decimal units offered by the size filter.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SizeUnit {
    Kilobytes,
    Megabytes,
    Gigabytes,
    Terabytes,
}

impl SizeUnit {
    /// All units, smallest first.
    pub const ALL: [Self; 4] = [Self::Kilobytes, Self::Megabytes, Self::Gigabytes, Self::Terabytes];

    /// Fraction digits kept while editing a size.
    pub const EDITING_FRACTION_DIGITS: u32 = 2;
    const EDITING_SCALE: i64 = 10_i64.pow(Self::EDITING_FRACTION_DIGITS);

    /// The unit label.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Kilobytes => "KB",
            Self::Megabytes => "MB",
            Self::Gigabytes => "GB",
            Self::Terabytes => "TB",
        }
    }

    /// Bytes per unit.
    #[must_use]
    pub const fn bytes(self) -> i64 {
        match self {
            Self::Kilobytes => 1_000,
            Self::Megabytes => 1_000_000,
            Self::Gigabytes => 1_000_000_000,
            Self::Terabytes => 1_000_000_000_000,
        }
    }

    /// `value` units in bytes, rounded half away from zero; `None` when
    /// negative, not finite or not representable.
    #[must_use]
    #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
    pub fn byte_count(self, value: f64) -> Option<i64> {
        if !value.is_finite() || value < 0.0 {
            return None;
        }
        let rounded = (value * self.bytes() as f64).round();
        // `Int64(exactly:)`: 2^63 itself is out of range.
        (rounded < 9_223_372_036_854_775_808.0).then_some(rounded as i64)
    }

    /// The largest unit that shows `bytes` exactly with the editing precision.
    #[must_use]
    pub fn best_unit(bytes: i64) -> Self {
        if bytes <= 0 {
            return Self::Megabytes;
        }
        Self::ALL
            .into_iter()
            .rev()
            .find(|unit| bytes >= unit.bytes() && bytes % (unit.bytes() / Self::EDITING_SCALE) == 0)
            .unwrap_or(Self::Kilobytes)
    }
}

/// A query with its text normalized once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedQuery {
    pub normalized_text: String,
    pub normalized_path_text: String,
    pub includes_path: bool,
    pub item_kind: Option<ItemKindFilter>,
    pub allocated_size: Option<AllocatedSizeFilter>,
}

impl PreparedQuery {
    /// Whether there is text to match.
    #[must_use]
    pub fn has_text(&self) -> bool {
        !self.normalized_text.is_empty()
    }

    /// Whether the Kind and size filters accept a node with these values.
    #[must_use]
    pub fn matches_metadata(&self, allocated_size: i64, item_kind: Option<ItemKindFilter>) -> bool {
        if let Some(required) = self.item_kind
            && Some(required) != item_kind
        {
            return false;
        }
        self.allocated_size
            .is_none_or(|filter| filter.matches(allocated_size))
    }

    /// Whether `node` matches every criterion.
    #[must_use]
    pub fn matches(&self, node: &FileNodeRecord, kind_titles: &KindTitles) -> bool {
        self.matches_metadata(node.allocated_size, ItemKindFilter::classification(node))
            && (!self.has_text()
                || node_matches(
                    node,
                    kind_titles,
                    &self.normalized_text,
                    &self.normalized_path_text,
                    self.includes_path,
                ))
    }
}
