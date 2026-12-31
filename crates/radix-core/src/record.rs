//! Node records and identities, ported from `FileNodeRecord.swift`,
//! `ScanMetadataLoader.swift` (`FileIdentity`, `CloneIdentity`) and
//! `ScanSnapshot.swift` (`ScanWarning`).

use std::hash::{Hash, Hasher};

use crate::math::saturating_add;

/// Seconds between 1970-01-01 and Foundation's reference date, 2001-01-01.
pub const UNIX_TO_REFERENCE_DATE_SECONDS: f64 = 978_307_200.0;

/// A point in time stored exactly as Foundation's
/// `Date.timeIntervalSinceReferenceDate`.
///
/// Keeping Swift's representation makes fingerprints and archive values
/// bit-identical with the Swift app.
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd)]
pub struct Timestamp {
    /// Seconds since 2001-01-01 00:00:00 UTC.
    pub since_reference_date: f64,
}

impl Timestamp {
    /// Creates a timestamp from seconds since Foundation's reference date.
    #[must_use]
    pub const fn from_reference_seconds(since_reference_date: f64) -> Self {
        Self { since_reference_date }
    }

    /// Converts a POSIX `timespec` using the same arithmetic as Swift's
    /// `FileIdentity.birthTime(from:)`, so the resulting bits match.
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub fn from_timespec(seconds: i64, nanoseconds: i64) -> Self {
        Self {
            since_reference_date: seconds as f64 - UNIX_TO_REFERENCE_DATE_SECONDS
                + nanoseconds as f64 / 1_000_000_000.0,
        }
    }

    /// The timestamp with these bits, from [`Self::bit_pattern`].
    #[must_use]
    pub const fn from_bit_pattern(bits: u64) -> Self {
        Self::from_reference_seconds(f64::from_bits(bits))
    }

    /// The raw IEEE-754 bits, as Swift's `bitPattern`.
    #[must_use]
    pub const fn bit_pattern(self) -> u64 {
        self.since_reference_date.to_bits()
    }
}

/// APFS clone identity: real device ID plus clone ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CloneIdentity {
    pub device: u64,
    pub clone_id: u64,
}

/// Supplementary evidence attached to a file-system identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResourceEvidence {
    VolumeToken(u64),
    Identifier(Vec<u8>),
}

/// Identity of a file on disk.
///
/// Equality and hashing ignore supplementary metadata (scan device, resource
/// evidence and birth time), exactly as the Swift type does.
#[derive(Clone, Debug)]
pub enum FileIdentity {
    /// An opaque `NSURLFileResourceIdentifierKey` value.
    ResourceIdentifier {
        data: Vec<u8>,
        scan_device: Option<u64>,
        birth_time: Option<Timestamp>,
    },
    /// A device and inode pair.
    FileSystem {
        device: u64,
        inode: u64,
        resource_evidence: Option<ResourceEvidence>,
        birth_time: Option<Timestamp>,
    },
}

impl FileIdentity {
    /// A device and inode identity without supplementary metadata.
    #[must_use]
    pub const fn file_system(device: u64, inode: u64) -> Self {
        Self::FileSystem {
            device,
            inode,
            resource_evidence: None,
            birth_time: None,
        }
    }

    /// A resource-identifier identity without supplementary metadata.
    #[must_use]
    pub const fn resource_identifier(data: Vec<u8>) -> Self {
        Self::ResourceIdentifier {
            data,
            scan_device: None,
            birth_time: None,
        }
    }

    /// The birth time, if known.
    #[must_use]
    pub const fn birth_time(&self) -> Option<Timestamp> {
        match self {
            Self::ResourceIdentifier { birth_time, .. } | Self::FileSystem { birth_time, .. } => *birth_time,
        }
    }
}

impl FileIdentity {
    /// The resource identifier usable as trash evidence, if any.
    #[must_use]
    pub fn trash_resource_identifier(&self) -> Option<&[u8]> {
        match self {
            Self::ResourceIdentifier { data, .. }
            | Self::FileSystem {
                resource_evidence: Some(ResourceEvidence::Identifier(data)),
                ..
            } => Some(data),
            Self::FileSystem { .. } => None,
        }
    }

