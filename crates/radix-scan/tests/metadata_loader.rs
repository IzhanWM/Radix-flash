//! Port of `ScanMetadataLoaderTests.swift`, adapted to metadata read through
//! [`radix_fs::FileSystem`]: link counts and `lstat` identities come with
//! every entry, so the Foundation fallbacks for missing link counts are
//! tested at the cache level, and Foundation's resource identifier is a test
//! provider.

mod common;

use std::collections::HashMap;
use std::io;
use std::os::unix::fs::symlink;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use common::{TempDir, never};
use radix_core::record::{CloneIdentity, FileIdentity, ResourceEvidence};
use radix_core::shared_allocation::SharedAllocationOwnerAccumulator;
use radix_fs::posix::{PosixDirectory, PosixFileSystem};
use radix_fs::{Directory, EntryMetadata, FileSystem, VolumeCapacity};
use radix_scan::metadata::{
    CloneMappingCapabilityCache, CloneProbeResult, FileIdentityExt, LinkCountCapabilityCache,
    LinkCountProbeResult, NodeMetadata, NodeMetadataSpec, ScanMetadataLoader, is_dataless,
};
use radix_scan::policy::FirmlinkRoots;

fn entry(spec: impl FnOnce(&mut EntryMetadata)) -> EntryMetadata {
    let mut metadata = EntryMetadata {
        is_directory: false,
        is_symbolic_link: false,
        is_dataless: false,
        is_hidden: false,
        logical_size: 0,
        allocated_size: 0,
        data_allocated_size: 0,
        last_modified: None,
        is_readable: true,
        file_identity: None,
        is_mount_point: false,
        link_count: 1,
        clone_identity: None,
        may_share_data_blocks: false,
        finder_package_flag: None,
    };
    spec(&mut metadata);
    metadata
}

/// A file system answering `metadata` from a table, counting the calls.
#[derive(Default)]
struct FakeFileSystem {
    entries: Mutex<HashMap<String, EntryMetadata>>,
    metadata_calls: AtomicUsize,
}

impl FakeFileSystem {
    fn with(entries: &[(&str, EntryMetadata)]) -> Self {
        let fs = Self::default();
        for (path, metadata) in entries {
            fs.set(path, metadata.clone());
        }
        fs
    }

    fn set(&self, path: &str, metadata: EntryMetadata) {
        self.entries.lock().unwrap().insert(path.to_owned(), metadata);
    }
}

impl FileSystem for FakeFileSystem {
    type Dir = PosixDirectory;

    fn open_directory(&self, _path: &str) -> io::Result<PosixDirectory> {
        Err(io::Error::from_raw_os_error(libc::ENOSYS))
    }

    fn metadata(&self, path: &str) -> io::Result<EntryMetadata> {
        self.metadata_calls.fetch_add(1, Ordering::Relaxed);
        self.entries
            .lock()
            .unwrap()
            .get(path)
            .cloned()
            .ok_or_else(|| io::Error::from_raw_os_error(libc::ENOENT))
    }

    fn volume_capacity(&self, _path: &str) -> io::Result<VolumeCapacity> {
        Ok(VolumeCapacity {
            total: 1_000,
            available: 250,
            available_for_important_usage: None,
        })
    }
}

fn resource_identifier(file_id: u64, token: u64) -> Vec<u8> {
    let mut data = file_id.to_le_bytes().to_vec();
    data.extend_from_slice(&token.to_le_bytes());
    data
}

fn loader() -> ScanMetadataLoader {
    ScanMetadataLoader::new().with_firmlinks(Arc::new(FirmlinkRoots::empty()))
}

#[test]
fn metadata_reuses_status_identity_and_allocation() {
    let identity = FileIdentity::file_system(7, 42);
    let fs = FakeFileSystem::with(&[(
        "/virtual/file",
        entry(|e| {
            e.is_dataless = true;
            e.file_identity = Some(identity.clone());
            e.link_count = 3;
            e.allocated_size = 8_192;
            e.data_allocated_size = 8_192;
        }),
    )]);
    let metadata = loader().metadata(&fs, "/virtual/file", false).unwrap();
    assert!(metadata.is_dataless);
    assert_eq!(metadata.file_identity, Some(identity));
    assert_eq!(metadata.link_count, 3);
    assert_eq!(metadata.allocated_size, 8_192);
    assert_eq!(metadata.data_allocated_size, 8_192);
    assert_eq!(fs.metadata_calls.load(Ordering::Relaxed), 1);
}

