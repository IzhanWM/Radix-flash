//! Scan-result fingerprints, ported byte-for-byte from the Swift test support
//! files `ScanResultFingerprint.swift` and `FullDiskScanScalingBenchmarkTests.swift`.
//!
//! These are the parity oracle between the Swift and Rust scanners: equal
//! fingerprints mean equal trees, totals and warnings. Every value is fed to
//! a 64-bit FNV-1a hash as length-prefixed UTF-8 strings and big-endian
//! integers, and the result is printed as 16 lowercase hex digits.

use std::cmp::Ordering;
use std::fmt;

use crate::math::adding_clamped;
use crate::record::{FileIdentity, FileNodeRecord, ScanWarning};
use crate::text::swift_string_cmp;
use crate::tree::TreeView;

const OFFSET_BASIS: u64 = 14_695_981_039_346_656_037;
const PRIME: u64 = 1_099_511_628_211;

/// The 64-bit FNV-1a accumulator used by every Radix fingerprint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fingerprint {
    value: u64,
}

impl Default for Fingerprint {
    fn default() -> Self {
        Self { value: OFFSET_BASIS }
    }
}

impl Fingerprint {
    /// A fresh accumulator.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The current hash value.
    #[must_use]
    pub const fn value(&self) -> u64 {
        self.value
    }

    /// Appends a string as its UTF-8 length (`u64`) followed by its bytes.
    pub fn append_str(&mut self, value: &str) {
        self.append_bytes(value.as_bytes());
    }

    /// Appends bytes as their length (`u64`) followed by the bytes.
    pub fn append_bytes(&mut self, value: &[u8]) {
        self.append_u64(value.len() as u64);
        self.write_raw(value);
    }

    /// Appends a signed integer by its two's-complement bit pattern.
    #[allow(clippy::cast_sign_loss)]
    pub fn append_i64(&mut self, value: i64) {
        self.append_u64(value as u64);
    }

    /// Appends an unsigned integer as 8 big-endian bytes.
    pub fn append_u64(&mut self, value: u64) {
        self.write_raw(&value.to_be_bytes());
    }

    /// Appends a boolean as one byte, 1 or 0.
    pub fn append_bool(&mut self, value: bool) {
        self.write_raw(&[u8::from(value)]);
    }

    fn write_raw(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.value ^= u64::from(byte);
            self.value = self.value.wrapping_mul(PRIME);
        }
    }
}

impl fmt::Display for Fingerprint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{:016x}", self.value)
    }
}

/// Fingerprint of every node in preorder: identity, path, name, sizes,
/// counts, flags, modification time, file and clone identity, and child order.
#[must_use]
pub fn tree_fingerprint<T: TreeView>(tree: &T) -> String {
    let mut fingerprint = Fingerprint::new();
    for index in tree.preorder() {
        let node = tree.node(index);
        append_node(&mut fingerprint, node);
        let children = tree.children(index);
        fingerprint.append_i64(children.len() as i64);
        for &child in children {
            fingerprint.append_str(&tree.node(child).id);
        }
    }
    fingerprint.to_string()
}

fn append_node(fingerprint: &mut Fingerprint, node: &FileNodeRecord) {
    fingerprint.append_str(&node.id);
    fingerprint.append_str(&node.path);
    fingerprint.append_str(&node.name);
    fingerprint.append_i64(node.allocated_size);
    fingerprint.append_i64(node.unduplicated_allocated_size);
    fingerprint.append_i64(node.data_allocated_size);
    fingerprint.append_i64(node.logical_size);
    fingerprint.append_i64(node.descendant_file_count);
    fingerprint.append_u64(node.link_count);
    fingerprint.append_bool(node.is_directory);
    fingerprint.append_bool(node.is_symbolic_link);
    fingerprint.append_bool(node.is_package);
    fingerprint.append_bool(node.is_accessible);
    fingerprint.append_bool(node.is_self_accessible);
    fingerprint.append_bool(node.is_synthetic);
    fingerprint.append_bool(node.is_auto_summarized);
    match node.last_modified {
        Some(stamp) => {
            fingerprint.append_bool(true);
            fingerprint.append_u64(stamp.bit_pattern());
        }
        None => fingerprint.append_bool(false),
    }
    match &node.file_identity {
        Some(FileIdentity::ResourceIdentifier { data, .. }) => {
            fingerprint.append_bool(true);
            fingerprint.append_u64(0);
            fingerprint.append_bytes(data);
        }
        Some(FileIdentity::FileSystem { device, inode, .. }) => {
            fingerprint.append_bool(true);
            fingerprint.append_u64(1);
            fingerprint.append_u64(*device);
            fingerprint.append_u64(*inode);
        }
        None => fingerprint.append_bool(false),
    }
    match node.clone_identity {
        Some(clone) => {
            fingerprint.append_bool(true);
            fingerprint.append_u64(clone.device);
            fingerprint.append_u64(clone.clone_id);
        }
        None => fingerprint.append_bool(false),
    }
}

