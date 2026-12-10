//! Port of `DiskMapChildGrouping`.

use radix_core::FileNodeRecord;
use radix_core::cancel::Cancelled;
use radix_core::math::adding_clamped;

/// Children folded into one "Smaller Items" entry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GroupedChildren {
    pub count: usize,
    pub size: i64,
    pub layout_weight: i64,
}

/// Splits children into those drawn on their own and those folded into one
/// Smaller Items entry. A lone too-small child is drawn on its own, after the others.
///
/// # Errors
/// Returns [`Cancelled`] when `check` does.
pub fn group(
    children: Vec<FileNodeRecord>,
    check: &mut dyn FnMut() -> Result<(), Cancelled>,
    is_too_small: impl Fn(&FileNodeRecord) -> bool,
) -> Result<(Vec<FileNodeRecord>, Option<GroupedChildren>), Cancelled> {
    if children.len() <= 1 {
        return Ok((children, None));
    }
    let mut visible = Vec::with_capacity(children.len());
    let mut grouped = GroupedChildren::default();
    let mut only_grouped = None;
    for child in children {
        check()?;
        if !is_too_small(&child) {
            visible.push(child);
            continue;
        }
        grouped.count += 1;
        let size = child.allocated_size.max(0);
        grouped.size = adding_clamped(grouped.size, size);
        grouped.layout_weight = adding_clamped(grouped.layout_weight, size.max(1));
        only_grouped = (grouped.count == 1).then_some(child);
    }
    if grouped.count > 1 {
        return Ok((visible, Some(grouped)));
    }
    visible.extend(only_grouped);
    Ok((visible, None))
}
