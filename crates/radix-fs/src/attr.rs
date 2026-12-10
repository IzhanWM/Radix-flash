//! Pure parsing of Darwin attribute buffers (`getattrlistbulk(2)`,
//! `getattrlist(2)`), ported from `BulkDirectoryEnumerator.swift` and
//! `ScanMetadataLoader.defaultCloneProbe`.
//!
//! Nothing here calls the kernel, so the parsers compile and are unit-tested
//! on every target; only the macOS backend ([`crate::macos`]) feeds them real
//! buffers. Buffers are native-endian; every Apple target is little-endian
//! and 64-bit, which fixes `timespec` at 16 bytes and `dev_t` at 4.

#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use radix_core::record::{CloneIdentity, FileIdentity, Timestamp};

use crate::{Batch, ChildName, DirEntry, EntryHints, EntryMetadata};

/// Constants and layouts from the macOS SDK headers, declared here because
/// the parsers must build on Linux. Values are from `sys/attr.h` (`ATTR_*`,
/// `FSOPT_*`, `DIR_MNTSTATUS_*`, `EF_*`), `sys/vnode.h` (`enum vtype`),
/// `sys/stat.h` (`UF_*`, `SF_*`) and `unistd.h` (`R_OK`), as of the macOS 14
/// SDK. Where `libc` 0.2.191 also defines a value, it agrees.
pub(crate) mod sys {
    /// `attrgroup_t` (`sys/attr.h`).
    pub type AttrGroup = u32;

    // `sys/attr.h`: `getattrlist` options.
    pub const FSOPT_NOFOLLOW: u32 = 0x0000_0001;
    pub const FSOPT_PACK_INVAL_ATTRS: u32 = 0x0000_0008;
    pub const FSOPT_ATTR_CMN_EXTENDED: u32 = 0x0000_0020;
    pub const FSOPT_RETURN_REALDEV: u32 = 0x0000_0200;

    // `sys/attr.h`: `ATTR_BIT_MAP_COUNT`.
    pub const ATTR_BIT_MAP_COUNT: u16 = 5;

    // `sys/attr.h`: common attributes, in packing order.
    pub const ATTR_CMN_NAME: AttrGroup = 0x0000_0001;
    pub const ATTR_CMN_DEVID: AttrGroup = 0x0000_0002;
    pub const ATTR_CMN_OBJTYPE: AttrGroup = 0x0000_0008;
    pub const ATTR_CMN_CRTIME: AttrGroup = 0x0000_0200;
    pub const ATTR_CMN_MODTIME: AttrGroup = 0x0000_0400;
    pub const ATTR_CMN_FNDRINFO: AttrGroup = 0x0000_4000;
    pub const ATTR_CMN_FLAGS: AttrGroup = 0x0004_0000;
    pub const ATTR_CMN_USERACCESS: AttrGroup = 0x0020_0000;
    pub const ATTR_CMN_FILEID: AttrGroup = 0x0200_0000;
    pub const ATTR_CMN_ERROR: AttrGroup = 0x2000_0000;
    pub const ATTR_CMN_RETURNED_ATTRS: AttrGroup = 0x8000_0000;

    // `sys/attr.h`: directory attributes.
    pub const ATTR_DIR_MOUNTSTATUS: AttrGroup = 0x0000_0004;
    pub const DIR_MNTSTATUS_MNTPOINT: u32 = 0x0000_0001;

    // `sys/attr.h`: file attributes, in packing order.
    pub const ATTR_FILE_LINKCOUNT: AttrGroup = 0x0000_0001;
    pub const ATTR_FILE_TOTALSIZE: AttrGroup = 0x0000_0002;
    pub const ATTR_FILE_ALLOCSIZE: AttrGroup = 0x0000_0004;
    pub const ATTR_FILE_DATALENGTH: AttrGroup = 0x0000_0200;
    pub const ATTR_FILE_DATAALLOCSIZE: AttrGroup = 0x0000_0400;

    // `sys/attr.h`: extended common attributes (the `forkattr` slot with
    // `FSOPT_ATTR_CMN_EXTENDED`), in packing order.
    pub const ATTR_CMNEXT_REALDEVID: AttrGroup = 0x0000_0040;
    pub const ATTR_CMNEXT_CLONEID: AttrGroup = 0x0000_0100;
    pub const ATTR_CMNEXT_EXT_FLAGS: AttrGroup = 0x0000_0200;
    pub const ATTR_CMNEXT_CLONE_REFCNT: AttrGroup = 0x0000_1000;

    // `sys/attr.h`: `ATTR_CMNEXT_EXT_FLAGS` bits.
    pub const EF_MAY_SHARE_BLOCKS: u64 = 0x0000_0001;

    // `sys/vnode.h`: `enum vtype`, returned as `fsobj_type_t` (`u32`).
    pub const VREG: u32 = 1;
    pub const VDIR: u32 = 2;
    pub const VLNK: u32 = 5;

    // `sys/stat.h`: file flags.
    pub const UF_HIDDEN: u32 = 0x0000_8000;
    pub const SF_DATALESS: u32 = 0x4000_0000;

    // `unistd.h`.
    pub const R_OK: u32 = 4;

    /// `sizeof(attribute_set_t)`: five `attrgroup_t`.
    pub const ATTRIBUTE_SET_SIZE: usize = 20;
    /// `sizeof(struct timespec)` on 64-bit Darwin.
    pub const TIMESPEC_SIZE: usize = 16;
    /// The size of `ATTR_CMN_FNDRINFO`'s payload (`u_int8_t[32]`).
    pub const FINDER_INFO_SIZE: usize = 32;
}

use sys::AttrGroup;

/// `kHasBundle` in the big-endian Finder flags at byte 8 of
/// `ATTR_CMN_FNDRINFO` (Swift reads byte 8 and masks `0x20`).
const FINDER_HAS_BUNDLE_BYTE: usize = 8;
const FINDER_HAS_BUNDLE_MASK: u8 = 0x20;

/// The 64 KiB `getattrlistbulk` buffer (Swift `bufferCapacity`).
pub(crate) const BULK_BUFFER_SIZE: usize = 64 * 1024;

