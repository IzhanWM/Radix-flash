//! Ports of the pure `ScanVolumeBoundaryPolicyTests.swift` cases, the
//! namespace-filter, capacity-reconciliation and relist-budget cases of
//! `ScanEngineTests.swift` / `IncrementalScanServiceTests.swift`, the
//! firmlink parser case of `TrashSafetyPolicyTests.swift`, and tests of the
//! engine's static helpers.

use radix_core::record::WarningCategory;
use radix_core::snapshot::{ScanOptions, ScanTarget, ScanTargetKind};
use radix_scan::filter;
use radix_scan::metadata::{NodeMetadata, NodeMetadataSpec};
use radix_scan::policy::{
    self, FirmlinkEntry, FirmlinkRoots, ScanBehavior, ScanConcurrencyPolicy, ScanMountedFileSystem,
    ScanVolumeBoundaryPolicy, SystemConditions, ThermalState,
};
use radix_scan::warnings;

fn options_with(update: impl FnOnce(&mut ScanOptions)) -> ScanOptions {
    let mut options = ScanOptions::default();
    update(&mut options);
    options
}

const SYSTEM_VOLUME_DEVICE: u64 = 0x0100_0001;
const DATA_VOLUME_DEVICE: u64 = 0x0100_0005;
const EXTERNAL_VOLUME_DEVICE: u64 = 0x0200_0002;
const DISK_IMAGE_DEVICE: u64 = 0x0300_0004;
const VIRTUAL_MEMORY_VOLUME_DEVICE: u64 = 0x0100_0004;

fn default_mounts() -> Vec<ScanMountedFileSystem> {
    vec![
        ScanMountedFileSystem::new("/", "/dev/disk1s1s1", "apfs", Some(SYSTEM_VOLUME_DEVICE)),
        ScanMountedFileSystem::new(
            "/System/Volumes/Data",
            "/dev/disk1s5",
            "apfs",
            Some(DATA_VOLUME_DEVICE),
        ),
        ScanMountedFileSystem::new(
            "/System/Volumes/VM",
            "/dev/disk1s4",
            "apfs",
            Some(VIRTUAL_MEMORY_VOLUME_DEVICE),
        ),
        ScanMountedFileSystem::new(
            "/Volumes/External",
            "/dev/disk2s2",
            "apfs",
            Some(EXTERNAL_VOLUME_DEVICE),
        ),
        ScanMountedFileSystem::new("/home", "map auto_home", "autofs", None),
    ]
}

#[test]
fn firmlinked_same_container_mounts_remain_traversable() {
    let policy = ScanVolumeBoundaryPolicy::resolve("/", Some(SYSTEM_VOLUME_DEVICE), &default_mounts());
    assert!(!policy.should_stop_descent(Some(DATA_VOLUME_DEVICE), false));
    assert!(!policy.should_stop_descent(Some(VIRTUAL_MEMORY_VOLUME_DEVICE), false));
}

#[test]
fn reported_mount_point_stops_descent_within_the_container() {
    let policy = ScanVolumeBoundaryPolicy::resolve("/System", Some(SYSTEM_VOLUME_DEVICE), &default_mounts());
    assert!(policy.should_stop_descent(Some(SYSTEM_VOLUME_DEVICE), true));
    assert!(policy.should_stop_descent(Some(VIRTUAL_MEMORY_VOLUME_DEVICE), true));
    assert!(!ScanVolumeBoundaryPolicy::unrestricted().should_stop_descent(Some(SYSTEM_VOLUME_DEVICE), true));
}

#[test]
fn foreign_container_mounts_become_leaves() {
    let policy = ScanVolumeBoundaryPolicy::resolve("/", Some(SYSTEM_VOLUME_DEVICE), &default_mounts());
    assert!(policy.should_stop_descent(Some(EXTERNAL_VOLUME_DEVICE), false));
    assert!(policy.should_stop_descent(Some(DISK_IMAGE_DEVICE), false));
}

