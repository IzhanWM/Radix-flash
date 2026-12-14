//! Port of `TreemapTooltipPlacementTests.swift`.

use radix_charts::geometry::{Point, Rect, Size};
use radix_charts::tooltip::{TOOLTIP_GAP, TOOLTIP_MARGIN, tooltip_origin};

const BOUNDS: Rect = Rect::new(0.0, 0.0, 600.0, 400.0);
const TOOLTIP_SIZE: Size = Size::new(200.0, 80.0);

fn origin(pointer: Point, size: Size, bounds: Rect, avoiding: Option<Rect>) -> Point {
    tooltip_origin(pointer, size, bounds, avoiding, TOOLTIP_GAP, TOOLTIP_MARGIN)
}

#[test]
fn places_tooltip_beside_pointer_and_flips_at_edges() {
    for (pointer, expected) in [
        (Point::new(100.0, 100.0), Point::new(114.0, 114.0)),
        (Point::new(580.0, 100.0), Point::new(366.0, 114.0)),
        (Point::new(100.0, 380.0), Point::new(114.0, 286.0)),
    ] {
        assert_eq!(
            origin(pointer, TOOLTIP_SIZE, BOUNDS, None),
            expected,
            "{pointer:?}"
        );
    }
}

#[test]
fn clamps_oversized_tooltip_to_bounds_margin() {
    assert_eq!(
        origin(Point::new(10.0, 10.0), Size::new(800.0, 500.0), BOUNDS, None),
        Point::new(8.0, 8.0)
    );
}

#[test]
fn tiny_bounds_do_not_produce_an_inverted_placement_area() {
    assert_eq!(
        origin(
            Point::new(5.0, 4.0),
            TOOLTIP_SIZE,
            Rect::new(0.0, 0.0, 10.0, 8.0),
            None
        ),
        Point::new(5.0, 4.0)
    );
}

#[test]
fn avoids_viewport_controls_when_alternate_placement_is_available() {
    let controls = Rect::new(440.0, 0.0, 160.0, 56.0);
    let placed = origin(Point::new(350.0, 20.0), TOOLTIP_SIZE, BOUNDS, Some(controls));
    assert_eq!(placed, Point::new(136.0, 34.0));
    assert!(!Rect::new(placed.x, placed.y, TOOLTIP_SIZE.width, TOOLTIP_SIZE.height).intersects(controls));
}

// MARK: - Content (port of `TreemapTooltipContentTests.swift`)

mod common;

use common::{make_store, make_test_directory_node, make_test_file_node, never};
use radix_charts::overlay::DiscardPileVisualizationOverlayRole;
use radix_charts::source::DiskMapTreeStore;
use radix_charts::tooltip::TreemapTooltipContent;
use radix_charts::treemap::{TreemapSegment, segments};
use radix_core::Timestamp;
use radix_core::record::{FileNodeRecord, UNIX_TO_REFERENCE_DATE_SECONDS};
use radix_core::store::FileTreeStore;

fn layout(store: &FileTreeStore, root: &FileNodeRecord) -> Vec<TreemapSegment> {
    segments(store, &root.id, 4, Size::new(800.0, 500.0), 120.0, never).unwrap()
}

#[test]
fn folder_content_includes_significance_location_and_file_count() {
    let first = make_test_file_node("/disk/Documents/first", "first", 300);
    let second = make_test_file_node("/disk/Documents/second", "second", 100);
    let documents = make_test_directory_node("/disk/Documents", "Documents", &[&first, &second]);
    let other = make_test_file_node("/disk/other", "other", 600);
    let root = make_test_directory_node("/disk", "Macintosh HD", &[&documents, &other]);
    let store = make_store(
        &root,
        &[
            (&root, &[documents.clone(), other]),
            (&documents, &[first, second]),
        ],
    );
    let segment = layout(&store, &root)
        .into_iter()
        .find(|s| s.id == documents.id)
        .unwrap();
    let tree = DiskMapTreeStore::new(store);

    let content = TreemapTooltipContent::new(&segment, &root, &tree, None);
    assert_eq!(content.title, "Documents");
    assert!(
        content.size_and_significance.contains("40.0% of Macintosh HD"),
        "{}",
        content.size_and_significance
    );
    assert_eq!(content.location, "Macintosh HD");
    assert_eq!(content.metadata, "2 files");
    assert_eq!(content.status, None);
    assert_eq!(content.system_image_name, "folder.fill");

    let queued = TreemapTooltipContent::new(
        &segment,
        &root,
        &tree,
        Some(DiscardPileVisualizationOverlayRole::QueuedRoot),
    );
    assert_eq!(queued.status.as_deref(), Some("In Discard Pile"));
    assert!(queued.accessibility_description().contains("In Discard Pile"));
}