/// Swift `requiredCommonAttributes`.
pub(crate) const REQUIRED_COMMON_ATTRIBUTES: AttrGroup = sys::ATTR_CMN_RETURNED_ATTRS
    | sys::ATTR_CMN_ERROR
    | sys::ATTR_CMN_NAME
    | sys::ATTR_CMN_DEVID
    | sys::ATTR_CMN_OBJTYPE
    | sys::ATTR_CMN_MODTIME
    | sys::ATTR_CMN_FLAGS
    | sys::ATTR_CMN_USERACCESS
    | sys::ATTR_CMN_FILEID;

/// Swift `requestedCommonAttributes`.
pub(crate) const REQUESTED_COMMON_ATTRIBUTES: AttrGroup =
    REQUIRED_COMMON_ATTRIBUTES | sys::ATTR_CMN_CRTIME | sys::ATTR_CMN_FNDRINFO;

/// Swift `requestedAttributes.dirattr`.
pub(crate) const REQUESTED_DIRECTORY_ATTRIBUTES: AttrGroup = sys::ATTR_DIR_MOUNTSTATUS;

/// Swift `requiredFileAttributes`.
pub(crate) const REQUIRED_FILE_ATTRIBUTES: AttrGroup = sys::ATTR_FILE_LINKCOUNT
    | sys::ATTR_FILE_TOTALSIZE
    | sys::ATTR_FILE_ALLOCSIZE
    | sys::ATTR_FILE_DATAALLOCSIZE;

/// Swift `requiredCloneMappingAttributes`.
pub(crate) const REQUIRED_CLONE_MAPPING_ATTRIBUTES: AttrGroup =
    sys::ATTR_CMNEXT_REALDEVID | sys::ATTR_CMNEXT_CLONEID | sys::ATTR_CMNEXT_CLONE_REFCNT;

/// Swift `requestedExtendedCommonAttributes`.
pub(crate) const REQUESTED_EXTENDED_COMMON_ATTRIBUTES: AttrGroup =
    REQUIRED_CLONE_MAPPING_ATTRIBUTES | sys::ATTR_CMNEXT_EXT_FLAGS;

/// Swift `attributeOptions`.
pub(crate) const BULK_OPTIONS: u64 = (sys::FSOPT_PACK_INVAL_ATTRS | sys::FSOPT_ATTR_CMN_EXTENDED) as u64;

/// Swift `ScanMetadataLoader.cloneProbeOptions`.
pub(crate) const CLONE_PROBE_OPTIONS: u32 =
    sys::FSOPT_ATTR_CMN_EXTENDED | sys::FSOPT_NOFOLLOW | sys::FSOPT_RETURN_REALDEV;

/// `defaultCloneProbe`'s common attributes.
pub(crate) const CLONE_PROBE_COMMON_ATTRIBUTES: AttrGroup =
    sys::ATTR_CMN_RETURNED_ATTRS | sys::ATTR_CMN_DEVID;

/// `defaultCloneProbe`'s extended common attributes.
pub(crate) const CLONE_PROBE_EXTENDED_ATTRIBUTES: AttrGroup =
    sys::ATTR_CMNEXT_CLONEID | sys::ATTR_CMNEXT_EXT_FLAGS | sys::ATTR_CMNEXT_CLONE_REFCNT;

/// `defaultCloneProbe`'s 64-byte buffer.
pub(crate) const CLONE_PROBE_BUFFER_SIZE: usize = 64;

/// File-size attributes for the fallback path, standing in for Foundation's
/// `totalFileSize`, `fileSize`, `totalFileAllocatedSize` and
/// `fileAllocatedSize`.
pub(crate) const FILE_SIZE_ATTRIBUTES: AttrGroup = sys::ATTR_FILE_TOTALSIZE
    | sys::ATTR_FILE_ALLOCSIZE
    | sys::ATTR_FILE_DATALENGTH
    | sys::ATTR_FILE_DATAALLOCSIZE;

/// Buffer for [`FILE_SIZE_ATTRIBUTES`]: length, returned set, four `off_t`.
pub(crate) const FILE_SIZE_BUFFER_SIZE: usize = 64;

/// `attribute_set_t`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct AttributeSet {
    pub common: AttrGroup,
    pub volume: AttrGroup,
    pub directory: AttrGroup,
    pub file: AttrGroup,
    pub fork: AttrGroup,
}

/// Swift `AttributeBufferCursor`: reads values unaligned, advancing by the
/// size rounded up to 4 bytes, and fails rather than read past `end`.
#[derive(Debug)]
struct Cursor<'a> {
    buffer: &'a [u8],
    current: usize,
    end: usize,
}

impl<'a> Cursor<'a> {
    const fn new(buffer: &'a [u8], current: usize, end: usize) -> Self {
        Self { buffer, current, end }
    }

    const fn remaining(&self) -> usize {
        self.end.saturating_sub(self.current)
    }

    fn take(&mut self, size: usize) -> Option<&'a [u8]> {
        let aligned = (size + 3) & !3;
        if size > self.remaining() || aligned > self.remaining() {
            return None;
        }
        let bytes = self.buffer.get(self.current..self.current + size)?;
        self.current += aligned;
        Some(bytes)
    }

    fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.take(N).and_then(|bytes| bytes.try_into().ok())
    }

    fn u32(&mut self) -> Option<u32> {
        self.array().map(u32::from_ne_bytes)
    }

    fn i32(&mut self) -> Option<i32> {
        self.array().map(i32::from_ne_bytes)
    }

    fn u64(&mut self) -> Option<u64> {
        self.array().map(u64::from_ne_bytes)
    }

    fn i64(&mut self) -> Option<i64> {
        self.array().map(i64::from_ne_bytes)
    }

    fn timespec(&mut self) -> Option<(i64, i64)> {
        let bytes: [u8; sys::TIMESPEC_SIZE] = self.array()?;
        let (seconds, nanoseconds) = bytes.split_at(8);
        Some((
            i64::from_ne_bytes(seconds.try_into().ok()?),
            i64::from_ne_bytes(nanoseconds.try_into().ok()?),
        ))
    }

    fn attribute_set(&mut self) -> Option<AttributeSet> {
        let bytes = self.take(sys::ATTRIBUTE_SET_SIZE)?;
        let word = |index: usize| {
            let start = index * 4;
            bytes
                .get(start..start + 4)
                .and_then(|word| word.try_into().ok())
                .map(u32::from_ne_bytes)
        };
        Some(AttributeSet {
            common: word(0)?,
            volume: word(1)?,
            directory: word(2)?,
            file: word(3)?,
            fork: word(4)?,
        })
    }
}