#[test]
fn reused_status_does_not_mask_directory_replacement() {
    let root = TempDir::new("metadata-replacement");
    let directory = root.join("directory");
    std::fs::create_dir(&directory).unwrap();
    let loader = loader();
    let fs = PosixFileSystem;
    let original = loader
        .metadata(&fs, &directory, false)
        .unwrap()
        .file_identity
        .unwrap();
    loader
        .validate_file_system_identity(&fs, Some(&original), &directory)
        .unwrap();
    std::fs::rename(&directory, root.join("old")).unwrap();
    std::fs::create_dir(&directory).unwrap();

    let error = loader
        .validate_file_system_identity(&fs, Some(&original), &directory)
        .unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::ESTALE));
    assert_ne!(
        loader.metadata(&fs, &directory, false).unwrap().file_identity,
        Some(original)
    );
}

/// Swift `testPrefetchedFileMetadataDoesNotAdoptReplacementIdentity` for a
/// file: the prefetched resource identity survives a replacement at the path,
/// and gains no scan device from the replacement's `lstat`.
#[test]
fn prefetched_file_metadata_does_not_adopt_replacement_identity() {
    let original = FileIdentity::resource_identifier(resource_identifier(42, 9));
    let provider_identity = original.clone();
    let loader = loader().with_resource_identity(Arc::new(move |_| Some(provider_identity.clone())));
    let fs = FakeFileSystem::default();

    let before = entry(|e| e.file_identity = Some(FileIdentity::file_system(7, 42)));
    let metadata = loader.prefetched_metadata(&fs, "/virtual/file.bin", &before, false, true);
    assert_eq!(metadata.file_identity, Some(original.clone()));
    assert_eq!(
        metadata.file_identity.unwrap().scan_file_system_identity(),
        Some(FileIdentity::file_system(7, 42))
    );

    let replaced = entry(|e| e.file_identity = Some(FileIdentity::file_system(7, 43)));
    let metadata = loader.prefetched_metadata(&fs, "/virtual/file.bin", &replaced, false, true);
    assert_eq!(metadata.file_identity, Some(original));
    assert_eq!(metadata.file_identity.unwrap().scan_file_system_identity(), None);
}

#[test]
fn file_system_identity_validation_fails_closed_for_missing_or_changed_identity() {
    let expected = FileIdentity::file_system(7, 42);
    for current in [None, Some(FileIdentity::file_system(7, 43))] {
        let fs =
            FakeFileSystem::with(&[("/virtual/directory", entry(|e| e.file_identity = current.clone()))]);
        let error = loader()
            .validate_file_system_identity(&fs, Some(&expected), "/virtual/directory")
            .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ESTALE));
    }
    // A missing path fails closed too; best-effort callers pass no identity.
    let fs = FakeFileSystem::default();
    assert!(
        loader()
            .validate_file_system_identity(&fs, Some(&expected), "/missing")
            .is_err()
    );
    loader()
        .validate_file_system_identity(&fs, None, "/missing")
        .unwrap();
    let resource = FileIdentity::resource_identifier(vec![1]);
    loader()
        .validate_file_system_identity(&fs, Some(&resource), "/missing")
        .unwrap();
}

#[test]
fn only_dataless_file_status_marks_metadata_as_dataless() {
    assert!(is_dataless(Some(0x4000_0000)));
    assert!(!is_dataless(Some(0x8000)));
    assert!(!is_dataless(Some(0)));
    assert!(!is_dataless(None));
    for dataless in [true, false] {
        let fs = FakeFileSystem::with(&[("/virtual/file.dat", entry(|e| e.is_dataless = dataless))]);
        assert_eq!(
            loader()
                .metadata(&fs, "/virtual/file.dat", false)
                .unwrap()
                .is_dataless,
            dataless
        );
    }
}

#[test]
fn dataless_status_uses_file_type_from_lstat() {
    let fs = FakeFileSystem::with(&[
        (
            "/virtual/cloud-folder",
            entry(|e| {
                e.is_dataless = true;
                e.is_directory = true;
            }),
        ),
        ("/virtual/local", entry(|_| {})),
    ]);
    assert!(
        loader()
            .dataless_status(&fs, "/virtual/cloud-folder")
            .unwrap()
            .is_directory
    );
    assert!(loader().dataless_status(&fs, "/virtual/local").is_none());
}

