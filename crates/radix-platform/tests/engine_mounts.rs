//! macOS RAM-disk ports of `ScanVolumeBoundaryPolicyTests.swift`: a volume
//! mounted inside the scanned folder becomes a leaf with one boundary
//! warning, whether it is a foreign volume or another volume of the same
//! APFS container.
//!
//! Like the Swift tests they mount disks, so they run only with
//! `RADIX_MOUNT_TESTS=1` (macOS may ask for access to each new volume).
#![cfg(target_os = "macos")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use radix_core::Cancelled;
use radix_core::snapshot::{ScanOptions, ScanSnapshot, ScanTarget};
use radix_fs::macos::MacFileSystem;
use radix_scan::engine::ScanEngine;
use radix_scan::warnings::make_errno_warning;

fn mount_tests_enabled() -> bool {
    let enabled = std::env::var("RADIX_MOUNT_TESTS").is_ok_and(|value| value == "1");
    if !enabled {
        eprintln!("skipped: set RADIX_MOUNT_TESTS=1 to mount RAM disks");
    }
    enabled
}

/// How long one `hdiutil`/`diskutil` command may take, as in Swift.
const COMMAND_TIME_LIMIT: Duration = Duration::from_secs(60);

/// Runs a command and returns its standard output, or why it failed. A
/// command still running after [`COMMAND_TIME_LIMIT`] is killed.
fn run(program: &str, arguments: &[&str]) -> Result<String, String> {
    let command = format!("{program} {}", arguments.join(" "));
    eprintln!("running: {command}");
    let mut child = Command::new(program)
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("{program}: {error}"))?;
    let started = Instant::now();
    while child.try_wait().map_err(|error| error.to_string())?.is_none() {
        if started.elapsed() > COMMAND_TIME_LIMIT {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("{command} did not exit within {COMMAND_TIME_LIMIT:?}"));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let output = child.wait_with_output().map_err(|error| error.to_string())?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(format!(
            "{command} exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

/// Swift's `Test.cancel` when a fixture cannot be built: the runner may not
/// allow RAM disks or APFS containers.
fn skip_without_fixture(error: &str) {
    eprintln!("skipped: the RAM-disk fixture could not be built: {error}");
}

/// A RAM disk device, detached (with everything mounted from it) on drop.
struct RamDisk(String);

impl RamDisk {
    fn attach(sectors: u64) -> Result<Self, String> {
        let output = run(
            "/usr/bin/hdiutil",
            &["attach", "-nomount", &format!("ram://{sectors}")],
        )?;
        let device = output
            .split_whitespace()
            .next()
            .ok_or_else(|| format!("hdiutil attach printed no device: {output}"))?;
        Ok(Self(device.to_owned()))
    }
}

impl Drop for RamDisk {
    fn drop(&mut self) {
        let _ = run("/usr/bin/hdiutil", &["detach", &self.0, "-force"]);
    }
}

/// Swift `NestedAPFSVolumes.operationDisk`.
fn operation_disk(output: &str) -> Result<String, String> {
    output
        .lines()
        .find(|line| line.starts_with("Disk from APFS operation: "))
        .and_then(|line| line.split(' ').next_back())
        .map(str::to_owned)
        .ok_or_else(|| format!("diskutil apfs printed no disk: {output}"))
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "radix-mounts-{label}-{}-{}",
            std::process::id(),
            radix_core::snapshot::new_snapshot_id()
        ));
        fs::create_dir_all(&path).unwrap();
        Self(fs::canonicalize(&path).unwrap())
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn never() -> Result<(), Cancelled> {
    Ok(())
}

/// Scans `root` on another thread and fails the test if the scan takes
/// more than two minutes, so a hang fails clearly instead of stalling CI.
fn scan(root: &Path) -> ScanSnapshot {
    let root = root.to_str().unwrap().to_owned();
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let engine = ScanEngine::new(Arc::new(MacFileSystem))
            .with_metadata_loader(radix_platform::scan_metadata_loader())
            .with_conditions(radix_platform::system_conditions());
        let target = ScanTarget::from_path(&root, None, None);
        let _ = sender.send(engine.scan(&target, &ScanOptions::default(), |_| {}, never));
    });
    receiver
        .recv_timeout(Duration::from_secs(120))
        .expect("the scan finishes within two minutes")
        .expect("scan succeeds")
}