    /// Whether supplementary evidence shows `other` is a different file that
    /// reuses this identity (different resource identifier or birth time).
    #[must_use]
    pub fn has_conflicting_trash_evidence(&self, other: &Self) -> bool {
        if let (Some(lhs), Some(rhs)) = (
            self.trash_resource_identifier(),
            other.trash_resource_identifier(),
        ) && lhs != rhs
        {
            return true;
        }
        match (self.birth_time(), other.birth_time()) {
            (Some(lhs), Some(rhs)) => lhs != rhs,
            _ => false,
        }
    }

    /// The Darwin file ID and volume token, from a volume token or the known
    /// 16-byte resource-identifier encoding (two little-endian `u64`s).
    #[must_use]
    pub fn darwin_identity(&self) -> Option<DarwinIdentity> {
        match self {
            Self::FileSystem {
                inode,
                resource_evidence: Some(ResourceEvidence::VolumeToken(token)),
                ..
            } => Some(DarwinIdentity {
                file_id: *inode,
                volume_token: *token,
            }),
            Self::FileSystem {
                inode,
                resource_evidence: Some(ResourceEvidence::Identifier(data)),
                ..
            } => DarwinIdentity::decode(data).filter(|identity| identity.file_id == *inode),
            Self::FileSystem { .. } => None,
            Self::ResourceIdentifier { data, .. } => DarwinIdentity::decode(data),
        }
    }

    /// The device and inode form of this identity, when it can be derived.
    #[must_use]
    pub fn scan_file_system_identity(&self) -> Option<Self> {
        match self {
            Self::FileSystem { .. } => Some(self.clone()),
            Self::ResourceIdentifier {
                scan_device,
                birth_time,
                ..
            } => {
                let device = (*scan_device)?;
                let identity = self.darwin_identity()?;
                Some(Self::FileSystem {
                    device,
                    inode: identity.file_id,
                    resource_evidence: None,
                    birth_time: *birth_time,
                })
            }
        }
    }

    /// The form that identities from different sources share where possible,
    /// without supplementary metadata.
    #[must_use]
    pub fn comparable(&self) -> Self {
        match self {
            Self::FileSystem { device, inode, .. } => Self::file_system(*device, *inode),
            Self::ResourceIdentifier { .. } => {
                self.scan_file_system_identity().unwrap_or_else(|| self.clone())
            }
        }
    }

    /// Whether this is a device and inode identity.
    #[must_use]
    pub const fn is_file_system_identity(&self) -> bool {
        matches!(self, Self::FileSystem { .. })
    }

    /// The device of a device and inode identity.
    #[must_use]
    pub const fn file_system_device_id(&self) -> Option<u64> {
        match self {
            Self::FileSystem { device, .. } => Some(*device),
            Self::ResourceIdentifier { .. } => None,
        }
    }
}

/// A Darwin file ID with the volume token that scopes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DarwinIdentity {
    pub file_id: u64,
    pub volume_token: u64,
}

impl DarwinIdentity {
    fn decode(data: &[u8]) -> Option<Self> {
        let bytes: &[u8; 16] = data.try_into().ok()?;
        let (file_id, volume_token) = bytes.split_at(8);
        Some(Self {
            file_id: u64::from_le_bytes(file_id.try_into().ok()?),
            volume_token: u64::from_le_bytes(volume_token.try_into().ok()?),
        })
    }
}

impl PartialEq for FileIdentity {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::ResourceIdentifier { data: lhs, .. }, Self::ResourceIdentifier { data: rhs, .. }) => {
                lhs == rhs
            }
            (
                Self::FileSystem {
                    device: lhs_device,
                    inode: lhs_inode,
                    ..
                },
                Self::FileSystem {
                    device: rhs_device,
                    inode: rhs_inode,
                    ..
                },
            ) => lhs_device == rhs_device && lhs_inode == rhs_inode,
            _ => false,
        }
    }
}

impl Eq for FileIdentity {}

impl Hash for FileIdentity {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self {
            Self::ResourceIdentifier { data, .. } => {
                0_u8.hash(state);
                data.hash(state);
            }
            Self::FileSystem { device, inode, .. } => {
                1_u8.hash(state);
                device.hash(state);
                inode.hash(state);
            }
        }
    }
}