#[test]
fn disk_image_mount_inside_scanned_tree_becomes_leaf() {
    let mut mounts = default_mounts();
    mounts.push(ScanMountedFileSystem::new(
        "/System/Volumes/Data/Users/tester/MountedImage",
        "/dev/disk3s4",
        "apfs",
        Some(DISK_IMAGE_DEVICE),
    ));
    let policy = ScanVolumeBoundaryPolicy::resolve(
        "/System/Volumes/Data/Users/tester",
        Some(DATA_VOLUME_DEVICE),
        &mounts,
    );
    assert!(policy.should_stop_descent(Some(DISK_IMAGE_DEVICE), false));
    assert!(!policy.should_stop_descent(Some(DATA_VOLUME_DEVICE), false));
}

#[test]
fn folder_scan_on_external_volume_uses_its_own_container() {
    let mut mounts = default_mounts();
    mounts.push(ScanMountedFileSystem::new(
        "/Volumes/External/SecondSlice",
        "/dev/disk2s3",
        "apfs",
        Some(0x0200_0003),
    ));
    let policy =
        ScanVolumeBoundaryPolicy::resolve("/Volumes/External/scan-me", Some(EXTERNAL_VOLUME_DEVICE), &mounts);
    assert!(!policy.should_stop_descent(Some(0x0200_0003), false));
    assert!(policy.should_stop_descent(Some(DATA_VOLUME_DEVICE), false));
}

#[test]
fn missing_child_device_stops_when_root_device_is_known() {
    let policy = ScanVolumeBoundaryPolicy::resolve("/", Some(SYSTEM_VOLUME_DEVICE), &default_mounts());
    assert!(policy.should_stop_descent(None, false));
    assert!(policy.requires_child_device_identity());
    let error = policy.descent_boundary_error(None, false).unwrap();
    assert_eq!(error.raw_os_error(), Some(libc::EXDEV));
    let warning = warnings::make_warning("/unverified", &error);
    assert_eq!(warning.category, WarningCategory::FileSystem);
    assert_eq!(
        warning.message,
        "The operation couldn\u{2019}t be completed. Cross-device link"
    );
}

#[test]
fn missing_root_device_leaves_boundary_policy_unrestricted() {
    let policy = ScanVolumeBoundaryPolicy::resolve("/", None, &default_mounts());
    assert!(!policy.should_stop_descent(Some(EXTERNAL_VOLUME_DEVICE), false));
    assert!(!policy.should_stop_descent(None, false));
    assert!(!policy.requires_child_device_identity());
    assert!(policy.descent_boundary_error(None, false).is_none());
}

#[test]
fn non_apfs_mounts_with_matching_disk_prefix_stay_blocked() {
    let mut mounts = default_mounts();
    mounts.push(ScanMountedFileSystem::new(
        "/LegacySlice",
        "/dev/disk1s7",
        "hfs",
        Some(0x0100_0007),
    ));
    let policy = ScanVolumeBoundaryPolicy::resolve("/", Some(SYSTEM_VOLUME_DEVICE), &mounts);
    assert!(policy.should_stop_descent(Some(0x0100_0007), false));
}

#[test]
fn root_mount_matches_folder_scans_below_slash() {
    let policy =
        ScanVolumeBoundaryPolicy::resolve("/Users/tester", Some(DATA_VOLUME_DEVICE), &default_mounts());
    assert!(!policy.should_stop_descent(Some(VIRTUAL_MEMORY_VOLUME_DEVICE), false));
    assert!(policy.should_stop_descent(Some(EXTERNAL_VOLUME_DEVICE), false));
}

#[test]
fn same_container_mount_without_device_identity_stays_blocked() {
    let mut mounts = default_mounts();
    mounts.push(ScanMountedFileSystem::new(
        "/System/Volumes/Unresolved",
        "/dev/disk1s7",
        "apfs",
        None,
    ));
    let policy = ScanVolumeBoundaryPolicy::resolve("/", Some(SYSTEM_VOLUME_DEVICE), &mounts);
    assert!(policy.should_stop_descent(Some(0x0100_0007), false));
}

