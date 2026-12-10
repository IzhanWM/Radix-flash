//! Disk-map colours (Swift `SunburstColorResolver`, `TreemapColorResolver`,
//! `DiskMapColorBranchContext`).
//!
//! Colours are deterministic: a branch's hue comes from a stable hash of its
//! ID (sunburst) or its position among the root's children (treemap), and
//! each node varies it by a hash of its own ID, depth and sibling position.

use std::collections::{HashMap, HashSet};

use radix_core::FileNodeRecord;
use radix_core::cancel::Cancelled;

use crate::source::{DiskMapTreeReading, is_free_space_node_id};

/// How a segment is coloured.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ColorRole {
    Normal,
    Aggregate,
    FreeSpace,
}

impl ColorRole {
    #[must_use]
    pub fn new(node_id: Option<&str>, is_aggregate: bool) -> Self {
        if is_aggregate {
            Self::Aggregate
        } else if is_free_space_node_id(node_id) {
            Self::FreeSpace
        } else {
            Self::Normal
        }
    }
}

/// Everything a resolver needs to colour one segment.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ColorToken {
    pub role: ColorRole,
    pub branch_id: String,
    pub local_id: String,
    pub branch_index: usize,
    pub sibling_index: usize,
    pub sibling_count: usize,
    pub depth: usize,
}

impl ColorToken {
    /// A token; the sibling count is at least 1.
    #[must_use]
    pub fn new(
        branch_id: impl Into<String>,
        local_id: impl Into<String>,
        branch_index: usize,
        sibling_index: usize,
        sibling_count: usize,
        depth: usize,
        role: ColorRole,
    ) -> Self {
        Self {
            role,
            branch_id: branch_id.into(),
            local_id: local_id.into(),
            branch_index,
            sibling_index,
            sibling_count: sibling_count.max(1),
            depth,
        }
    }

    /// A token for a lone segment.
    #[must_use]
    pub fn single(id: &str, depth: usize, role: ColorRole) -> Self {
        Self::new(id, id, 0, 0, 1, depth, role)
    }
}

/// HSB components (all in `0...1`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColorComponents {
    pub hue: f64,
    pub saturation: f64,
    pub brightness: f64,
}

impl ColorComponents {
    /// The colour as sRGB in `0...1` (SwiftUI `Color(hue:saturation:brightness:)`).
    #[must_use]
    pub fn rgb(&self) -> [f64; 3] {
        let (h, s, v) = (self.hue.rem_euclid(1.0) * 6.0, self.saturation, self.brightness);
        let sector = h.floor();
        let f = h - sector;
        let (p, q, t) = (v * (1.0 - s), v * (1.0 - s * f), v * (1.0 - s * (1.0 - f)));
        if sector < 1.0 {
            [v, t, p]
        } else if sector < 2.0 {
            [q, v, p]
        } else if sector < 3.0 {
            [p, v, t]
        } else if sector < 4.0 {
            [p, q, v]
        } else if sector < 5.0 {
            [t, p, v]
        } else {
            [v, p, q]
        }
    }
}

/// Port of `DiskMapColorMath`.
pub mod math {
    const FNV_PRIME: u64 = 1_099_511_628_211;
    const FNV_OFFSET_BASIS: u64 = 14_695_981_039_346_656_037;

    /// 64-bit FNV-1a over the UTF-8 bytes.
    #[must_use]
    pub fn stable_hash(key: &str) -> u64 {
        key.bytes().fold(FNV_OFFSET_BASIS, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(FNV_PRIME)
        })
    }

    /// The hash scaled to `0...1`.
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub fn stable_unit_interval(key: &str) -> f64 {
        stable_hash(key) as f64 / u64::MAX as f64
    }

    #[must_use]
    pub fn centered(value: f64) -> f64 {
        value - 0.5
    }

    /// `value` wrapped into `0..<1` (Swift `truncatingRemainder` then +1 if negative).
    #[must_use]
    pub fn normalized_hue(value: f64) -> f64 {
        let remainder = value % 1.0;
        if remainder >= 0.0 {
            remainder
        } else {
            remainder + 1.0
        }
    }

    #[must_use]
    pub fn clamped(value: f64, lower: f64, upper: f64) -> f64 {
        value.max(lower).min(upper)
    }
}

