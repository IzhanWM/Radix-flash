//! Mount tables and volume file-system types (Swift
//! `ScanEngine.defaultMountedFileSystems()` and
//! `ScanEngine.defaultVolumeFileSystemType(for:)`).
//!
//! macOS reads the mount table with `getmntinfo_r_np` and the type with
//! `statfs`, exactly as Swift does. Linux, used for development and tests,
//! reads `/proc/self/mountinfo` and maps the `statfs` magic number to a
//! type name; only "APFS or not" matters to the engine, and Linux never
//! reports APFS.

use crate::policy::ScanMountedFileSystem;

/// The mounted file systems, as Swift `defaultMountedFileSystems()`: the
/// device ID is read (with `lstat` on the mount path) for APFS mounts only.
#[must_use]
pub fn default_mounted_file_systems() -> Vec<ScanMountedFileSystem> {
    platform::mounted_file_systems()
}

/// The file-system type of the volume holding `path` (Swift
/// `defaultVolumeFileSystemType(for:)`), `None` when `statfs` fails.
#[must_use]
pub fn default_volume_file_system_type(path: &str) -> Option<String> {
    platform::volume_file_system_type(path)
}

#[cfg(target_os = "macos")]
mod platform {
    use std::ffi::{CStr, CString, c_char};
    use std::os::unix::fs::MetadataExt;

    use crate::policy::ScanMountedFileSystem;

    unsafe extern "C" {
        /// `int getmntinfo_r_np(struct statfs **mntbufp, int flags)`: like
        /// `getmntinfo`, but the buffer is the caller's and must be freed.
        #[cfg_attr(target_arch = "x86_64", link_name = "getmntinfo_r_np$INODE64")]
        fn getmntinfo_r_np(mntbufp: *mut *mut libc::statfs, flags: libc::c_int) -> libc::c_int;
    }

    fn c_field(field: &[c_char]) -> String {
        // SAFETY: `c_char` and `u8` have the same size and alignment, and
        // the slice stays borrowed for the call.
        let bytes = unsafe { std::slice::from_raw_parts(field.as_ptr().cast::<u8>(), field.len()) };
        let end = bytes.iter().position(|byte| *byte == 0).unwrap_or(bytes.len());
        String::from_utf8_lossy(&bytes[..end]).into_owned()
    }

    pub(super) fn mounted_file_systems() -> Vec<ScanMountedFileSystem> {
        let mut buffer: *mut libc::statfs = std::ptr::null_mut();
        // SAFETY: `buffer` is a valid out-pointer; on success the call stores
        // a malloc'd array of `count` entries there.
        let count = unsafe { getmntinfo_r_np(&raw mut buffer, libc::MNT_NOWAIT) };
        if count <= 0 || buffer.is_null() {
            return Vec::new();
        }
        let count = usize::try_from(count).unwrap_or(0);
        // SAFETY: the kernel filled `count` initialized entries.
        let entries = unsafe { std::slice::from_raw_parts(buffer, count) };
        let mounts = entries
            .iter()
            .filter_map(|entry| {
                let mount_path = c_field(&entry.f_mntonname);
                if mount_path.is_empty() {
                    return None;
                }
                let file_system_type = c_field(&entry.f_fstypename);
                let device_id = if file_system_type == "apfs" {
                    std::fs::symlink_metadata(&mount_path)
                        .ok()
                        .map(|metadata| metadata.dev())
                } else {
                    None
                };
                Some(ScanMountedFileSystem::new(
                    mount_path,
                    c_field(&entry.f_mntfromname),
                    file_system_type,
                    device_id,
                ))
            })
            .collect();
        // SAFETY: `getmntinfo_r_np` allocated the buffer with malloc.
        unsafe { libc::free(buffer.cast()) };
        mounts
    }

    pub(super) fn volume_file_system_type(path: &str) -> Option<String> {
        let path = CString::new(path).ok()?;
        // SAFETY: `statfs` is plain data.
        let mut stats: libc::statfs = unsafe { std::mem::zeroed() };
        // SAFETY: valid C string and out-pointer.
        if unsafe { libc::statfs(path.as_ptr(), &raw mut stats) } != 0 {
            return None;
        }
        // SAFETY: the kernel NUL-terminates `f_fstypename`.
        let name = unsafe { CStr::from_ptr(stats.f_fstypename.as_ptr()) };
        Some(name.to_string_lossy().into_owned())
    }
}