#[test]
fn unsupported_clone_mapping_volume_is_probed_only_once() {
    let root = TempDir::new("metadata-clone");
    let first = root.join("first.bin");
    let second = root.join("second.bin");
    std::fs::write(&first, [0xA5; 128]).unwrap();
    std::fs::write(&second, [0x5A; 128]).unwrap();
    let probes = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&probes);
    let volume_root = root.str().to_owned();
    let cache = CloneMappingCapabilityCache::new(
        Arc::new(move |_| {
            counter.fetch_add(1, Ordering::Relaxed);
            CloneProbeResult {
                supports_clone_mapping: Some(false),
                ..CloneProbeResult::default()
            }
        }),
        Arc::new(move |_| Some(volume_root.clone())),
    );
    let loader = loader().with_clone_mapping(cache);
    assert_eq!(
        loader
            .metadata(&PosixFileSystem, &first, false)
            .unwrap()
            .clone_identity,
        None
    );
    assert_eq!(
        loader
            .metadata(&PosixFileSystem, &second, false)
            .unwrap()
            .clone_identity,
        None
    );
    assert_eq!(probes.load(Ordering::Relaxed), 1);
}

#[test]
fn root_volume_clone_cache_does_not_mask_mounted_volume() {
    let external = "/Volumes/External/second.bin";
    let external_clone = CloneIdentity {
        device: 2,
        clone_id: 42,
    };
    let cache = CloneMappingCapabilityCache::new(
        Arc::new(move |path| {
            if path == external {
                CloneProbeResult {
                    identity: Some(external_clone),
                    supports_clone_mapping: Some(true),
                    ..CloneProbeResult::default()
                }
            } else {
                CloneProbeResult {
                    supports_clone_mapping: Some(false),
                    ..CloneProbeResult::default()
                }
            }
        }),
        Arc::new(move |path| {
            Some(
                if path == external {
                    "/Volumes/External"
                } else {
                    "/"
                }
                .to_owned(),
            )
        }),
    );
    assert_eq!(cache.clone_metadata("/Users/example/first.bin").0, None);
    assert_eq!(cache.clone_metadata(external).0, Some(external_clone));
}

#[test]
fn clone_capability_cache_normalizes_paths_and_preserves_volume_boundaries() {
    let probes = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&probes);
    let root_path = "/Volumes/Audit Disk #1";
    let sibling_root_path = format!("{root_path}-other");
    let sibling_prefix = format!("{sibling_root_path}/");
    let cache = CloneMappingCapabilityCache::new(
        Arc::new(move |_| {
            counter.fetch_add(1, Ordering::Relaxed);
            CloneProbeResult {
                supports_clone_mapping: Some(false),
                ..CloneProbeResult::default()
            }
        }),
        Arc::new(move |path| {
            Some(if path.starts_with(&sibling_prefix) {
                sibling_root_path.clone()
            } else {
                format!("{root_path}/./")
            })
        }),
    );
    for path in [
        format!("{root_path}/first.bin"),
        format!("{root_path}/nested/../second.bin"),
    ] {
        assert_eq!(cache.clone_metadata(&path).0, None);
    }
    assert_eq!(probes.load(Ordering::Relaxed), 1);
    assert_eq!(
        cache.clone_metadata(&format!("{root_path}-other/third.bin")).0,
        None
    );
    assert_eq!(probes.load(Ordering::Relaxed), 2);
}