/// Reads the leading `u32` record length and checks it fits the buffer,
/// returning the cursor over the record body.
fn record_cursor(buffer: &[u8], start: usize) -> Option<(Cursor<'_>, usize)> {
    let length_bytes: [u8; 4] = buffer.get(start..start.checked_add(4)?)?.try_into().ok()?;
    let length = usize::try_from(u32::from_ne_bytes(length_bytes)).ok()?;
    if length < 4 || length > buffer.len() - start {
        return None;
    }
    let end = start + length;
    Some((Cursor::new(buffer, start + 4, end), end))
}

/// `dev_t` is signed; Swift widens it with `UInt64(truncatingIfNeeded:)`,
/// which sign-extends.
#[allow(clippy::cast_sign_loss)]
pub(crate) const fn widen_device(device: i32) -> u64 {
    device as i64 as u64
}

/// Swift `FileIdentity.birthTime(from:)`: a zero `timespec` means the file
/// system has no birth time.
pub(crate) fn birth_time(seconds: i64, nanoseconds: i64) -> Option<Timestamp> {
    (seconds != 0 || nanoseconds != 0).then(|| Timestamp::from_timespec(seconds, nanoseconds))
}

/// Swift `NodeMetadata.init`'s `dataAllocatedSize` clamp.
pub(crate) fn clamp_data_allocated(data_allocated_size: i64, allocated_size: i64) -> i64 {
    data_allocated_size.max(0).min(allocated_size.max(0))
}

/// Swift `ScanMetadataLoader.isDataless(fileFlags:)`.
pub(crate) const fn is_dataless(flags: u32) -> bool {
    flags & sys::SF_DATALESS != 0
}

/// Swift `hasRequiredMetadataAttributes`: default-packed values are not a
/// safe substitute for scanner metadata.
pub(crate) const fn has_required_metadata_attributes(returned: AttributeSet, object_type: u32) -> bool {
    if returned.common & REQUIRED_COMMON_ATTRIBUTES != REQUIRED_COMMON_ATTRIBUTES {
        return false;
    }
    object_type == sys::VDIR || returned.file & REQUIRED_FILE_ATTRIBUTES == REQUIRED_FILE_ATTRIBUTES
}

/// Swift `parsedName`: the `attrreference_t` at `reference_start` must point
/// inside its entry at a non-empty name, whose trailing NUL is dropped and
/// which must be exactly representable.
fn parsed_name(
    buffer: &[u8],
    reference_start: usize,
    data_offset: i32,
    length: u32,
    entry_start: usize,
    entry_end: usize,
) -> Option<ChildName> {
    let data_offset = usize::try_from(data_offset).ok()?;
    if data_offset > entry_end.checked_sub(reference_start)? {
        return None;
    }
    let start = reference_start + data_offset;
    let byte_count = usize::try_from(length).ok()?;
    if start < entry_start || start > entry_end || byte_count > entry_end - start || byte_count == 0 {
        return None;
    }
    let bytes = buffer.get(start..start + byte_count)?;
    let bytes = bytes.strip_suffix(&[0]).unwrap_or(bytes);
    // A lossy name could collide with another child; Swift abandons native
    // parsing for the directory instead.
    ChildName::from_bytes(bytes)
}

/// Swift `parsedEntry`: one `getattrlistbulk` record in
/// `buffer[entry_start..entry_end]`. `None` makes the whole directory fall
/// back (Swift returns `nil`, then throws `StreamError.unavailable`).
#[allow(clippy::too_many_lines)]
fn parse_bulk_entry(buffer: &[u8], entry_start: usize, entry_end: usize) -> Option<DirEntry> {
    let mut cursor = Cursor::new(buffer, entry_start + 4, entry_end);

    // ATTR_CMN_RETURNED_ATTRS is always first. For getattrlistbulk,
    // ATTR_CMN_ERROR immediately follows it; remaining values follow the
    // declaration order from getattrlist(2). FSOPT_PACK_INVAL_ATTRS keeps
    // this fixed portion stable even when a file system lacks an attribute.
    let returned = cursor.attribute_set()?;
    let entry_error = cursor.u32()?;

    let reference_start = cursor.current;
    let name_offset = cursor.i32()?;
    let name_length = cursor.u32()?;
    let name = parsed_name(
        buffer,
        reference_start,
        name_offset,
        name_length,
        entry_start,
        entry_end,
    )?;
    let device = cursor.i32()?;
    let object_type = cursor.u32()?;
    let creation_time = cursor.timespec()?;
    let modification_time = cursor.timespec()?;
    if sys::FINDER_INFO_SIZE > cursor.remaining() {
        return None;
    }
    let finder_info = cursor.take(sys::FINDER_INFO_SIZE)?;
    let finder_package_bit = finder_info[FINDER_HAS_BUNDLE_BYTE] & FINDER_HAS_BUNDLE_MASK != 0;
    let flags = cursor.u32()?;
    let user_access = cursor.u32()?;
    let file_id = cursor.u64()?;

    // getattrlistbulk packs ATTR_DIR_* only for directory entries.
    let mut mount_status = 0;
    if object_type == sys::VDIR {
        mount_status = cursor.u32()?;
    }

    let mut file_link_count: u32 = 1;
    let mut file_logical_size: i64 = 0;
    let mut file_allocated_size: i64 = 0;
    let mut file_data_allocated_size: i64 = 0;
    if object_type == sys::VREG || returned.file != 0 {
        // Once a file-attribute payload is present, FSOPT_PACK_INVAL_ATTRS
        // physically packs every requested field in that group. Advance
        // through the complete layout before inspecting `returned`.
        file_link_count = cursor.u32()?;
        file_logical_size = cursor.i64()?;
        file_allocated_size = cursor.i64()?;
        file_data_allocated_size = cursor.i64()?;
    }

    let physical_device = cursor.i32()?;
    let clone_id = cursor.u64()?;
    let extended_flags = cursor.u64()?;
    let clone_reference_count = cursor.u32()?;

    let is_directory = object_type == sys::VDIR;
    let is_symbolic_link = object_type == sys::VLNK;
    let is_hidden = name.is_dot_file() || flags & sys::UF_HIDDEN != 0;
    let dataless = is_dataless(flags);
    let finder_package_flag = (returned.common & sys::ATTR_CMN_FNDRINFO != 0).then_some(finder_package_bit);
    let hints = EntryHints {
        is_directory: Some(is_directory),
        is_hidden,
        is_dataless: dataless,
    };

    if entry_error != 0 {
        let code = i32::try_from(entry_error).ok()?;
        return Some(DirEntry {
            name,
            metadata: Err(code),
            hints,
        });
    }

    if !has_required_metadata_attributes(returned, object_type) {
        return None;
    }

    let (logical_size, allocated_size, data_allocated_size) = if is_directory {
        (0, 0, 0)
    } else {
        (
            file_logical_size.max(0),
            file_allocated_size.max(0),
            file_data_allocated_size.max(0),
        )
    };
    // Traversal identities must match lstat/fstat's logical APFS device.
    // Clone IDs are scoped to physical volumes, so the physical device comes
    // from ATTR_CMNEXT_REALDEVID instead of FSOPT_RETURN_REALDEV.
    let clone_identity = (!is_directory
        && !is_symbolic_link
        && returned.fork & REQUIRED_CLONE_MAPPING_ATTRIBUTES == REQUIRED_CLONE_MAPPING_ATTRIBUTES
        && clone_id > 0
        && clone_reference_count > 1)
        .then(|| CloneIdentity {
            device: widen_device(physical_device),
            clone_id,
        });
    let birth = if returned.common & sys::ATTR_CMN_CRTIME != 0 {
        birth_time(creation_time.0, creation_time.1)
    } else {
        None
    };
    let metadata = EntryMetadata {
        is_directory,
        is_symbolic_link,
        is_dataless: dataless,
        is_hidden,
        logical_size,
        allocated_size,
        data_allocated_size: clamp_data_allocated(data_allocated_size, allocated_size),
        last_modified: Some(Timestamp::from_timespec(modification_time.0, modification_time.1)),
        is_readable: user_access & sys::R_OK != 0,
        file_identity: Some(FileIdentity::FileSystem {
            device: widen_device(device),
            inode: file_id,
            resource_evidence: None,
            birth_time: birth,
        }),
        is_mount_point: mount_status & sys::DIR_MNTSTATUS_MNTPOINT != 0,
        link_count: if is_directory {
            1
        } else {
            u64::from(file_link_count).max(1)
        },
        clone_identity,
        may_share_data_blocks: !is_directory
            && !is_symbolic_link
            && returned.fork & sys::ATTR_CMNEXT_EXT_FLAGS != 0
            && extended_flags & sys::EF_MAY_SHARE_BLOCKS != 0,
        finder_package_flag,
    };
    Some(DirEntry {
        name,
        metadata: Ok(metadata),
        hints,
    })
}

