//! Port of `RadixCoreTests/DiskMapColorBranchContextTests.swift`.

mod common;

use std::collections::HashSet;

use common::never;
use radix_charts::color::{COLOR_COUNT, ColorBranchContext, preferred_index};
use radix_core::cancel::Cancelled;

fn ids(count: usize) -> Vec<String> {
    (0..count).map(|index| format!("/root/item-{index}")).collect()
}

fn context(ids: &[String]) -> ColorBranchContext {
    ColorBranchContext::new(ids.iter().map(String::as_str), &mut never).unwrap()
}

fn index(context: &ColorBranchContext, id: &str) -> usize {
    context.branch(Some(id)).unwrap().index
}

#[test]
fn the_largest_items_all_have_their_own_colour() {
    let ids = ids(COLOR_COUNT);
    let context = context(&ids);
    let used: HashSet<usize> = ids.iter().map(|id| index(&context, id)).collect();
    assert_eq!(used.len(), COLOR_COUNT);
}

#[test]
fn the_largest_items_keep_their_colours_in_any_order() {
    let ids = ids(COLOR_COUNT);
    let reversed: Vec<String> = ids.iter().rev().cloned().collect();
    let (first, second) = (context(&ids), context(&reversed));
    for id in &ids {
        assert_eq!(index(&first, id), index(&second, id));
    }
}

#[test]
fn repeated_colours_are_never_side_by_side() {
    let ids = ids(50);
    let context = context(&ids);
    for pair in ids.windows(2) {
        assert_ne!(index(&context, &pair[0]), index(&context, &pair[1]));
    }
}

#[test]
fn a_lone_item_gets_the_colour_it_asks_for() {
    let ids = ids(1);
    assert_eq!(index(&context(&ids), &ids[0]), preferred_index(&ids[0]));
}

#[test]
fn volume_space_takes_no_colour() {
    let ids = vec![
        "/\0radix-free-space".to_owned(),
        "/\0radix-unlisted-space".to_owned(),
    ];
    let context = context(&ids);
    assert!(ids.iter().all(|id| context.branch(Some(id)).is_none()));
    assert!(context.branch(None).is_none());
}

#[test]
fn assignment_can_be_cancelled() {
    let mut checks = 0;
    let ids = ids(20);
    let result = ColorBranchContext::new(ids.iter().map(String::as_str), &mut || {
        checks += 1;
        if checks == 24 { Err(Cancelled) } else { Ok(()) }
    });
    assert!(matches!(result, Err(Cancelled)));
    assert_eq!(checks, 24);
}