#[test]
fn hard_links_deduplicate_across_listing_and_path_metadata() {
    let root = TempDir::new("metadata-hardlinks");
    let original = root.join("a-original.bin");
    let linked = root.join("z-linked.bin");
    std::fs::write(&original, [0xA5; 8_192]).unwrap();
    std::fs::hard_link(&original, &linked).unwrap();

    let loader = loader();
    let fs = PosixFileSystem;
    let mut directory = fs.open_directory(root.str()).unwrap();
    let mut listed = Vec::new();
    while let Some(batch) = directory.read_batch().unwrap() {
        listed.extend(batch.entries);
    }
    let listed_original = listed
        .iter()
        .find(|e| e.name.as_str() == "a-original.bin")
        .unwrap();
    let native = loader.entry_metadata(
        &fs,
        &original,
        "a-original.bin",
        listed_original.metadata.as_ref().unwrap(),
        true,
    );
    assert!(native.allocated_size > 0);
    let native_claim = native
        .shared_allocation_claim(&original, || original.clone())
        .unwrap();

    let linked_entry = fs.metadata(&linked).unwrap();
    for fallback in [
        loader.metadata(&fs, &linked, false).unwrap(),
        loader.atomic_summary_metadata(&fs, &linked, &linked_entry),
    ] {
        assert_eq!(fallback.link_count, 2);
        assert_eq!(fallback.file_identity, native.file_identity);
        let fallback_claim = fallback
            .shared_allocation_claim(&linked, || linked.clone())
            .unwrap();
        let accumulator =
            SharedAllocationOwnerAccumulator::from_claims([native_claim.clone(), fallback_claim]);
        assert_eq!(
            accumulator.duplicate_allocated_size_by_owner(never).unwrap(),
            HashMap::from([(linked.clone(), native.allocated_size)])
        );
    }
}

fn link_count_cache(
    probes: &Arc<AtomicUsize>,
    result: impl Fn(&str) -> LinkCountProbeResult + Send + Sync + 'static,
) -> LinkCountCapabilityCache {
    let counter = Arc::clone(probes);
    LinkCountCapabilityCache::new(Arc::new(move |path| {
        counter.fetch_add(1, Ordering::Relaxed);
        result(path)
    }))
}

#[test]
fn missing_link_count_on_volume_without_hard_links_skips_lstat_after_probe() {
    let probes = Arc::new(AtomicUsize::new(0));
    let cache = link_count_cache(&probes, |_| LinkCountProbeResult {
        volume_root_path: Some("/virtual".to_owned()),
        supports_hard_links: Some(false),
        error_description: None,
    });
    assert!(!cache.requires_file_system_info_when_link_count_missing("/virtual/first.bin", None));
    assert!(!cache.requires_file_system_info_when_link_count_missing("/virtual/second.bin", None));
    assert_eq!(probes.load(Ordering::Relaxed), 1);
}

#[test]
fn missing_link_count_on_hard_link_capable_volume_still_uses_lstat_with_cached_probe() {
    let probes = Arc::new(AtomicUsize::new(0));
    let cache = link_count_cache(&probes, |_| LinkCountProbeResult {
        volume_root_path: Some("/virtual".to_owned()),
        supports_hard_links: Some(true),
        error_description: None,
    });
    assert!(cache.requires_file_system_info_when_link_count_missing("/virtual/first.bin", None));
    assert!(cache.requires_file_system_info_when_link_count_missing("/virtual/second.bin", None));
    assert_eq!(probes.load(Ordering::Relaxed), 1);
}

#[test]
fn no_hard_link_probe_without_volume_root_does_not_cache_whole_root() {
    let probes = Arc::new(AtomicUsize::new(0));
    let cache = link_count_cache(&probes, |path| {
        if path.starts_with("/without/") {
            LinkCountProbeResult {
                volume_root_path: None,
                supports_hard_links: Some(false),
                error_description: None,
            }
        } else {
            LinkCountProbeResult {
                volume_root_path: Some("/with".to_owned()),
                supports_hard_links: Some(true),
                error_description: None,
            }
        }
    });
    assert!(!cache.requires_file_system_info_when_link_count_missing("/without/file.bin", None));
    assert!(cache.requires_file_system_info_when_link_count_missing("/with/file.bin", None));
    assert_eq!(probes.load(Ordering::Relaxed), 2);
    assert!(!cache.requires_file_system_info_when_link_count_missing("/without/file.bin", None));
    assert_eq!(probes.load(Ordering::Relaxed), 3);
    // An unknown answer is conservative.
    let unknown = LinkCountCapabilityCache::default();
    assert!(unknown.requires_file_system_info_when_link_count_missing("/x", None));
}