/// Swift `parseBatch`: the `entry_count` records `getattrlistbulk` wrote
/// into `buffer` (the whole buffer, as Swift passes `buffer.count`).
///
/// Every entry is returned; hidden and dataless filtering is the scanner's
/// job and uses [`DirEntry::hints`]. `None` means the directory must fall
/// back: a record overruns the buffer, a record is malformed, a name is not
/// representable, or an entry without an error lacks required attributes.
pub(crate) fn parse_bulk_batch(buffer: &[u8], entry_count: usize) -> Option<Batch> {
    let mut batch = Batch {
        entries: Vec::with_capacity(entry_count.min(buffer.len() / 4)),
        ..Batch::default()
    };
    let mut entry_start = 0;
    for _ in 0..entry_count {
        let (_, entry_end) = record_cursor(buffer, entry_start)?;
        let entry = parse_bulk_entry(buffer, entry_start, entry_end)?;
        batch.enumerated_item_count += 1;
        batch.entries.push(entry);
        entry_start = entry_end;
    }
    Some(batch)
}

/// Swift `CloneMappingCapabilityCache.ProbeResult`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CloneProbe {
    pub identity: Option<CloneIdentity>,
    pub may_share_data_blocks: bool,
    /// `Some(false)` when the volume does not vend clone mapping.
    pub supports_clone_mapping: Option<bool>,
}

impl CloneProbe {
    /// The result for a failed `getattrlist` call (Swift: `ENOTSUP`,
    /// `EOPNOTSUPP` and `EINVAL` mean unsupported, anything else unknown).
    pub(crate) const fn failed(unsupported: bool) -> Self {
        Self {
            identity: None,
            may_share_data_blocks: false,
            supports_clone_mapping: if unsupported { Some(false) } else { None },
        }
    }
}

/// Swift `defaultCloneProbe`'s parsing of a successful `getattrlist` buffer
/// requested with [`CLONE_PROBE_COMMON_ATTRIBUTES`],
/// [`CLONE_PROBE_EXTENDED_ATTRIBUTES`] and [`CLONE_PROBE_OPTIONS`] (no
/// `FSOPT_PACK_INVAL_ATTRS`, so only returned attributes are packed).
pub(crate) fn parse_clone_probe(buffer: &[u8]) -> CloneProbe {
    let unknown = CloneProbe::default();
    let Some((mut cursor, _)) = record_cursor(buffer, 0) else {
        return unknown;
    };
    let Some(returned) = cursor.attribute_set() else {
        return unknown;
    };
    let required_fork = sys::ATTR_CMNEXT_CLONEID | sys::ATTR_CMNEXT_CLONE_REFCNT;
    if returned.common & sys::ATTR_CMN_DEVID == 0 || returned.fork & required_fork != required_fork {
        return CloneProbe::failed(true);
    }
    let (Some(device), Some(clone_id)) = (cursor.i32(), cursor.u64()) else {
        return CloneProbe::failed(true);
    };
    let extended_flags = if returned.fork & sys::ATTR_CMNEXT_EXT_FLAGS != 0 {
        let Some(value) = cursor.u64() else {
            return unknown;
        };
        value
    } else {
        0
    };
    let Some(clone_reference_count) = cursor.u32() else {
        return unknown;
    };
    CloneProbe {
        identity: (clone_id > 0 && clone_reference_count > 1).then(|| CloneIdentity {
            device: widen_device(device),
            clone_id,
        }),
        may_share_data_blocks: extended_flags & sys::EF_MAY_SHARE_BLOCKS != 0,
        supports_clone_mapping: Some(true),
    }
}