/// One node of a scan tree.
///
/// This is the faithful reference record used by builders, tests and the
/// fingerprint. M1 replaces the in-memory storage with a compact
/// struct-of-arrays store; this type remains the public view of one node.
#[derive(Clone, Debug, PartialEq)]
pub struct FileNodeRecord {
    /// Stable identifier; the absolute path for ordinary nodes.
    pub id: String,
    /// The node's file path (Swift `url.path`).
    pub path: String,
    pub name: String,
    pub is_directory: bool,
    pub is_symbolic_link: bool,
    pub allocated_size: i64,
    pub unduplicated_allocated_size: i64,
    pub data_allocated_size: i64,
    pub logical_size: i64,
    pub descendant_file_count: i64,
    pub last_modified: Option<Timestamp>,
    pub file_identity: Option<FileIdentity>,
    pub link_count: u64,
    pub clone_identity: Option<CloneIdentity>,
    pub may_share_data_blocks: bool,
    pub is_package: bool,
    pub is_accessible: bool,
    pub is_self_accessible: bool,
    pub is_synthetic: bool,
    pub is_auto_summarized: bool,
}

/// Inputs for [`FileNodeRecord::new`], mirroring the Swift initialiser,
/// including its optional `unduplicatedAllocatedSize` and
/// `dataAllocatedSize`.
#[derive(Clone, Debug)]
pub struct RecordSpec {
    pub id: String,
    pub path: String,
    pub name: String,
    pub is_directory: bool,
    pub is_symbolic_link: bool,
    pub allocated_size: i64,
    pub unduplicated_allocated_size: Option<i64>,
    pub data_allocated_size: Option<i64>,
    pub logical_size: i64,
    pub descendant_file_count: i64,
    pub last_modified: Option<Timestamp>,
    pub file_identity: Option<FileIdentity>,
    pub link_count: u64,
    pub clone_identity: Option<CloneIdentity>,
    pub may_share_data_blocks: bool,
    pub is_package: bool,
    pub is_accessible: bool,
    pub is_self_accessible: bool,
    pub is_synthetic: bool,
    pub is_auto_summarized: bool,
}

impl Default for RecordSpec {
    fn default() -> Self {
        Self {
            id: String::new(),
            path: String::new(),
            name: String::new(),
            is_directory: false,
            is_symbolic_link: false,
            allocated_size: 0,
            unduplicated_allocated_size: None,
            data_allocated_size: None,
            logical_size: 0,
            descendant_file_count: 0,
            last_modified: None,
            file_identity: None,
            link_count: 1,
            clone_identity: None,
            may_share_data_blocks: false,
            is_package: false,
            is_accessible: true,
            is_self_accessible: true,
            is_synthetic: false,
            is_auto_summarized: false,
        }
    }
}

/// Inputs for [`FileNodeRecord::directory`].
#[derive(Clone, Debug)]
pub struct DirectorySpec {
    pub id: String,
    pub path: String,
    pub name: String,
    pub last_modified: Option<Timestamp>,
    pub file_identity: Option<FileIdentity>,
    pub link_count: u64,
    pub is_package: bool,
    pub is_accessible: bool,
}

impl FileNodeRecord {
    /// Builds a record with the Swift initialiser's defaulting rules:
    /// unduplicated size defaults to allocated size, and data size defaults
    /// to unduplicated size and is clamped to `0..=unduplicated`.
    #[must_use]
    pub fn new(spec: RecordSpec) -> Self {
        let unduplicated = spec.unduplicated_allocated_size.unwrap_or(spec.allocated_size);
        let data = spec
            .data_allocated_size
            .unwrap_or(unduplicated)
            .max(0)
            .min(unduplicated.max(0));
        Self {
            id: spec.id,
            path: spec.path,
            name: spec.name,
            is_directory: spec.is_directory,
            is_symbolic_link: spec.is_symbolic_link,
            allocated_size: spec.allocated_size,
            unduplicated_allocated_size: unduplicated,
            data_allocated_size: data,
            logical_size: spec.logical_size,
            descendant_file_count: spec.descendant_file_count,
            last_modified: spec.last_modified,
            file_identity: spec.file_identity,
            link_count: spec.link_count,
            clone_identity: spec.clone_identity,
            may_share_data_blocks: spec.may_share_data_blocks,
            is_package: spec.is_package,
            is_accessible: spec.is_accessible,
            is_self_accessible: spec.is_self_accessible,
            is_synthetic: spec.is_synthetic,
            is_auto_summarized: spec.is_auto_summarized,
        }
    }