#[test]
fn file_content_includes_parent_path_and_modification_date() {
    let modified = Timestamp::from_reference_seconds(1_700_000_000.0 - UNIX_TO_REFERENCE_DATE_SECONDS);
    let mut report = make_test_file_node("/disk/Documents/Reports/annual.pdf", "annual.pdf", 100);
    report.last_modified = Some(modified);
    let reports = make_test_directory_node("/disk/Documents/Reports", "Reports", &[&report]);
    let documents = make_test_directory_node("/disk/Documents", "Documents", &[&reports]);
    let other = make_test_file_node("/disk/other", "other", 900);
    let root = make_test_directory_node("/disk", "Macintosh HD", &[&documents, &other]);
    let store = make_store(
        &root,
        &[
            (&root, &[documents.clone(), other]),
            (&documents, std::slice::from_ref(&reports)),
            (&reports, std::slice::from_ref(&report)),
        ],
    );
    let segment = layout(&store, &root)
        .into_iter()
        .find(|s| s.id == report.id)
        .unwrap();
    let content = TreemapTooltipContent::new(&segment, &root, &DiskMapTreeStore::new(store), None);
    assert_eq!(content.title, "annual.pdf");
    assert!(content.size_and_significance.contains("10.0% of Macintosh HD"));
    assert_eq!(
        content.location,
        "Macintosh HD \u{203a} Documents \u{203a} Reports"
    );
    assert_eq!(
        content.metadata,
        format!("Modified {}", radix_core::format::date(Some(modified)))
    );
    assert_eq!(content.system_image_name, "doc.fill");
}

#[test]
fn aggregate_content_includes_container_path_and_grouped_item_count() {
    let large = make_test_file_node("/disk/Library/large", "large", 10_000);
    let small: Vec<FileNodeRecord> = (0..4)
        .map(|index| {
            make_test_file_node(
                &format!("/disk/Library/small-{index}"),
                &format!("small-{index}"),
                1,
            )
        })
        .collect();
    let mut children = vec![large];
    children.extend(small);
    let references: Vec<&FileNodeRecord> = children.iter().collect();
    let library = make_test_directory_node("/disk/Library", "Library", &references);
    let root = make_test_directory_node("/disk", "Macintosh HD", &[&library]);
    let store = make_store(
        &root,
        &[(&root, std::slice::from_ref(&library)), (&library, &children)],
    );
    let segment = layout(&store, &root)
        .into_iter()
        .find(|s| s.is_aggregate)
        .unwrap();
    let tree = DiskMapTreeStore::new(store);

    let content = TreemapTooltipContent::new(&segment, &root, &tree, None);
    assert_eq!(content.title, "Smaller Items");
    assert_eq!(content.location, "Macintosh HD \u{203a} Library");
    assert_eq!(content.metadata, "4 grouped items");
    assert_eq!(content.system_image_name, "square.grid.3x3.fill");

    let containing = TreemapTooltipContent::new(
        &segment,
        &root,
        &tree,
        Some(DiscardPileVisualizationOverlayRole::ContainsQueuedItem),
    );
    assert_eq!(
        containing.status.as_deref(),
        Some("Contains Items in Discard Pile")
    );
}

#[test]
fn single_counts_use_the_singular_form() {
    let only = make_test_file_node("/disk/Folder/only", "only", 10);
    let folder = make_test_directory_node("/disk/Folder", "Folder", &[&only]);
    let root = make_test_directory_node("/disk", "disk", &[&folder]);
    let store = make_store(
        &root,
        &[(&root, std::slice::from_ref(&folder)), (&folder, &[only])],
    );
    let segment = layout(&store, &root)
        .into_iter()
        .find(|s| s.id == folder.id)
        .unwrap();
    let content = TreemapTooltipContent::new(&segment, &root, &DiskMapTreeStore::new(store), None);
    assert_eq!(content.metadata, "1 file");
}

#[test]
fn free_space_content_describes_the_scan_time_capacity() {
    use radix_charts::source::{is_free_space_node_id, visualization_input};
    use radix_core::snapshot::{ScanSnapshot, ScanTarget, ScanTargetKind, SnapshotSpec};
    use radix_core::volume::VolumeCapacitySnapshot;

    let file = make_test_file_node("/volume/file", "file", 60);
    let root = make_test_directory_node("/volume", "Volume", &[&file]);
    let store = make_store(&root, &[(&root, std::slice::from_ref(&file))]);
    let target = ScanTarget::from_path("/volume", Some(ScanTargetKind::Volume), None);
    let mut spec = SnapshotSpec::new(
        target,
        store,
        common::DISTANT_PAST,
        Some(common::DISTANT_PAST),
        Vec::new(),
        true,
    );
    spec.volume_capacity = Some(VolumeCapacitySnapshot {
        total_capacity: 100,
        available_capacity: 40,
        available_capacity_for_important_usage: Some(70),
    });
    let snapshot = ScanSnapshot::new(spec);
    let input = visualization_input(&snapshot, &root, true);
    let free = segments(
        &input.tree_store,
        &input.root_node.id,
        1,
        Size::new(800.0, 500.0),
        120.0,
        never,
    )
    .unwrap()
    .into_iter()
    .find(|segment| is_free_space_node_id(segment.node_id.as_deref()))
    .expect("a free-space tile");
    let content = TreemapTooltipContent::new(&free, &input.root_node, &input.tree_store, None);
    assert_eq!(
        content.metadata,
        format!(
            "Free space at scan time\nAbout {} reclaimable",
            radix_core::format::size(30)
        )
    );
}