/// File sizes from a `getattrlist` buffer requested with
/// [`FILE_SIZE_ATTRIBUTES`] and no `FSOPT_PACK_INVAL_ATTRS`: each field is
/// present only when the file system returned it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct FileSizes {
    /// All forks (Foundation `totalFileSize`).
    pub total_size: Option<i64>,
    /// All forks (Foundation `totalFileAllocatedSize`).
    pub allocated_size: Option<i64>,
    /// The data fork (Foundation `fileSize`).
    pub data_length: Option<i64>,
    /// The data fork (Foundation `fileAllocatedSize`).
    pub data_allocated_size: Option<i64>,
}

/// Parses a [`FILE_SIZE_ATTRIBUTES`] buffer; `None` when it is malformed.
pub(crate) fn parse_file_sizes(buffer: &[u8]) -> Option<FileSizes> {
    let (mut cursor, _) = record_cursor(buffer, 0)?;
    let returned = cursor.attribute_set()?;
    let mut read = |bit: AttrGroup| -> Option<Option<i64>> {
        if returned.file & bit == 0 {
            Some(None)
        } else {
            cursor.i64().map(Some)
        }
    };
    // Packing order follows the bit order.
    let total_size = read(sys::ATTR_FILE_TOTALSIZE)?;
    let allocated_size = read(sys::ATTR_FILE_ALLOCSIZE)?;
    let data_length = read(sys::ATTR_FILE_DATALENGTH)?;
    let data_allocated_size = read(sys::ATTR_FILE_DATAALLOCSIZE)?;
    Some(FileSizes {
        total_size,
        allocated_size,
        data_length,
        data_allocated_size,
    })
}