    /// Builds a directory whose sizes, file count and accessibility are the
    /// totals of `children`, as Swift's `FileNodeRecord.directory`.
    #[must_use]
    pub fn directory<'a>(spec: DirectorySpec, children: impl IntoIterator<Item = &'a Self>) -> Self {
        let totals = ChildTotals::from_children(children);
        Self::new(RecordSpec {
            id: spec.id,
            path: spec.path,
            name: spec.name,
            is_directory: true,
            allocated_size: totals.allocated_size,
            logical_size: totals.logical_size,
            descendant_file_count: totals.descendant_file_count,
            last_modified: spec.last_modified,
            file_identity: spec.file_identity,
            link_count: spec.link_count,
            is_package: spec.is_package,
            is_accessible: spec.is_accessible && totals.children_are_accessible,
            is_self_accessible: spec.is_accessible,
            ..RecordSpec::default()
        })
    }

    /// Whether this node counts as one file in file totals.
    #[must_use]
    pub const fn counts_as_file(&self) -> bool {
        !self.is_directory && !self.is_symbolic_link && !self.is_synthetic
    }
}

/// Saturating totals over a directory's children (Swift
/// `FileNodeChildTotals`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChildTotals {
    pub allocated_size: i64,
    pub logical_size: i64,
    pub descendant_file_count: i64,
    pub children_are_accessible: bool,
}

impl ChildTotals {
    /// Sums sizes and file counts. Symlinks and synthetic nodes are not
    /// counted as files; directories contribute their own file counts.
    #[must_use]
    pub fn from_children<'a>(children: impl IntoIterator<Item = &'a FileNodeRecord>) -> Self {
        let mut totals = Self {
            children_are_accessible: true,
            ..Self::default()
        };
        for child in children {
            totals.allocated_size = saturating_add(totals.allocated_size, child.allocated_size);
            totals.logical_size = saturating_add(totals.logical_size, child.logical_size);
            totals.children_are_accessible = totals.children_are_accessible && child.is_accessible;
            if child.is_directory {
                totals.descendant_file_count =
                    saturating_add(totals.descendant_file_count, child.descendant_file_count);
            } else if child.counts_as_file() {
                totals.descendant_file_count = saturating_add(totals.descendant_file_count, 1);
            }
        }
        totals
    }
}

/// Category of a scan warning. The raw values are part of the fingerprint
/// and the archive format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WarningCategory {
    PermissionDenied,
    FileSystem,
}

impl WarningCategory {
    /// Swift `rawValue`.
    #[must_use]
    pub const fn raw_value(self) -> &'static str {
        match self {
            Self::PermissionDenied => "permissionDenied",
            Self::FileSystem => "fileSystem",
        }
    }
}

/// A problem met while scanning one path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanWarning {
    pub path: String,
    pub message: String,
    pub category: WarningCategory,
    /// Whether the warning means part of the tree may be missing.
    pub affects_coverage: bool,
}