/// Order-independent warning fingerprint: warnings are sorted by category,
/// path and message first.
#[must_use]
pub fn warning_fingerprint(warnings: &[ScanWarning]) -> String {
    let mut sorted: Vec<&ScanWarning> = warnings.iter().collect();
    sorted.sort_by(|lhs, rhs| warning_order(lhs, rhs));
    warning_fingerprint_of(sorted.into_iter())
}

/// Warning fingerprint that also captures the order warnings arrived in.
#[must_use]
pub fn ordered_warning_fingerprint(warnings: &[ScanWarning]) -> String {
    warning_fingerprint_of(warnings.iter())
}

fn warning_fingerprint_of<'a>(warnings: impl ExactSizeIterator<Item = &'a ScanWarning>) -> String {
    let mut fingerprint = Fingerprint::new();
    fingerprint.append_i64(warnings.len() as i64);
    for warning in warnings {
        fingerprint.append_str(warning.category.raw_value());
        fingerprint.append_str(&warning.path);
        fingerprint.append_str(&warning.message);
    }
    fingerprint.to_string()
}

fn warning_order(lhs: &ScanWarning, rhs: &ScanWarning) -> Ordering {
    lhs.category
        .raw_value()
        .cmp(rhs.category.raw_value())
        .then_with(|| swift_string_cmp(&lhs.path, &rhs.path))
        .then_with(|| swift_string_cmp(&lhs.message, &rhs.message))
}

/// Fingerprint of a scan's headline numbers: target path, root sizes, file
/// count and the sorted warning fingerprint.
#[must_use]
pub fn semantic_fingerprint(
    target_path: &str,
    root: &FileNodeRecord,
    file_count: i64,
    warnings: &[ScanWarning],
) -> String {
    let mut fingerprint = Fingerprint::new();
    fingerprint.append_str(target_path);
    fingerprint.append_i64(root.allocated_size);
    fingerprint.append_i64(root.unduplicated_allocated_size);
    fingerprint.append_i64(root.data_allocated_size);
    fingerprint.append_i64(root.logical_size);
    fingerprint.append_i64(file_count);
    fingerprint.append_str(&warning_fingerprint(warnings));
    fingerprint.to_string()
}

/// Packages and auto-summarised folders in a scan, used to check that two
/// runs chose the same representation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepresentationStats {
    pub package_nodes: i64,
    pub auto_summarized_nodes: i64,
    pub summarized_descendant_files: i64,
    pub fingerprint: String,
}

/// Per-user temporary and cache folders. Processes write there during a
/// benchmark, so their representation changes from run to run.
pub const EPHEMERAL_ROOT_PATH: &str = "/private/var/folders";

/// The folder to leave out of [`representation_stats`] when scanning
/// `target_path`: the ephemeral root if it lies inside the target.
#[must_use]
pub fn representation_excluded_path(target_path: &str) -> Option<&'static str> {
    let prefix = if target_path.ends_with('/') {
        target_path.to_owned()
    } else {
        format!("{target_path}/")
    };
    EPHEMERAL_ROOT_PATH
        .starts_with(&prefix)
        .then_some(EPHEMERAL_ROOT_PATH)
}