#[test]
fn startup_volume_scan_excludes_synthetic_and_duplicate_namespaces() {
    let startup = ScanBehavior {
        excludes_startup_volume_internals: true,
    };
    let standard = ScanBehavior {
        excludes_startup_volume_internals: false,
    };
    assert!(!filter::includes(".file", "/", startup));
    assert!(!filter::includes(".nofollow", "/", startup));
    assert!(!filter::includes(".resolve", "/", standard));
    assert!(!filter::includes("dev", "/", startup));
    assert!(!filter::includes(".vol", "/", startup));
    assert!(!filter::includes("Volumes", "/", startup));
    assert!(!filter::includes("Volumes", "/System", startup));
    assert!(filter::includes("Library", "/System", startup));
    assert!(filter::includes("Volumes", "/System", standard));
    assert!(filter::includes(".file", "/", standard));
    assert!(filter::includes("dev", "/", standard));
    assert!(filter::includes(".vol", "/", standard));
    assert!(filter::includes("Volumes", "/", standard));
}

#[test]
fn scan_behavior_only_excludes_internals_for_a_startup_volume_scan() {
    let volume = ScanTarget::new("/", "/", "Startup Disk", ScanTargetKind::Volume);
    let folder = ScanTarget::new("/", "/", "Startup Disk", ScanTargetKind::Folder);
    let external = ScanTarget::new("/Volumes/X", "/Volumes/X", "X", ScanTargetKind::Volume);
    assert!(ScanBehavior::scanning(&volume).excludes_startup_volume_internals);
    assert!(!ScanBehavior::scanning(&folder).excludes_startup_volume_internals);
    assert!(!ScanBehavior::scanning(&external).excludes_startup_volume_internals);
    let behavior = ScanBehavior::scanning(&volume);
    assert!(behavior.filters_startup_volume_internals("/"));
    assert!(behavior.filters_startup_volume_internals("/System"));
    assert!(!behavior.filters_startup_volume_internals("/Users"));
}

#[test]
fn capacity_reconciliation_policy_excludes_all_apfs_volumes() {
    assert!(!policy::should_reconcile_volume_capacity(" APFS "));
    assert!(!policy::should_reconcile_volume_capacity("apfs"));
    assert!(!policy::should_reconcile_volume_capacity("  "));
    assert!(policy::should_reconcile_volume_capacity("hfs"));
}

#[test]
fn shallow_relist_classification_budget_accounts_for_concurrent_relists() {
    let options = options_with(|o| {
        o.directory_traversal_worker_limit = Some(4);
        o.directory_classification_worker_limit = Some(8);
    });
    for processors in [1, 2, 8, 64] {
        let conditions = SystemConditions::with_processors(processors);
        for (relists, expected_maximum) in [(1, 8), (4, 4), (32, 1)] {
            let limit = policy::shallow_relist_classification_worker_limit(&options, relists, &conditions);
            assert!(limit >= 1);
            assert!(
                limit <= expected_maximum,
                "{processors} cpus, {relists} relists: {limit}"
            );
            if relists == 1 {
                assert_eq!(limit, 8);
            }
        }
        assert_eq!(policy::shallow_relist_worker_limit(&options, &conditions), 4);
    }
}

#[test]
fn worker_limits_follow_the_hardware_formula_and_throttling() {
    let options = ScanOptions::default();
    let limits = |conditions: &SystemConditions| {
        (
            ScanConcurrencyPolicy::atomic_summary_worker_limit(&options, conditions),
            ScanConcurrencyPolicy::directory_traversal_worker_limit(&options, conditions),
            ScanConcurrencyPolicy::directory_classification_worker_limit(&options, conditions),
        )
    };
    assert_eq!(limits(&SystemConditions::with_processors(2)), (4, 2, 2));
    assert_eq!(limits(&SystemConditions::with_processors(8)), (8, 4, 4));
    assert_eq!(limits(&SystemConditions::with_processors(32)), (8, 8, 8));

    let mut low_power = SystemConditions::with_processors(8);
    low_power.is_low_power_mode_enabled = true;
    assert_eq!(limits(&low_power), (4, 2, 2));
    let mut fair = SystemConditions::with_processors(8);
    fair.thermal_state = ThermalState::Fair;
    assert_eq!(limits(&fair), (7, 3, 3));
    let mut serious = SystemConditions::with_processors(2);
    serious.thermal_state = ThermalState::Critical;
    serious.is_low_power_mode_enabled = true;
    assert_eq!(limits(&serious), (1, 1, 1));

    // Options win over the environment; both are at least 1.
    let mut overridden = SystemConditions::with_processors(8);
    overridden.worker_environment.directory_traversal = Some(3);
    overridden.worker_environment.atomic_summary = Some(-4);
    let configured = options_with(|o| {
        o.directory_classification_worker_limit = Some(0);
        o.directory_traversal_worker_limit = None;
    });
    assert_eq!(
        ScanConcurrencyPolicy::directory_traversal_worker_limit(&configured, &overridden),
        3
    );
    assert_eq!(
        ScanConcurrencyPolicy::atomic_summary_worker_limit(&configured, &overridden),
        1
    );
    assert_eq!(
        ScanConcurrencyPolicy::directory_classification_worker_limit(&configured, &overridden),
        1
    );

    // Effective classification: the 16-worker budget split between traversal workers.
    let eight = SystemConditions::with_processors(8);
    assert_eq!(
        ScanConcurrencyPolicy::effective_directory_classification_worker_limit(1, 6, &eight),
        6
    );
    assert_eq!(
        ScanConcurrencyPolicy::effective_directory_classification_worker_limit(4, 8, &eight),
        4
    );
    let two = SystemConditions::with_processors(2);
    assert_eq!(
        ScanConcurrencyPolicy::effective_directory_classification_worker_limit(2, 8, &two),
        2
    );
}

