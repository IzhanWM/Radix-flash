//! Which colour each segment gets (Swift `DiskMapColorBranchContext` and
//! `SunburstColorToken`). The app turns a token into the colour itself.

use std::collections::HashMap;

use radix_core::cancel::Cancelled;

use crate::source::is_capacity_node_id;

/// Everything the app needs to colour one segment.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ColorToken {
    pub branch_id: String,
    pub local_id: String,
    pub branch_index: usize,
    pub sibling_index: usize,
    pub sibling_count: usize,
    pub depth: usize,
}

/// An item of the folder on screen and the position of its colour in the palette.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColorBranch {
    pub id: String,
    pub index: usize,
}

/// How many hues the palette has (Swift `DiskMapPalette.hues`).
pub const COLOR_COUNT: usize = 8;

/// Gives each item of the folder on screen its own colour, so the list of its
/// contents can serve as the map's legend.
///
/// An item asks for the colour its ID hashes to and moves on to the next free
/// one if another item has it. The largest items choose in the order of their
/// IDs, not of their sizes, so they keep their colours when a rescan ranks
/// them differently.
#[derive(Clone, Debug, Default)]
pub struct ColorBranchContext {
    index_by_id: HashMap<String, usize>,
    uses: [usize; COLOR_COUNT],
}

impl ColorBranchContext {
    /// `visible_node_ids` are the items drawn on their own, largest first.
    ///
    /// # Errors
    /// Returns [`Cancelled`] when `check` does.
    pub fn new<'a>(
        visible_node_ids: impl IntoIterator<Item = &'a str>,
        check: &mut dyn FnMut() -> Result<(), Cancelled>,
    ) -> Result<Self, Cancelled> {
        let mut ids = Vec::new();
        for id in visible_node_ids {
            check()?;
            if !is_capacity_node_id(id) {
                ids.push(id);
            }
        }
        let mut context = Self::default();
        let mut largest = ids[..ids.len().min(COLOR_COUNT)].to_vec();
        largest.sort_unstable();
        for id in largest {
            context.assign(id, None);
        }
        // From here on the colours repeat, but never side by side.
        for position in COLOR_COUNT..ids.len() {
            check()?;
            let neighbor = context.index_by_id.get(ids[position - 1]).copied();
            context.assign(ids[position], neighbor);
        }
        Ok(context)
    }

    fn assign(&mut self, id: &str, neighbor: Option<usize>) {
        let preferred = preferred_index(id);
        // The first of the least used ones, counting from the preferred one.
        let index = (0..COLOR_COUNT)
            .map(|step| (preferred + step) % COLOR_COUNT)
            .filter(|&index| Some(index) != neighbor)
            .min_by_key(|&index| self.uses[index])
            .unwrap_or(preferred);
        self.index_by_id.insert(id.to_owned(), index);
        self.uses[index] += 1;
    }

    /// The item's colour, if it is one of the visible ones.
    #[must_use]
    pub fn branch(&self, node_id: Option<&str>) -> Option<ColorBranch> {
        let id = node_id?;
        self.index_by_id.get(id).map(|&index| ColorBranch {
            id: id.to_owned(),
            index,
        })
    }
}

/// The colour an ID asks for first.
#[must_use]
pub fn preferred_index(id: &str) -> usize {
    // Paths that differ only in their last letters also differ only in the
    // hash's low bits. Mix them so that siblings spread over the palette.
    let mut hash = stable_hash(id);
    hash ^= hash >> 33;
    hash = hash.wrapping_mul(0xff51_afd7_ed55_8ccd);
    hash ^= hash >> 33;
    // Below `COLOR_COUNT`.
    #[allow(clippy::cast_possible_truncation)]
    let index = (hash % COLOR_COUNT as u64) as usize;
    index
}

/// 64-bit FNV-1a over the UTF-8 bytes (Swift `DiskMapColorMath.stableHash`).
fn stable_hash(key: &str) -> u64 {
    key.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}