#[test]
fn visible_symlink_metadata_uses_lstat_identity() {
    let root = TempDir::new("metadata-symlink");
    let target = root.join("target.bin");
    let link = root.join("target-link");
    std::fs::write(&target, [0xA5; 128]).unwrap();
    symlink(&target, &link).unwrap();
    // Foundation is present but reports no resource identifier (Swift's
    // `resourceValuesWithoutIdentity`).
    let loader = loader().with_resource_identity(Arc::new(|_| None));
    let lstat_identity = PosixFileSystem.metadata(&link).unwrap().file_identity;
    let metadata = loader.metadata(&PosixFileSystem, &link, false).unwrap();
    assert!(metadata.is_symbolic_link);
    assert_eq!(metadata.file_identity, lstat_identity);
}

#[test]
fn volume_token_does_not_split_native_hard_link_identity() {
    let native = FileIdentity::file_system(7, 42);
    let enriched = FileIdentity::FileSystem {
        device: 7,
        inode: 42,
        resource_evidence: Some(ResourceEvidence::VolumeToken(123)),
        birth_time: None,
    };
    assert_eq!(native, enriched);
    assert_eq!(
        [native.clone(), enriched.clone()]
            .into_iter()
            .collect::<std::collections::HashSet<_>>()
            .len(),
        1
    );
    assert_eq!(HashMap::from([(native, "owner")]).get(&enriched), Some(&"owner"));
}

#[test]
fn volume_token_preservation_requires_matching_file_id_and_known_encoding() {
    let native = FileIdentity::file_system(7, 42);
    let resource = FileIdentity::resource_identifier(resource_identifier(42, 123));
    let preserved = native
        .clone()
        .preserving_resource_identity(Some(&resource), false);
    let darwin = preserved.darwin_identity().unwrap();
    assert_eq!((darwin.file_id, darwin.volume_token), (42, 123));
    assert_eq!(
        FileIdentity::file_system(7, 43).preserving_resource_identity(Some(&resource), false),
        resource
    );
    assert!(matches!(
        FileIdentity::file_system(7, 43).preserving_resource_identity(Some(&resource), false),
        FileIdentity::ResourceIdentifier { .. }
    ));
    // Directories keep the stat identity even when the namespaces differ.
    assert!(matches!(
        FileIdentity::file_system(7, 43).preserving_resource_identity(Some(&resource), true),
        FileIdentity::FileSystem { inode: 43, .. }
    ));
    assert_eq!(
        native
            .clone()
            .preserving_resource_identity(None, false)
            .darwin_identity(),
        None
    );
    for length in [0, 8, 15, 17, 32] {
        let unfamiliar = FileIdentity::resource_identifier(vec![0; length]);
        assert_eq!(unfamiliar.darwin_identity(), None);
        assert_eq!(
            native
                .clone()
                .preserving_resource_identity(Some(&unfamiliar), false)
                .darwin_identity(),
            None
        );
    }
}

#[test]
fn scan_device_is_only_preserved_for_the_same_file() {
    let resource = FileIdentity::resource_identifier(resource_identifier(42, 9));
    let same = FileIdentity::file_system(7, 42);
    let other = FileIdentity::file_system(7, 43);
    assert!(matches!(
        resource.clone().preserving_scan_device(Some(&same)),
        FileIdentity::ResourceIdentifier {
            scan_device: Some(7),
            ..
        }
    ));
    assert!(matches!(
        resource.clone().preserving_scan_device(Some(&other)),
        FileIdentity::ResourceIdentifier {
            scan_device: None,
            ..
        }
    ));
    assert!(matches!(
        resource.preserving_scan_device(None),
        FileIdentity::ResourceIdentifier {
            scan_device: None,
            ..
        }
    ));
    assert_eq!(same.clone().preserving_scan_device(Some(&other)), same);
}

#[test]
fn directory_metadata_uses_file_system_identity() {
    let root = TempDir::new("metadata-directory");
    std::fs::create_dir(root.join("child")).unwrap();
    let lstat = PosixFileSystem.metadata(root.str()).unwrap();
    let loader = loader().with_resource_identity(Arc::new(|_| {
        Some(FileIdentity::resource_identifier(resource_identifier(1, 2)))
    }));
    let metadata = loader.metadata(&PosixFileSystem, root.str(), false).unwrap();
    assert!(metadata.is_directory);
    assert!(matches!(
        metadata.file_identity,
        Some(FileIdentity::FileSystem { device, inode, .. })
            if Some(FileIdentity::file_system(device, inode)) == lstat.file_identity
    ));
    assert_eq!(metadata.link_count, 1);
}