#[test]
fn firmlink_parser_handles_comments_whitespace_and_default_data_paths() {
    let entries = policy::parse_firmlink_entries(
        "# startup-volume boundaries\n\n  /Visible\tCustom/Data\n/Default\n\t# ignored comment\n/WithSpaces    Other/Data\r\n/\n",
    );
    let entry = |visible: &str, data: &str| FirmlinkEntry {
        visible_path: visible.to_owned(),
        data_relative_path: data.to_owned(),
    };
    assert_eq!(
        entries,
        [
            entry("/Visible", "Custom/Data"),
            entry("/Default", "Default"),
            entry("/WithSpaces", "Other/Data"),
        ]
    );
}

#[test]
fn firmlink_roots_skip_identity_verification() {
    let roots = FirmlinkRoots::from_entries(&FirmlinkRoots::fallback_entries());
    for path in ["/Applications", "/Users", "/usr/local", "/private"] {
        assert!(!policy::verifies_directory_identity(path, &roots), "{path}");
    }
    for path in ["/System", "/Users/me", "/usr"] {
        assert!(policy::verifies_directory_identity(path, &roots), "{path}");
    }
    assert!(roots.is_root_named("/usr/local", "local"));
    assert!(!roots.is_root_named("/opt/local", "local"));
    assert!(policy::verifies_directory_identity(
        "/Users",
        &FirmlinkRoots::empty()
    ));
}

fn target(path: &str) -> ScanTarget {
    ScanTarget::new(path, path, "scan", ScanTargetKind::Folder)
}

#[test]
fn auto_summary_depth_helpers() {
    assert_eq!(policy::relative_depth("/scan", "/scan"), Some(0));
    assert_eq!(policy::relative_depth("/scan/a/b/", "/scan"), Some(2));
    assert_eq!(policy::relative_depth("/scan/a/../b", "/scan"), Some(1));
    assert_eq!(policy::relative_depth("/other/a", "/scan"), None);
    assert_eq!(policy::relative_depth("/scanner", "/scan"), None);
    assert_eq!(policy::relative_depth("/caf\u{e9}/x", "/cafe\u{301}"), Some(1));
    assert_eq!(policy::relative_depth("/a", "/"), Some(1));

    assert!(policy::is_node_dependency_layout_directory("/p/node_modules"));
    assert!(policy::is_node_dependency_layout_directory("/p/.pnpm"));
    assert!(policy::is_node_dependency_layout_directory(
        "/p/node_modules/@types"
    ));
    assert!(policy::is_node_dependency_layout_directory("/p/.pnpm/@scope"));
    assert!(!policy::is_node_dependency_layout_directory("/p/@types"));
    assert!(!policy::is_node_dependency_layout_directory(
        "/p/node_modules/react"
    ));

    assert!(policy::can_probe_for_auto_summary(2, 2, false));
    assert!(!policy::can_probe_for_auto_summary(1, 2, false));
    assert!(policy::can_probe_for_auto_summary(1, 2, true));
    assert!(!policy::can_probe_for_auto_summary(0, 2, true));
}

