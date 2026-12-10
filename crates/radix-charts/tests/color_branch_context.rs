//! Port of `RadixCoreTests/DiskMapColorBranchContextTests.swift`.

mod common;

use common::{ChartReadProbe, make_store, make_test_directory_node, make_test_file_node};
use radix_charts::color::ColorBranchContext;
use radix_core::cancel::Cancelled;

#[test]
fn cancellation_during_global_color_enumeration() {
    let children: Vec<_> = (0..10)
        .map(|i| make_test_file_node(&format!("/root/{i}"), &i.to_string(), 1))
        .collect();
    let root = make_test_directory_node("/root", "root", &children.iter().collect::<Vec<_>>());
    let store = make_store(&root, &[(&root, &children)]);
    let mut checks = 0;

    let result = ColorBranchContext::new(
        &store,
        &root.id,
        &children,
        [children[0].id.as_str()],
        &mut || {
            checks += 1;
            if checks == 4 { Err(Cancelled) } else { Ok(()) }
        },
    );

    assert!(matches!(result, Err(Cancelled)));
    assert_eq!(checks, 4);
}

#[test]
fn cancellation_during_focused_branch_ancestry_walk() {
    let file = make_test_file_node("/root/a/b/file", "file", 1);
    let b = make_test_directory_node("/root/a/b", "b", &[&file]);
    let a = make_test_directory_node("/root/a", "a", &[&b]);
    let root = make_test_directory_node("/root", "root", &[&a]);
    let tree = ChartReadProbe::new(make_store(
        &root,
        &[
            (&root, std::slice::from_ref(&a)),
            (&a, std::slice::from_ref(&b)),
            (&b, std::slice::from_ref(&file)),
        ],
    ));
    let mut checks = 0;

    let result = ColorBranchContext::new(&tree, &file.id, &[], [file.id.as_str()], &mut || {
        checks += 1;
        if checks == 3 { Err(Cancelled) } else { Ok(()) }
    });

    assert!(matches!(result, Err(Cancelled)));
    assert_eq!(checks, 3);
    assert_eq!(tree.child_read_count(&root.id), 0);
}
