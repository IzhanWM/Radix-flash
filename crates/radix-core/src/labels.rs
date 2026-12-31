//! User-facing labels derived from records (Swift `FileNodeRecord.displayName`
//! and `itemKind`).

use crate::record::FileNodeRecord;

/// The name shown for a node. Synthetic nodes keep their archive names
/// ("Excluded & Unattributed", "System & Unattributed"), which are also the
/// English display names.
#[must_use]
pub fn display_name(node: &FileNodeRecord) -> &str {
    &node.name
}

/// What the Kind column tells apart (Swift `FileNodeKindLabel`, same order).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ItemKind {
    SystemData,
    Summarized,
    Alias,
    Package,
    Folder,
    File,
}

impl ItemKind {
    /// How many kinds there are.
    pub const COUNT: usize = 6;
    const ENGLISH_TITLES: [&str; Self::COUNT] =
        ["System Data", "Summarized", "Alias", "Package", "Folder", "File"];

    /// The kind's English name.
    #[must_use]
    pub const fn english_title(self) -> &'static str {
        Self::ENGLISH_TITLES[self as usize]
    }

    /// The kind of `node`.
    #[must_use]
    pub const fn of(node: &FileNodeRecord) -> Self {
        if node.is_synthetic {
            Self::SystemData
        } else if node.is_auto_summarized {
            Self::Summarized
        } else if node.is_symbolic_link {
            Self::Alias
        } else if node.is_package {
            Self::Package
        } else if node.is_directory {
            Self::Folder
        } else {
            Self::File
        }
    }
}

/// The names of the kinds as the app shows them, which searches find and
/// sorting by kind follows.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct KindTitles(pub [String; ItemKind::COUNT]);

impl KindTitles {
    #[must_use]
    pub fn title(&self, kind: ItemKind) -> &str {
        &self.0[kind as usize]
    }
}

/// The English names.
impl Default for KindTitles {
    fn default() -> Self {
        Self(ItemKind::ENGLISH_TITLES.map(str::to_owned))
    }
}