#[test]
fn requires_deep_scan_for_auto_summary() {
    let options = ScanOptions::default();
    let scan = target("/scan");
    assert!(!policy::requires_deep_scan_for_auto_summary(
        "/scan/a", &scan, &options
    ));
    assert!(policy::requires_deep_scan_for_auto_summary(
        "/scan/a/b",
        &scan,
        &options
    ));
    assert!(policy::requires_deep_scan_for_auto_summary(
        "/scan/node_modules",
        &scan,
        &options
    ));
    assert!(!policy::requires_deep_scan_for_auto_summary(
        "/elsewhere/a/b",
        &scan,
        &options
    ));
    let disabled = options_with(|o| {
        o.auto_summarize_directories = false;
    });
    assert!(!policy::requires_deep_scan_for_auto_summary(
        "/scan/a/b",
        &scan,
        &disabled
    ));
    let shallow = options_with(|o| {
        o.auto_summarize_min_depth_for_summarization = Some(1);
    });
    assert!(policy::requires_deep_scan_for_auto_summary(
        "/scan/a", &scan, &shallow
    ));
}

#[test]
fn subtree_scan_options_shift_the_summary_depth() {
    let options = ScanOptions::default();
    let scan = target("/scan");
    let depth = |path: &str| {
        policy::subtree_scan_options(&options, path, &scan).auto_summarize_min_depth_for_summarization
    };
    assert_eq!(depth("/scan"), Some(2));
    assert_eq!(depth("/scan/a"), Some(1));
    assert_eq!(depth("/scan/a/b/c"), Some(0));
    assert_eq!(depth("/scan/node_modules"), Some(0));
    assert_eq!(depth("/elsewhere"), None);
    let disabled = options_with(|o| {
        o.auto_summarize_directories = false;
    });
    assert_eq!(
        policy::subtree_scan_options(&disabled, "/scan/a", &scan),
        disabled
    );
}

#[test]
fn traversal_and_estimate_helpers() {
    let directory = NodeMetadata::new(NodeMetadataSpec {
        is_directory: true,
        ..NodeMetadataSpec::default()
    });
    let package = NodeMetadata::new(NodeMetadataSpec {
        is_directory: true,
        is_package: true,
        ..NodeMetadataSpec::default()
    });
    let dataless = NodeMetadata::new(NodeMetadataSpec {
        is_directory: true,
        is_dataless: true,
        ..NodeMetadataSpec::default()
    });
    let link = NodeMetadata::new(NodeMetadataSpec {
        is_symbolic_link: true,
        ..NodeMetadataSpec::default()
    });
    let options = ScanOptions::default();
    let packages_as_directories = options_with(|o| {
        o.treat_packages_as_directories = true;
    });
    assert!(policy::should_traverse_directory(&directory, &options));
    assert!(!policy::should_traverse_directory(&package, &options));
    assert!(policy::should_traverse_directory(
        &package,
        &packages_as_directories
    ));
    assert!(!policy::should_traverse_directory(&dataless, &options));
    assert!(!policy::should_traverse_directory(&link, &options));

    assert!(policy::is_likely_traversable_directory(
        Some(&directory),
        Some(false)
    ));
    assert!(!policy::is_likely_traversable_directory(Some(&link), Some(true)));
    assert!(policy::is_likely_traversable_directory(None, Some(true)));
    assert!(!policy::is_likely_traversable_directory(None, None));

    let mut volume_root = NodeMetadata::new(NodeMetadataSpec {
        is_directory: true,
        allocated_size: 10,
        ..NodeMetadataSpec::default()
    });
    volume_root.volume_capacity = Some(radix_core::volume::VolumeCapacitySnapshot {
        total_capacity: 1_000,
        available_capacity: 400,
        available_capacity_for_important_usage: None,
    });
    let volume = ScanTarget::new("/Volumes/X", "/Volumes/X", "X", ScanTargetKind::Volume);
    assert_eq!(
        policy::estimated_total_bytes(&volume, &volume_root, Some("hfs")),
        600
    );
    assert_eq!(
        policy::estimated_total_bytes(&volume, &volume_root, Some("apfs")),
        0
    );
    assert_eq!(policy::estimated_total_bytes(&volume, &volume_root, None), 0);
    assert_eq!(
        policy::estimated_total_bytes(&target("/scan"), &volume_root, Some("hfs")),
        0
    );
}