impl ScanWarning {
    /// A warning that affects coverage, the Swift default.
    #[must_use]
    pub fn new(path: impl Into<String>, message: impl Into<String>, category: WarningCategory) -> Self {
        Self {
            path: path.into(),
            message: message.into(),
            category,
            affects_coverage: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str, allocated: i64, logical: i64) -> FileNodeRecord {
        FileNodeRecord::new(RecordSpec {
            id: format!("/root/{name}"),
            path: format!("/root/{name}"),
            name: name.to_owned(),
            allocated_size: allocated,
            logical_size: logical,
            descendant_file_count: 1,
            ..RecordSpec::default()
        })
    }

    #[test]
    fn data_size_defaults_and_clamps_like_swift() {
        let defaulted = FileNodeRecord::new(RecordSpec {
            allocated_size: 100,
            ..RecordSpec::default()
        });
        assert_eq!(defaulted.unduplicated_allocated_size, 100);
        assert_eq!(defaulted.data_allocated_size, 100);

        let clamped_high = FileNodeRecord::new(RecordSpec {
            allocated_size: 100,
            unduplicated_allocated_size: Some(80),
            data_allocated_size: Some(500),
            ..RecordSpec::default()
        });
        assert_eq!(clamped_high.data_allocated_size, 80);

        let clamped_low = FileNodeRecord::new(RecordSpec {
            allocated_size: 100,
            data_allocated_size: Some(-5),
            ..RecordSpec::default()
        });
        assert_eq!(clamped_low.data_allocated_size, 0);

        let negative_unduplicated = FileNodeRecord::new(RecordSpec {
            allocated_size: 100,
            unduplicated_allocated_size: Some(-10),
            ..RecordSpec::default()
        });
        assert_eq!(negative_unduplicated.data_allocated_size, 0);
    }

    #[test]
    fn directory_totals_skip_symlinks_and_synthetic_nodes() {
        let symlink = FileNodeRecord::new(RecordSpec {
            name: "link".into(),
            is_symbolic_link: true,
            allocated_size: 4,
            logical_size: 4,
            ..RecordSpec::default()
        });
        let synthetic = FileNodeRecord::new(RecordSpec {
            name: "System & Unattributed".into(),
            is_synthetic: true,
            allocated_size: 1_000,
            logical_size: 1_000,
            ..RecordSpec::default()
        });
        let nested = FileNodeRecord::new(RecordSpec {
            name: "nested".into(),
            is_directory: true,
            descendant_file_count: 7,
            allocated_size: 70,
            logical_size: 60,
            ..RecordSpec::default()
        });
        let children = [file("a", 10, 5), symlink, synthetic, nested];
        let directory = FileNodeRecord::directory(
            DirectorySpec {
                id: "/root".into(),
                path: "/root".into(),
                name: "root".into(),
                last_modified: None,
                file_identity: None,
                link_count: 1,
                is_package: false,
                is_accessible: true,
            },
            &children,
        );
        assert_eq!(directory.allocated_size, 1_084);
        assert_eq!(directory.logical_size, 1_069);
        assert_eq!(directory.descendant_file_count, 8);
        assert!(directory.is_accessible);
    }

    #[test]
    fn directory_accessibility_rolls_up_but_self_accessibility_does_not() {
        let blocked = FileNodeRecord::new(RecordSpec {
            name: "blocked".into(),
            is_directory: true,
            is_accessible: false,
            is_self_accessible: false,
            ..RecordSpec::default()
        });
        let directory = FileNodeRecord::directory(
            DirectorySpec {
                id: "/root".into(),
                path: "/root".into(),
                name: "root".into(),
                last_modified: None,
                file_identity: None,
                link_count: 1,
                is_package: false,
                is_accessible: true,
            },
            [&blocked],
        );
        assert!(!directory.is_accessible);
        assert!(directory.is_self_accessible);
    }

    #[test]
    fn child_totals_saturate() {
        let children = [file("a", i64::MAX, i64::MAX), file("b", 1, 1)];
        let totals = ChildTotals::from_children(&children);
        assert_eq!(totals.allocated_size, i64::MAX);
        assert_eq!(totals.logical_size, i64::MAX);
    }

    #[test]
    fn file_identity_equality_ignores_supplementary_metadata() {
        let plain = FileIdentity::file_system(1, 2);
        let with_metadata = FileIdentity::FileSystem {
            device: 1,
            inode: 2,
            resource_evidence: Some(ResourceEvidence::VolumeToken(9)),
            birth_time: Some(Timestamp::from_reference_seconds(5.0)),
        };
        assert_eq!(plain, with_metadata);
        assert_ne!(plain, FileIdentity::file_system(1, 3));
        assert_ne!(plain, FileIdentity::resource_identifier(vec![1, 2]));
    }

    #[test]
    fn timestamp_matches_swift_birth_time_arithmetic() {
        let stamp = Timestamp::from_timespec(978_307_201, 500_000_000);
        assert_eq!(stamp.since_reference_date, 1.5);
    }
}