#[allow(clippy::cast_precision_loss)]
fn as_f64(value: usize) -> f64 {
    value as f64
}

/// Sunburst palette.
#[must_use]
pub fn sunburst_components(token: &ColorToken) -> ColorComponents {
    match token.role {
        ColorRole::Aggregate => {
            return ColorComponents {
                hue: 0.0,
                saturation: 0.0,
                brightness: 0.55,
            };
        }
        ColorRole::FreeSpace => {
            return ColorComponents {
                hue: 0.0,
                saturation: 0.0,
                brightness: 0.62,
            };
        }
        ColorRole::Normal => {}
    }
    let branch_hue = math::stable_unit_interval(&token.branch_id);
    let local_variant = math::centered(math::stable_unit_interval(&token.local_id));
    let depth_tone = as_f64(token.depth).min(6.0);
    let hue = math::normalized_hue(branch_hue + local_variant * 0.11 + as_f64(token.depth % 2) * 0.015);
    let saturation = math::clamped(0.74 - depth_tone * 0.035 + local_variant * 0.08, 0.48, 0.86);
    let brightness_offset = match math::stable_hash(&token.local_id) % 4 {
        0 => 0.5,
        1 => -0.5,
        2 => 1.0,
        _ => -1.0,
    };
    let brightness = math::clamped(0.84 - depth_tone * 0.055 + brightness_offset * 0.035, 0.48, 0.9);
    ColorComponents {
        hue,
        saturation,
        brightness,
    }
}

/// Light or dark appearance for the treemap palette.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Appearance {
    Light,
    Dark,
}

const TREEMAP_BRANCH_HUES: [f64; 8] = [0.58, 0.08, 0.38, 0.76, 0.49, 0.94, 0.14, 0.66];

/// Treemap palette: calmer, appearance-aware, with stronger sibling variation.
#[must_use]
pub fn treemap_components(token: &ColorToken, appearance: Appearance) -> ColorComponents {
    let neutral = |brightness| ColorComponents {
        hue: 0.0,
        saturation: 0.0,
        brightness,
    };
    match token.role {
        ColorRole::Aggregate => {
            return neutral(if appearance == Appearance::Dark {
                0.36
            } else {
                0.82
            });
        }
        ColorRole::FreeSpace => {
            return neutral(if appearance == Appearance::Dark {
                0.42
            } else {
                0.76
            });
        }
        ColorRole::Normal => {}
    }
    let base_hue = TREEMAP_BRANCH_HUES[token.branch_index % TREEMAP_BRANCH_HUES.len()];
    let local_variant = math::centered(math::stable_unit_interval(&token.local_id));
    let is_branch_root = token.branch_id == token.local_id;
    let sibling_position = if token.sibling_count > 1 {
        as_f64(token.sibling_index) / as_f64(token.sibling_count - 1)
    } else {
        0.5
    };
    let hue = math::normalized_hue(
        base_hue
            + if is_branch_root { 0.0 } else { local_variant * 0.20 }
            + math::centered(sibling_position) * 0.045,
    );
    let depth = as_f64(token.depth).min(7.0);
    let brightness_variant = match math::stable_hash(&token.local_id) % 5 {
        0 => -1.0,
        1 => -0.5,
        2 => 0.0,
        3 => 0.5,
        _ => 1.0,
    };
    match appearance {
        Appearance::Dark => ColorComponents {
            hue,
            saturation: math::clamped(0.58 + local_variant * 0.08 - depth * 0.012, 0.44, 0.66),
            brightness: math::clamped(0.64 - depth * 0.024 + brightness_variant * 0.025, 0.46, 0.68),
        },
        Appearance::Light => ColorComponents {
            hue,
            saturation: math::clamped(0.48 + local_variant * 0.07 - depth * 0.01, 0.36, 0.56),
            brightness: math::clamped(0.9 - depth * 0.022 + brightness_variant * 0.018, 0.73, 0.93),
        },
    }
}