#[test]
fn atomic_summary_symlink_metadata_skips_lstat_identity() {
    let root = TempDir::new("metadata-atomic-symlink");
    let target = root.join("target.bin");
    let link = root.join("target-link");
    std::fs::write(&target, [0xA5; 128]).unwrap();
    symlink(&target, &link).unwrap();
    let entry = PosixFileSystem.metadata(&link).unwrap();
    let metadata = loader().atomic_summary_metadata(&PosixFileSystem, &link, &entry);
    assert!(metadata.is_symbolic_link);
    assert_eq!(metadata.file_identity, None);
    assert_eq!(metadata.link_count, 1);
}

#[test]
fn listed_mount_points_and_firmlinks_read_the_opened_identity() {
    let opened = FileIdentity::file_system(9, 99);
    let fs = FakeFileSystem::with(&[
        (
            "/Users",
            entry(|e| {
                e.is_directory = true;
                e.file_identity = Some(opened.clone());
            }),
        ),
        (
            "/mnt/disk",
            entry(|e| {
                e.is_directory = true;
                e.file_identity = Some(opened.clone());
            }),
        ),
    ]);
    let listed = |mount: bool| {
        entry(|e| {
            e.is_directory = true;
            e.is_mount_point = mount;
            e.file_identity = Some(FileIdentity::file_system(1, 2));
        })
    };
    let loader = ScanMetadataLoader::new().with_firmlinks(Arc::new(FirmlinkRoots::from_entries(
        &FirmlinkRoots::fallback_entries(),
    )));
    let firmlink = loader.entry_metadata(&fs, "/Users", "Users", &listed(false), true);
    assert_eq!(firmlink.file_identity, Some(opened.clone()));
    let mount = loader.entry_metadata(&fs, "/mnt/disk", "disk", &listed(true), true);
    assert_eq!(mount.file_identity, Some(opened));
    assert!(mount.is_mount_point);
    let ordinary = loader.entry_metadata(&fs, "/mnt/other", "other", &listed(false), true);
    assert_eq!(ordinary.file_identity, Some(FileIdentity::file_system(1, 2)));
    assert_eq!(fs.metadata_calls.load(Ordering::Relaxed), 2);
}

#[test]
fn root_metadata_includes_volume_capacity() {
    let fs = FakeFileSystem::with(&[("/", entry(|e| e.is_directory = true))]);
    let loader = loader().with_important_usage_capacity(Arc::new(|_| Some(400)));
    let metadata = loader.metadata(&fs, "/", true).unwrap();
    let capacity = metadata.volume_capacity.unwrap();
    assert_eq!(
        (
            capacity.total_capacity,
            capacity.available_capacity,
            capacity.available_capacity_for_important_usage
        ),
        (1_000, 250, Some(400))
    );
    assert_eq!(loader.metadata(&fs, "/", false).unwrap().volume_capacity, None);
}

#[test]
fn node_metadata_clamps_data_allocation_and_builds_leaf_records() {
    let metadata = NodeMetadata::new(NodeMetadataSpec {
        allocated_size: 4_096,
        data_allocated_size: Some(8_192),
        logical_size: 10,
        ..NodeMetadataSpec::default()
    });
    assert_eq!(metadata.data_allocated_size, 4_096);
    let negative = NodeMetadata::new(NodeMetadataSpec {
        allocated_size: -5,
        ..NodeMetadataSpec::default()
    });
    assert_eq!(negative.data_allocated_size, 0);

    let node = metadata.file_node("/scan/file.txt");
    assert_eq!(
        (node.id.as_str(), node.name.as_str()),
        ("/scan/file.txt", "file.txt")
    );
    assert_eq!(
        (
            node.allocated_size,
            node.data_allocated_size,
            node.descendant_file_count
        ),
        (4_096, 4_096, 1)
    );
    let directory = NodeMetadata::new(NodeMetadataSpec {
        is_directory: true,
        ..NodeMetadataSpec::default()
    });
    assert_eq!(directory.file_node("/scan/dir").descendant_file_count, 0);
    assert!(
        directory
            .shared_allocation_claim("/scan/dir", || unreachable!())
            .is_none()
    );
}