/// Counts and fingerprints packages and auto-summarised folders outside
/// `excluded_path`.
#[must_use]
pub fn representation_stats<T: TreeView>(tree: &T, excluded_path: Option<&str>) -> RepresentationStats {
    let excluded_prefix = excluded_path.map(|path| format!("{path}/"));
    let mut stats = RepresentationStats {
        package_nodes: 0,
        auto_summarized_nodes: 0,
        summarized_descendant_files: 0,
        fingerprint: String::new(),
    };
    let mut represented = Vec::new();
    for index in tree.preorder() {
        let node = tree.node(index);
        if !(node.is_package || node.is_auto_summarized) {
            continue;
        }
        if let (Some(path), Some(prefix)) = (excluded_path, &excluded_prefix)
            && (node.id == path || node.id.starts_with(prefix.as_str()))
        {
            continue;
        }
        if node.is_package {
            stats.package_nodes += 1;
        }
        if node.is_auto_summarized {
            stats.auto_summarized_nodes += 1;
        }
        stats.summarized_descendant_files = adding_clamped(
            stats.summarized_descendant_files,
            node.descendant_file_count.max(0),
        );
        represented.push(format!(
            "{}{}{}",
            if node.is_package { "P" } else { "-" },
            if node.is_auto_summarized { "S" } else { "-" },
            node.id
        ));
    }
    represented.sort_by(|lhs, rhs| swift_string_cmp(lhs, rhs));
    let mut fingerprint = Fingerprint::new();
    for path in &represented {
        fingerprint.append_str(path);
    }
    stats.fingerprint = fingerprint.to_string();
    stats
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::{CloneIdentity, RecordSpec, Timestamp, WarningCategory};
    use crate::tree::{FileTree, TreeBuilder};

    // Known answers below come from an independent Python implementation
    // written from the Swift source, not from this code.

    #[test]
    fn hash_matches_published_fnv1a_vectors() {
        for (input, expected) in [
            (&b""[..], 0xcbf2_9ce4_8422_2325),
            (b"a", 0xaf63_dc4c_8601_ec8c),
            (b"foobar", 0x8594_4171_f739_67e8),
        ] {
            let mut fingerprint = Fingerprint::new();
            fingerprint.write_raw(input);
            assert_eq!(fingerprint.value(), expected);
        }
    }

    fn fixture(
        file_identity: FileIdentity,
        clone_identity: Option<CloneIdentity>,
        last_modified: Timestamp,
    ) -> FileTree {
        FileTree::single(FileNodeRecord::new(RecordSpec {
            id: "/fingerprint.dat".into(),
            path: "/fingerprint.dat".into(),
            name: "fingerprint.dat".into(),
            allocated_size: 4_096,
            data_allocated_size: Some(2_048),
            logical_size: 1_024,
            descendant_file_count: 1,
            last_modified: Some(last_modified),
            file_identity: Some(file_identity),
            link_count: 2,
            clone_identity,
            ..RecordSpec::default()
        }))
    }

    fn baseline_fixture() -> FileTree {
        fixture(
            FileIdentity::file_system(1, 2),
            Some(CloneIdentity {
                device: 1,
                clone_id: 3,
            }),
            Timestamp::from_reference_seconds(1.0),
        )
    }

    #[test]
    fn fixture_fingerprint_matches_reference() {
        assert_eq!(tree_fingerprint(&baseline_fixture()), "ae052189d17a1d3e");
    }

    #[test]
    fn result_fingerprint_covers_identity_clone_and_modification_time() {
        // Port of testResultFingerprintCoversIdentityCloneAndModificationTime.
        let baseline = tree_fingerprint(&baseline_fixture());
        let clone = Some(CloneIdentity {
            device: 1,
            clone_id: 3,
        });
        let stamp = Timestamp::from_reference_seconds(1.0);
        assert_ne!(
            tree_fingerprint(&fixture(FileIdentity::file_system(1, 3), clone, stamp)),
            baseline
        );
        assert_ne!(
            tree_fingerprint(&fixture(
                FileIdentity::file_system(1, 2),
                Some(CloneIdentity {
                    device: 1,
                    clone_id: 4
                }),
                stamp
            )),
            baseline
        );
        assert_ne!(
            tree_fingerprint(&fixture(
                FileIdentity::file_system(1, 2),
                clone,
                Timestamp::from_reference_seconds(2.0)
            )),
            baseline
        );
    }

    #[test]
    fn multi_node_tree_fingerprint_matches_reference() {
        let mut builder = TreeBuilder::new(FileNodeRecord::new(RecordSpec {
            id: "/r".into(),
            path: "/r".into(),
            name: "r".into(),
            is_directory: true,
            allocated_size: 8_192,
            logical_size: 10,
            descendant_file_count: 2,
            last_modified: Some(Timestamp::from_reference_seconds(-0.5)),
            ..RecordSpec::default()
        }));
        let root = builder.root();
        builder.push_child(
            root,
            FileNodeRecord::new(RecordSpec {
                id: "/r/a\u{e9}".into(),
                path: "/r/a\u{e9}".into(),
                name: "a\u{e9}".into(),
                allocated_size: 8_192,
                data_allocated_size: Some(4_096),
                logical_size: 7,
                descendant_file_count: 1,
                file_identity: Some(FileIdentity::resource_identifier(vec![1, 2, 255])),
                ..RecordSpec::default()
            }),
        );
        builder.push_child(
            root,
            FileNodeRecord::new(RecordSpec {
                id: "/r/link".into(),
                path: "/r/link".into(),
                name: "link".into(),
                is_symbolic_link: true,
                logical_size: 3,
                is_accessible: false,
                is_self_accessible: false,
                ..RecordSpec::default()
            }),
        );
        assert_eq!(tree_fingerprint(&builder.build()), "0850d1e73cc477be");
    }

    fn warning(path: &str, message: &str, category: WarningCategory) -> ScanWarning {
        ScanWarning::new(path, message, category)
    }

    #[test]
    fn warning_fingerprints_match_reference() {
        let warnings = [
            warning("/a", "Denied", WarningCategory::PermissionDenied),
            warning("/b", "Unavailable", WarningCategory::FileSystem),
        ];
        assert_eq!(warning_fingerprint(&warnings), "492a412254b46bc5");
        assert_eq!(ordered_warning_fingerprint(&warnings), "5565a755c710fe77");
    }

    #[test]
    fn warning_fingerprint_covers_category_path_and_message() {
        // Port of testWarningFingerprintCoversCategoryPathAndMessage.
        let baseline =
            warning_fingerprint(&[warning("/blocked", "Denied", WarningCategory::PermissionDenied)]);
        for changed in [
            warning("/blocked", "Denied", WarningCategory::FileSystem),
            warning("/other", "Denied", WarningCategory::PermissionDenied),
            warning("/blocked", "Unavailable", WarningCategory::PermissionDenied),
        ] {
            assert_ne!(warning_fingerprint(&[changed]), baseline);
        }
    }

    #[test]
    fn warning_fingerprint_separates_delimiter_bearing_fields() {
        // Port of testWarningFingerprintSeparatesDelimiterBearingFields.
        assert_ne!(
            warning_fingerprint(&[warning(
                "/blocked|detail",
                "Denied",
                WarningCategory::PermissionDenied
            )]),
            warning_fingerprint(&[warning(
                "/blocked",
                "detail|Denied",
                WarningCategory::PermissionDenied
            )])
        );
    }

    #[test]
    fn warning_fingerprints_expose_order_without_changing_set_identity() {
        // Port of testWarningFingerprintsExposeOrderWithoutChangingSetIdentity.
        let warnings = vec![
            warning("/first", "Denied", WarningCategory::PermissionDenied),
            warning("/second", "Unavailable", WarningCategory::FileSystem),
        ];
        let reversed: Vec<_> = warnings.iter().rev().cloned().collect();
        assert_eq!(warning_fingerprint(&warnings), warning_fingerprint(&reversed));
        assert_ne!(
            ordered_warning_fingerprint(&warnings),
            ordered_warning_fingerprint(&reversed)
        );
    }

    #[test]
    fn semantic_fingerprint_matches_reference() {
        let root = FileNodeRecord::new(RecordSpec {
            allocated_size: 8_192,
            logical_size: 10,
            is_directory: true,
            ..RecordSpec::default()
        });
        let warnings = [
            warning("/b", "Unavailable", WarningCategory::FileSystem),
            warning("/a", "Denied", WarningCategory::PermissionDenied),
        ];
        assert_eq!(
            semantic_fingerprint("/r", &root, 1, &warnings),
            "9317f38fac1e39dd"
        );
    }

    #[test]
    fn representation_skips_ephemeral_folder_only_when_inside_target() {
        assert_eq!(representation_excluded_path("/"), Some(EPHEMERAL_ROOT_PATH));
        assert_eq!(
            representation_excluded_path("/private"),
            Some(EPHEMERAL_ROOT_PATH)
        );
        assert_eq!(
            representation_excluded_path("/private/"),
            Some(EPHEMERAL_ROOT_PATH)
        );
        assert_eq!(representation_excluded_path("/Applications"), None);
        assert_eq!(representation_excluded_path("/private/var/folders"), None);
    }

    #[test]
    fn representation_counts_packages_and_summaries_outside_excluded_path() {
        let mut builder = TreeBuilder::new(FileNodeRecord::new(RecordSpec {
            id: "/".into(),
            is_directory: true,
            ..RecordSpec::default()
        }));
        let root = builder.root();
        for (id, package, summarized, count) in [
            ("/Applications/App.app", true, false, 10),
            ("/Users/me/node_modules", false, true, 6_000),
            ("/private/var/folders/x", false, true, 9_000),
        ] {
            builder.push_child(
                root,
                FileNodeRecord::new(RecordSpec {
                    id: id.into(),
                    is_directory: true,
                    is_package: package,
                    is_auto_summarized: summarized,
                    descendant_file_count: count,
                    ..RecordSpec::default()
                }),
            );
        }
        let stats = representation_stats(&builder.build(), representation_excluded_path("/"));
        assert_eq!(stats.package_nodes, 1);
        assert_eq!(stats.auto_summarized_nodes, 1);
        assert_eq!(stats.summarized_descendant_files, 6_010);

        // Sorted: '-' (0x2D) orders before 'P' (0x50).
        let mut expected = Fingerprint::new();
        expected.append_str("-S/Users/me/node_modules");
        expected.append_str("P-/Applications/App.app");
        assert_eq!(stats.fingerprint, expected.to_string());
    }
}