#[cfg(not(target_os = "macos"))]
mod platform {
    use crate::policy::ScanMountedFileSystem;

    pub(super) fn mounted_file_systems() -> Vec<ScanMountedFileSystem> {
        std::fs::read_to_string("/proc/self/mountinfo")
            .map(|contents| super::parse_mountinfo(&contents))
            .unwrap_or_default()
    }

    #[cfg(target_os = "linux")]
    pub(super) fn volume_file_system_type(path: &str) -> Option<String> {
        let path = std::ffi::CString::new(path).ok()?;
        // SAFETY: `statfs` is plain data.
        let mut stats: libc::statfs = unsafe { std::mem::zeroed() };
        // SAFETY: valid C string and out-pointer.
        if unsafe { libc::statfs(path.as_ptr(), &raw mut stats) } != 0 {
            return None;
        }
        #[allow(clippy::unnecessary_cast)]
        let magic = stats.f_type as i64;
        Some(super::linux_file_system_name(magic))
    }

    #[cfg(not(target_os = "linux"))]
    pub(super) fn volume_file_system_type(_path: &str) -> Option<String> {
        None
    }
}

/// Parses `/proc/self/mountinfo`: the mount point (field 5) and, after the
/// ` - ` separator, the type and source. Device IDs are only read for APFS
/// mounts, so they are always `None` here.
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn parse_mountinfo(contents: &str) -> Vec<ScanMountedFileSystem> {
    contents
        .lines()
        .filter_map(|line| {
            let (before, after) = line.split_once(" - ")?;
            let mount_path = unescape_mountinfo(before.split(' ').nth(4)?);
            let mut tail = after.split(' ');
            let file_system_type = tail.next()?.to_owned();
            let device_name = unescape_mountinfo(tail.next().unwrap_or(""));
            (!mount_path.is_empty())
                .then(|| ScanMountedFileSystem::new(mount_path, device_name, file_system_type, None))
        })
        .collect()
}

/// Decodes mountinfo's `\ooo` octal escapes (space, tab, newline, backslash).
fn unescape_mountinfo(field: &str) -> String {
    let bytes = field.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\\'
            && index + 3 < bytes.len()
            && bytes[index + 1..index + 4]
                .iter()
                .all(|byte| (b'0'..=b'7').contains(byte))
        {
            let value = bytes[index + 1..index + 4]
                .iter()
                .fold(0u32, |value, byte| value * 8 + u32::from(byte - b'0'));
            decoded.push(u8::try_from(value).unwrap_or(b'?'));
            index += 4;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// A name for a Linux `statfs` magic number; unknown numbers are spelled in hex.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn linux_file_system_name(magic: i64) -> String {
    let name = match magic {
        0xEF53 => "ext4",
        0x5846_5342 => "xfs",
        0x9123_683E => "btrfs",
        0x0102_1994 => "tmpfs",
        0x794C_7630 => "overlay",
        0x6969 => "nfs",
        0xFF53_4D42 => "cifs",
        0x6573_5546 => "fuse",
        0x4D44 => "msdos",
        0x2011_BAB0 => "exfat",
        0x5346_544E => "ntfs",
        0x2FC1_2FC1 => "zfs",
        0x9FA0 => "proc",
        0x6265_6572 => "sysfs",
        0x0102_1997 => "9p",
        _ => return format!("{magic:#x}"),
    };
    name.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mountinfo_lines_parse_with_escapes() {
        let mounts = parse_mountinfo(
            "22 1 8:1 / / rw,relatime shared:1 - ext4 /dev/sda1 rw\n\
             30 22 0:25 / /mnt/my\\040disk rw - vfat /dev/sdb1 rw\n\
             garbage\n",
        );
        assert_eq!(
            mounts,
            vec![
                ScanMountedFileSystem::new("/", "/dev/sda1", "ext4", None),
                ScanMountedFileSystem::new("/mnt/my disk", "/dev/sdb1", "vfat", None),
            ]
        );
    }

    #[test]
    fn magic_numbers_map_to_names() {
        assert_eq!(linux_file_system_name(0xEF53), "ext4");
        assert_eq!(linux_file_system_name(0x1234), "0x1234");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn default_providers_describe_the_root() {
        assert!(
            default_mounted_file_systems()
                .iter()
                .any(|mount| mount.mount_path == "/")
        );
        assert!(default_volume_file_system_type("/").is_some());
        assert!(default_volume_file_system_type("/definitely/not/here").is_none());
    }
}