/// A top-level branch and its position among the root's children.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColorBranch {
    pub id: String,
    pub index: usize,
}

/// Global branch positions, retained only for the branches a layout uses.
#[derive(Clone, Debug, Default)]
pub struct ColorBranchContext {
    index_by_id: HashMap<String, usize>,
    focused_branch_id: Option<String>,
}

impl ColorBranchContext {
    /// # Errors
    /// Returns [`Cancelled`] when `check` does.
    pub fn new<'a>(
        tree: &impl DiskMapTreeReading,
        layout_root_id: &str,
        layout_root_children: &[FileNodeRecord],
        visible_node_ids: impl IntoIterator<Item = &'a str>,
        check: &mut dyn FnMut() -> Result<(), Cancelled>,
    ) -> Result<Self, Cancelled> {
        let mut retained: HashSet<String> = HashSet::new();
        let mut focused_branch_id = None;
        let mut visible = visible_node_ids.into_iter().peekable();
        if layout_root_id == tree.root_id() {
            for id in visible {
                check()?;
                retained.insert(id.to_owned());
            }
        } else if visible.peek().is_some() {
            let branch = top_level_branch_id(layout_root_id, tree, check)?;
            retained.insert(branch.clone());
            focused_branch_id = Some(branch);
        }
        let mut index_by_id = HashMap::with_capacity(retained.len());
        if !retained.is_empty() {
            let fetched;
            let root_children = if layout_root_id == tree.root_id() {
                layout_root_children
            } else {
                fetched = tree.children(tree.root_id(), check)?;
                &fetched
            };
            let mut branch_count = 0;
            for child in root_children {
                check()?;
                if is_free_space_node_id(Some(&child.id)) {
                    continue;
                }
                if retained.contains(&child.id) {
                    index_by_id.insert(child.id.clone(), branch_count);
                }
                branch_count += 1;
            }
        }
        Ok(Self {
            index_by_id,
            focused_branch_id,
        })
    }

    /// The branch for a node (the focused branch in a focused layout).
    #[must_use]
    pub fn branch(&self, node_id: Option<&str>) -> Option<ColorBranch> {
        let node_id = node_id?;
        let id = self.focused_branch_id.as_deref().unwrap_or(node_id);
        self.index_by_id.get(id).map(|&index| ColorBranch {
            id: id.to_owned(),
            index,
        })
    }
}

fn top_level_branch_id(
    node_id: &str,
    tree: &impl DiskMapTreeReading,
    check: &mut dyn FnMut() -> Result<(), Cancelled>,
) -> Result<String, Cancelled> {
    let mut current = node_id.to_owned();
    loop {
        check()?;
        let Some(parent) = tree.parent_id(&current) else {
            return Ok(node_id.to_owned());
        };
        if parent == tree.root_id() {
            return Ok(current);
        }
        current = parent;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hsb_to_rgb_matches_known_values() {
        let red = ColorComponents {
            hue: 0.0,
            saturation: 1.0,
            brightness: 1.0,
        }
        .rgb();
        assert_eq!(red, [1.0, 0.0, 0.0]);
        let gray = ColorComponents {
            hue: 0.3,
            saturation: 0.0,
            brightness: 0.5,
        }
        .rgb();
        assert_eq!(gray, [0.5, 0.5, 0.5]);
    }

    #[test]
    fn hues_wrap_into_unit_interval() {
        assert!((math::normalized_hue(1.25) - 0.25).abs() < 1e-12);
        assert!((math::normalized_hue(-0.25) - 0.75).abs() < 1e-12);
    }
}