/// The mount point is a childless leaf, nothing is counted, and the only
/// warning is the `EXDEV` boundary warning at the mount point.
fn assert_mount_is_leaf(snapshot: &ScanSnapshot, mount_point: &Path) {
    let name = mount_point.file_name().unwrap().to_str().unwrap();
    let mount = snapshot
        .tree_store
        .children(None)
        .into_iter()
        .find(|node| node.name == name)
        .unwrap_or_else(|| panic!("no node for the mount point {name}"))
        .clone();
    assert!(!snapshot.tree_store.contains_children(Some(&mount.id)));
    assert_eq!(snapshot.root().allocated_size, 0);
    let boundary = make_errno_warning(mount_point.to_str().unwrap(), libc::EXDEV);
    let messages: Vec<&str> = snapshot
        .scan_warnings
        .iter()
        .map(|warning| warning.message.as_str())
        .collect();
    assert_eq!(messages, [boundary.message.as_str()]);
    let warned: Vec<&str> = snapshot
        .scan_warnings
        .iter()
        .map(|warning| warning.path.rsplit('/').next().unwrap_or(""))
        .collect();
    assert_eq!(warned, [name]);
}

#[test]
fn mounted_volume_inside_scanned_folder_becomes_leaf() {
    if !mount_tests_enabled() {
        return;
    }
    let root = TempDir::new("foreign");
    let mount_point = root.0.join("Mounted");
    fs::create_dir(&mount_point).unwrap();
    let fixture = (|| {
        let disk = RamDisk::attach(4096)?;
        run("/sbin/newfs_hfs", &[&disk.0])?;
        run(
            "/usr/sbin/diskutil",
            &["mount", "-mountPoint", mount_point.to_str().unwrap(), &disk.0],
        )?;
        Ok::<_, String>(disk)
    })();
    let _disk = match fixture {
        Ok(disk) => disk,
        Err(error) => return skip_without_fixture(&error),
    };
    fs::write(mount_point.join("foreign.bin"), vec![0x5A; 64 * 1024]).unwrap();

    let snapshot = scan(&root.0);
    assert_mount_is_leaf(&snapshot, &mount_point);
}

#[test]
fn same_container_mount_inside_scanned_folder_becomes_leaf() {
    if !mount_tests_enabled() {
        return;
    }
    let fixture = (|| {
        let disk = RamDisk::attach(1_056_768)?;
        let container = operation_disk(&run("/usr/sbin/diskutil", &["apfs", "createContainer", &disk.0])?)?;
        let name = format!(
            "RadixBoundary-{:08x}",
            radix_core::snapshot::new_snapshot_id() % 0x1_0000_0000
        );
        let add_volume = |volume: &str| {
            operation_disk(&run(
                "/usr/sbin/diskutil",
                &["apfs", "addVolume", &container, "APFS", volume, "-nomount"],
            )?)
        };
        let outer = add_volume(&name)?;
        let inner = add_volume(&format!("{name}-Inner"))?;
        run("/usr/sbin/diskutil", &["mount", "nobrowse", &outer])?;
        let scanned = PathBuf::from(format!("/Volumes/{name}/Scanned"));
        let inner_mount = scanned.join("Mounted");
        fs::create_dir_all(&inner_mount).map_err(|error| error.to_string())?;
        run(
            "/usr/sbin/diskutil",
            &[
                "mount",
                "nobrowse",
                "-mountPoint",
                inner_mount.to_str().unwrap(),
                &inner,
            ],
        )?;
        Ok::<_, String>((disk, scanned, inner_mount))
    })();
    let (_disk, scanned, inner_mount) = match fixture {
        Ok(fixture) => fixture,
        Err(error) => return skip_without_fixture(&error),
    };
    fs::write(inner_mount.join("inner.bin"), vec![0x5A; 64 * 1024]).unwrap();

    let snapshot = scan(&scanned);
    assert_mount_is_leaf(&snapshot, &inner_mount);
}