/// Foundation-path sizes (Swift `ScanMetadataLoader.nodeMetadata`):
/// `(logical, allocated, data_allocated)`. `lstat_allocated` is
/// `st_blocks * 512`, used when the file system vends no allocated size
/// (always for directories, whose Foundation file sizes are `nil`).
pub(crate) fn foundation_sizes(sizes: Option<FileSizes>, lstat_allocated: i64) -> (i64, i64, i64) {
    let sizes = sizes.unwrap_or_default();
    let logical = sizes.total_size.or(sizes.data_length).unwrap_or(0);
    let allocated = sizes
        .allocated_size
        .or(sizes.data_allocated_size)
        .unwrap_or(lstat_allocated);
    let data_allocated = clamp_data_allocated(sizes.data_allocated_size.unwrap_or(allocated), allocated);
    (logical, allocated, data_allocated)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One synthetic `getattrlistbulk` record.
    #[derive(Clone)]
    struct Entry {
        returned: AttributeSet,
        error: u32,
        name: Vec<u8>,
        /// Appends a NUL after the name, as the kernel does.
        nul: bool,
        device: i32,
        object_type: u32,
        creation: (i64, i64),
        modification: (i64, i64),
        finder_byte8: u8,
        flags: u32,
        user_access: u32,
        file_id: u64,
        mount_status: u32,
        link_count: u32,
        total_size: i64,
        alloc_size: i64,
        data_alloc_size: i64,
        real_device: i32,
        clone_id: u64,
        ext_flags: u64,
        clone_refcount: u32,
        /// Overrides the name `attrreference_t`.
        name_reference: Option<(i32, u32)>,
        /// Overrides the record length.
        length: Option<u32>,
    }

    fn full_returned(object_type: u32) -> AttributeSet {
        AttributeSet {
            common: REQUESTED_COMMON_ATTRIBUTES,
            volume: 0,
            directory: if object_type == sys::VDIR {
                REQUESTED_DIRECTORY_ATTRIBUTES
            } else {
                0
            },
            file: if object_type == sys::VDIR {
                0
            } else {
                REQUIRED_FILE_ATTRIBUTES
            },
            fork: REQUESTED_EXTENDED_COMMON_ATTRIBUTES,
        }
    }

    fn file(name: &str) -> Entry {
        Entry {
            returned: full_returned(sys::VREG),
            error: 0,
            name: name.as_bytes().to_vec(),
            nul: true,
            device: 16_777_230,
            object_type: sys::VREG,
            creation: (1_700_000_000, 5),
            modification: (1_700_000_100, 250_000_000),
            finder_byte8: 0,
            flags: 0,
            user_access: sys::R_OK,
            file_id: 42,
            mount_status: 0,
            link_count: 1,
            total_size: 5000,
            alloc_size: 8192,
            data_alloc_size: 4096,
            real_device: 16_777_231,
            clone_id: 0,
            ext_flags: 0,
            clone_refcount: 0,
            name_reference: None,
            length: None,
        }
    }

    fn directory(name: &str) -> Entry {
        Entry {
            returned: full_returned(sys::VDIR),
            object_type: sys::VDIR,
            ..file(name)
        }
    }

    fn push_u32(out: &mut Vec<u8>, value: u32) {
        out.extend_from_slice(&value.to_ne_bytes());
    }

    fn encode(entry: &Entry) -> Vec<u8> {
        let mut out = vec![0; 4];
        let r = entry.returned;
        for word in [r.common, r.volume, r.directory, r.file, r.fork] {
            push_u32(&mut out, word);
        }
        push_u32(&mut out, entry.error);
        let reference_at = out.len();
        out.extend_from_slice(&[0; 8]);
        out.extend_from_slice(&entry.device.to_ne_bytes());
        push_u32(&mut out, entry.object_type);
        for (seconds, nanoseconds) in [entry.creation, entry.modification] {
            out.extend_from_slice(&seconds.to_ne_bytes());
            out.extend_from_slice(&nanoseconds.to_ne_bytes());
        }
        let mut finder = [0u8; 32];
        finder[8] = entry.finder_byte8;
        out.extend_from_slice(&finder);
        push_u32(&mut out, entry.flags);
        push_u32(&mut out, entry.user_access);
        out.extend_from_slice(&entry.file_id.to_ne_bytes());
        if entry.object_type == sys::VDIR {
            push_u32(&mut out, entry.mount_status);
        }
        if entry.object_type == sys::VREG || r.file != 0 {
            push_u32(&mut out, entry.link_count);
            for size in [entry.total_size, entry.alloc_size, entry.data_alloc_size] {
                out.extend_from_slice(&size.to_ne_bytes());
            }
        }
        out.extend_from_slice(&entry.real_device.to_ne_bytes());
        out.extend_from_slice(&entry.clone_id.to_ne_bytes());
        out.extend_from_slice(&entry.ext_flags.to_ne_bytes());
        push_u32(&mut out, entry.clone_refcount);
        let name_at = out.len();
        out.extend_from_slice(&entry.name);
        if entry.nul {
            out.push(0);
        }
        while !out.len().is_multiple_of(4) {
            out.push(0);
        }
        let name_length = u32::try_from(entry.name.len() + usize::from(entry.nul)).unwrap();
        let (offset, length) = entry
            .name_reference
            .unwrap_or((i32::try_from(name_at - reference_at).unwrap(), name_length));
        out[reference_at..reference_at + 4].copy_from_slice(&offset.to_ne_bytes());
        out[reference_at + 4..reference_at + 8].copy_from_slice(&length.to_ne_bytes());
        let length = entry.length.unwrap_or(u32::try_from(out.len()).unwrap());
        out[..4].copy_from_slice(&length.to_ne_bytes());
        out
    }

    /// Records packed into a zero-filled 64 KiB buffer, as the kernel leaves it.
    fn buffer(entries: &[Entry]) -> Vec<u8> {
        let mut out: Vec<u8> = entries.iter().flat_map(encode).collect();
        out.resize(BULK_BUFFER_SIZE, 0);
        out
    }

    fn parse(entries: &[Entry]) -> Option<Batch> {
        parse_bulk_batch(&buffer(entries), entries.len())
    }

    fn metadata(entry: &DirEntry) -> &EntryMetadata {
        entry.metadata.as_ref().unwrap()
    }

    #[test]
    fn parses_files_and_directories_like_swift() {
        let mut dir = directory("Sub");
        dir.finder_byte8 = 0x20;
        dir.mount_status = sys::DIR_MNTSTATUS_MNTPOINT;
        dir.link_count = 9;
        let mut link = file("link");
        link.object_type = sys::VLNK;
        link.returned = full_returned(sys::VLNK);
        link.clone_id = 7;
        link.clone_refcount = 3;
        let batch = parse(&[file("file.txt"), dir, link]).unwrap();
        assert_eq!(batch.enumerated_item_count, 3);
        assert_eq!(batch.invalid_name_count, 0);

        let file_entry = &batch.entries[0];
        assert_eq!(file_entry.name.as_str(), "file.txt");
        let m = metadata(file_entry);
        assert!(!m.is_directory && !m.is_symbolic_link && !m.is_hidden && !m.is_dataless);
        assert_eq!(
            (m.logical_size, m.allocated_size, m.data_allocated_size),
            (5000, 8192, 4096)
        );
        assert_eq!(m.link_count, 1);
        assert!(m.is_readable && !m.is_mount_point);
        assert_eq!(m.finder_package_flag, Some(false));
        assert_eq!(
            m.last_modified,
            Some(Timestamp::from_timespec(1_700_000_100, 250_000_000))
        );
        match m.file_identity.as_ref().unwrap() {
            FileIdentity::FileSystem {
                device,
                inode,
                resource_evidence,
                birth_time,
            } => {
                assert_eq!((*device, *inode), (16_777_230, 42));
                assert!(resource_evidence.is_none());
                assert_eq!(*birth_time, Some(Timestamp::from_timespec(1_700_000_000, 5)));
            }
            FileIdentity::ResourceIdentifier { .. } => panic!("expected a device/inode identity"),
        }
        assert_eq!(file_entry.hints, EntryHints::from_metadata(m));

        let d = metadata(&batch.entries[1]);
        assert!(d.is_directory && d.is_mount_point);
        assert_eq!(
            (d.logical_size, d.allocated_size, d.data_allocated_size),
            (0, 0, 0)
        );
        assert_eq!(d.link_count, 1, "directories always report one link");
        assert_eq!(d.finder_package_flag, Some(true));

        let l = metadata(&batch.entries[2]);
        assert!(l.is_symbolic_link && !l.is_directory);
        assert_eq!(l.clone_identity, None, "symlinks never carry clone identity");
    }

    #[test]
    fn rejects_records_that_overrun_their_bounds() {
        // Record length past the end of the buffer.
        let mut long = file("a");
        long.length = Some(u32::try_from(BULK_BUFFER_SIZE).unwrap() + 4);
        assert!(parse(&[long]).is_none());
        // Record length smaller than the length field.
        let mut tiny = file("a");
        tiny.length = Some(2);
        assert!(parse(&[tiny]).is_none());
        // Record length too short for the fixed attributes.
        let mut short = file("a");
        short.length = Some(40);
        assert!(parse(&[short]).is_none());
        // More entries claimed than the buffer holds (the rest is zeros).
        assert!(parse_bulk_batch(&buffer(&[file("a")]), 2).is_none());
        // A buffer too small for even the length field.
        assert!(parse_bulk_batch(&[0, 0], 1).is_none());
        // Truncated buffer: the record claims more than the slice holds.
        let encoded = encode(&file("a"));
        assert!(parse_bulk_batch(&encoded[..encoded.len() - 4], 1).is_none());
        assert!(parse_bulk_batch(&encoded, 1).is_some());
    }

    #[test]
    fn rejects_bad_name_references_and_names() {
        let reference_cases = [
            (-4, 2),       // negative offset
            (10_000, 2),   // offset past the record
            (100, 10_000), // length past the record
            (100, 0),      // empty name
        ];
        for (offset, length) in reference_cases {
            let mut entry = file("a");
            entry.name_reference = Some((offset, length));
            assert!(parse(&[entry]).is_none(), "{offset} {length}");
        }
        for name in [&b"."[..], b"..", b"a/b", &[0xff, 0xfe], b"a\0b"] {
            let mut entry = file("x");
            entry.name = name.to_vec();
            assert!(parse(&[entry]).is_none(), "{name:?}");
        }
        // A name without a trailing NUL is accepted as is.
        let mut no_nul = file("plain");
        no_nul.nul = false;
        assert_eq!(parse(&[no_nul]).unwrap().entries[0].name.as_str(), "plain");
        // Unicode names are kept byte for byte.
        let batch = parse(&[file("caf\u{e9}"), file("cafe\u{301}")]).unwrap();
        assert_eq!(batch.entries[0].name.as_str(), "caf\u{e9}");
        assert_eq!(batch.entries[1].name.as_str(), "cafe\u{301}");
    }

    #[test]
    fn missing_required_attributes_select_the_fallback() {
        for missing in [
            sys::ATTR_CMN_DEVID,
            sys::ATTR_CMN_OBJTYPE,
            sys::ATTR_CMN_MODTIME,
            sys::ATTR_CMN_FLAGS,
            sys::ATTR_CMN_USERACCESS,
            sys::ATTR_CMN_FILEID,
        ] {
            let mut entry = file("a");
            entry.returned.common &= !missing;
            assert!(parse(&[entry]).is_none(), "{missing:#x}");
        }
        // Files need every file attribute; directories need none.
        let mut entry = file("a");
        entry.returned.file &= !sys::ATTR_FILE_DATAALLOCSIZE;
        assert!(parse(&[entry]).is_none());
        let mut dir = directory("d");
        dir.returned.file = 0;
        assert!(parse(&[dir]).is_some());
        // Optional attributes may be missing.
        let mut entry = file("a");
        entry.returned.common &= !(sys::ATTR_CMN_CRTIME | sys::ATTR_CMN_FNDRINFO);
        entry.returned.fork = 0;
        entry.finder_byte8 = 0x20;
        let batch = parse(&[entry]).unwrap();
        let m = metadata(&batch.entries[0]);
        assert_eq!(m.finder_package_flag, None);
        assert_eq!(m.file_identity.as_ref().unwrap().birth_time(), None);
        assert!(m.clone_identity.is_none() && !m.may_share_data_blocks);

        assert!(has_required_metadata_attributes(
            full_returned(sys::VREG),
            sys::VREG
        ));
        assert!(!has_required_metadata_attributes(
            AttributeSet::default(),
            sys::VDIR
        ));
    }

    #[test]
    fn a_bad_entry_anywhere_rejects_the_batch() {
        let mut bad = file("b");
        bad.returned.common &= !sys::ATTR_CMN_FILEID;
        assert!(parse(&[file("a"), bad, file("c")]).is_none());
    }

    #[test]
    fn entry_errors_keep_hints_and_skip_attribute_checks() {
        let mut failed = directory(".secret");
        failed.error = u32::try_from(libc::EACCES).unwrap();
        failed.returned = AttributeSet::default();
        let batch = parse(&[failed.clone()]).unwrap();
        let entry = &batch.entries[0];
        assert_eq!(entry.metadata.as_ref().unwrap_err(), &libc::EACCES);
        assert_eq!(
            entry.hints,
            EntryHints {
                is_directory: Some(true),
                is_hidden: true,
                is_dataless: false,
            }
        );
        // Errors beyond Int32.max are malformed.
        failed.error = u32::MAX;
        assert!(parse(&[failed]).is_none());
    }

    #[test]
    fn hidden_and_dataless_inputs_are_reported() {
        let mut flagged = file("visible");
        flagged.flags = sys::UF_HIDDEN;
        let mut dataless = file("placeholder");
        dataless.flags = sys::SF_DATALESS;
        let mut dataless_error = file("gone");
        dataless_error.flags = sys::SF_DATALESS;
        dataless_error.error = u32::try_from(libc::EIO).unwrap();
        let batch = parse(&[flagged, file(".dot"), dataless, dataless_error, file("plain")]).unwrap();
        let hints: Vec<(bool, bool)> = batch
            .entries
            .iter()
            .map(|entry| (entry.hints.is_hidden, entry.hints.is_dataless))
            .collect();
        assert_eq!(
            hints,
            [
                (true, false),
                (true, false),
                (false, true),
                (false, true),
                (false, false)
            ]
        );
        assert!(metadata(&batch.entries[2]).is_dataless);
        assert_eq!(batch.enumerated_item_count, 5);
        assert_eq!(batch.entries.len(), 5, "filtering is the scanner's job");
    }

    #[test]
    fn clone_identity_rules() {
        let clone = |clone_id: u64, refcount: u32, fork: AttrGroup, object_type: u32| {
            let mut entry = file("f");
            entry.object_type = object_type;
            entry.returned = full_returned(object_type);
            entry.returned.fork = fork;
            entry.clone_id = clone_id;
            entry.clone_refcount = refcount;
            entry.real_device = -2;
            let batch = parse(&[entry]).unwrap();
            metadata(&batch.entries[0]).clone_identity
        };
        let all = REQUESTED_EXTENDED_COMMON_ATTRIBUTES;
        assert_eq!(
            clone(9, 2, all, sys::VREG),
            Some(CloneIdentity {
                device: u64::MAX - 1,
                clone_id: 9
            }),
            "the physical device is sign-extended like Swift"
        );
        assert_eq!(clone(0, 2, all, sys::VREG), None, "clone ID 0");
        assert_eq!(clone(9, 1, all, sys::VREG), None, "single reference");
        assert_eq!(clone(9, 2, all & !sys::ATTR_CMNEXT_REALDEVID, sys::VREG), None);
        assert_eq!(clone(9, 2, all & !sys::ATTR_CMNEXT_CLONE_REFCNT, sys::VREG), None);
        assert_eq!(clone(9, 2, all, sys::VDIR), None, "directories");

        let share = |ext_flags: u64, fork: AttrGroup| {
            let mut entry = file("f");
            entry.ext_flags = ext_flags;
            entry.returned.fork = fork;
            let batch = parse(&[entry]).unwrap();
            metadata(&batch.entries[0]).may_share_data_blocks
        };
        assert!(share(sys::EF_MAY_SHARE_BLOCKS, all));
        assert!(!share(
            sys::EF_MAY_SHARE_BLOCKS,
            all & !sys::ATTR_CMNEXT_EXT_FLAGS
        ));
        assert!(!share(0x2, all));
    }

    #[test]
    fn sizes_link_counts_and_times_are_normalized() {
        let mut entry = file("f");
        entry.total_size = -5;
        entry.alloc_size = 4096;
        entry.data_alloc_size = 10_000;
        entry.link_count = 0;
        entry.creation = (0, 0);
        entry.device = -1;
        entry.user_access = 0;
        let batch = parse(&[entry]).unwrap();
        let m = metadata(&batch.entries[0]);
        assert_eq!(m.logical_size, 0);
        assert_eq!(m.data_allocated_size, 4096, "clamped to the allocated size");
        assert_eq!(m.link_count, 1);
        assert!(!m.is_readable);
        let identity = m.file_identity.as_ref().unwrap();
        assert_eq!(identity.birth_time(), None, "a zero timespec is no birth time");
        assert_eq!(identity, &FileIdentity::file_system(u64::MAX, 42));

        let mut hard_link = file("h");
        hard_link.link_count = 3;
        assert_eq!(metadata(&parse(&[hard_link]).unwrap().entries[0]).link_count, 3);
        assert_eq!(clamp_data_allocated(-1, 10), 0);
        assert_eq!(clamp_data_allocated(5, -10), 0);
    }

    #[test]
    fn non_regular_files_pack_file_attributes_only_when_returned() {
        // A FIFO without a file payload: sizes default to zero but the file
        // attributes are required, so the directory falls back.
        let mut fifo = file("pipe");
        fifo.object_type = 7;
        fifo.returned.file = 0;
        assert!(parse(&[fifo.clone()]).is_none());
        // With a payload it parses.
        fifo.returned.file = REQUIRED_FILE_ATTRIBUTES;
        let batch = parse(&[fifo]).unwrap();
        assert_eq!(metadata(&batch.entries[0]).logical_size, 5000);
    }

    fn clone_probe_buffer(returned: AttributeSet, fields: &[&[u8]]) -> Vec<u8> {
        let mut out = vec![0; 4];
        for word in [
            returned.common,
            returned.volume,
            returned.directory,
            returned.file,
            returned.fork,
        ] {
            push_u32(&mut out, word);
        }
        for field in fields {
            out.extend_from_slice(field);
        }
        let length = u32::try_from(out.len()).unwrap();
        out[..4].copy_from_slice(&length.to_ne_bytes());
        out.resize(CLONE_PROBE_BUFFER_SIZE, 0);
        out
    }

    #[test]
    fn clone_probe_matches_default_clone_probe() {
        let returned = AttributeSet {
            common: CLONE_PROBE_COMMON_ATTRIBUTES,
            fork: CLONE_PROBE_EXTENDED_ATTRIBUTES,
            ..AttributeSet::default()
        };
        let buffer = clone_probe_buffer(
            returned,
            &[
                &5i32.to_ne_bytes(),
                &11u64.to_ne_bytes(),
                &sys::EF_MAY_SHARE_BLOCKS.to_ne_bytes(),
                &2u32.to_ne_bytes(),
            ],
        );
        assert_eq!(
            parse_clone_probe(&buffer),
            CloneProbe {
                identity: Some(CloneIdentity {
                    device: 5,
                    clone_id: 11
                }),
                may_share_data_blocks: true,
                supports_clone_mapping: Some(true),
            }
        );
        // Without EXT_FLAGS the refcount follows the clone ID directly.
        let no_flags = AttributeSet {
            fork: returned.fork & !sys::ATTR_CMNEXT_EXT_FLAGS,
            ..returned
        };
        let buffer = clone_probe_buffer(
            no_flags,
            &[&5i32.to_ne_bytes(), &11u64.to_ne_bytes(), &1u32.to_ne_bytes()],
        );
        assert_eq!(
            parse_clone_probe(&buffer),
            CloneProbe {
                identity: None,
                may_share_data_blocks: false,
                supports_clone_mapping: Some(true),
            }
        );
        // Missing clone attributes: unsupported.
        let unsupported = AttributeSet {
            fork: sys::ATTR_CMNEXT_EXT_FLAGS,
            ..returned
        };
        assert_eq!(
            parse_clone_probe(&clone_probe_buffer(unsupported, &[])),
            CloneProbe::failed(true)
        );
        // Malformed length: unknown.
        assert_eq!(parse_clone_probe(&[0; 64]), CloneProbe::default());
        // Truncated refcount: unknown.
        let buffer = clone_probe_buffer(
            returned,
            &[&5i32.to_ne_bytes(), &11u64.to_ne_bytes(), &0u64.to_ne_bytes()],
        );
        assert_eq!(parse_clone_probe(&buffer), CloneProbe::default());
        assert_eq!(CloneProbe::failed(false).supports_clone_mapping, None);
    }

    #[test]
    fn file_sizes_follow_foundation_precedence() {
        let returned = AttributeSet {
            common: sys::ATTR_CMN_RETURNED_ATTRS,
            file: FILE_SIZE_ATTRIBUTES,
            ..AttributeSet::default()
        };
        let buffer = clone_probe_buffer(
            returned,
            &[
                &6000i64.to_ne_bytes(),
                &12_288i64.to_ne_bytes(),
                &5000i64.to_ne_bytes(),
                &8192i64.to_ne_bytes(),
            ],
        );
        let sizes = parse_file_sizes(&buffer).unwrap();
        assert_eq!(
            sizes,
            FileSizes {
                total_size: Some(6000),
                allocated_size: Some(12_288),
                data_length: Some(5000),
                data_allocated_size: Some(8192),
            }
        );
        assert_eq!(foundation_sizes(Some(sizes), 4096), (6000, 12_288, 8192));
        // Only the data fork returned.
        let data_only = AttributeSet {
            file: sys::ATTR_FILE_DATALENGTH | sys::ATTR_FILE_DATAALLOCSIZE,
            ..returned
        };
        let buffer = clone_probe_buffer(data_only, &[&5000i64.to_ne_bytes(), &8192i64.to_ne_bytes()]);
        let sizes = parse_file_sizes(&buffer).unwrap();
        assert_eq!(foundation_sizes(Some(sizes), 4096), (5000, 8192, 8192));
        // Nothing from getattrlist: lstat blocks, as for directories.
        assert_eq!(foundation_sizes(None, 4096), (0, 4096, 4096));
        // Truncated payload.
        assert!(parse_file_sizes(&clone_probe_buffer(returned, &[&1i64.to_ne_bytes()])[..40]).is_none());
    }

    #[test]
    fn cursor_reads_round_up_to_four_bytes() {
        let bytes = [1u8, 0, 0, 0, 0xaa, 0xbb, 2, 0, 0, 0];
        let mut cursor = Cursor::new(&bytes, 0, bytes.len());
        assert_eq!(cursor.u32(), Some(1));
        assert_eq!(cursor.take(2), Some(&[0xaa, 0xbb][..]));
        assert_eq!(cursor.current, 8, "a 2-byte read advances 4");
        assert_eq!(cursor.u32(), None, "only 2 bytes remain");
        assert_eq!(cursor.take(2), None, "the 4-byte stride would pass the end");
        assert_eq!(cursor.current, 8, "a failed read does not advance");
    }
}
