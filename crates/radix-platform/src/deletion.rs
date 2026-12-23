//! Permanent deletion of one confirmed item (Swift `PermanentDeletion.swift`).
//!
//! Nothing here follows a link or leaves the item's volume, and every entry is
//! compared with what was found before it is removed. The app decides what may
//! be deleted at all and checks the item against the scan; this only removes
//! what is still exactly what the user confirmed.

use std::collections::HashMap;
use std::ffi::{CStr, CString, c_int};
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};

use radix_core::Cancelled;

/// Refuse links anywhere in a path, not only at its end.
#[cfg(target_os = "macos")]
const NO_LINKS: c_int = libc::O_NOFOLLOW_ANY;
#[cfg(not(target_os = "macos"))]
const NO_LINKS: c_int = libc::O_NOFOLLOW;
/// `AT_SYMLINK_NOFOLLOW_ANY` from `<sys/fcntl.h>`.
#[cfg(target_os = "macos")]
const AT_NO_LINKS: c_int = 0x0800;
#[cfg(not(target_os = "macos"))]
const AT_NO_LINKS: c_int = 0;

const FOLDER_FLAGS: c_int = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | NO_LINKS;
/// macOS's `MAXPATHLEN`, the most that one lookup accepts.
const MAXIMUM_PATH_LENGTH: usize = 1_024;

/// A cancellation check, which only runs on the calling thread.
pub type Check<'a> = &'a mut dyn FnMut() -> Result<(), Cancelled>;

/// Why an item was not deleted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeletionError {
    Cancelled,
    /// An entry moved, disappeared or was replaced.
    EntryChanged,
    /// Something in the folder changed after the user confirmed it.
    ContentsChanged,
    /// The item is on another volume than its folder.
    OtherVolume,
    Os(i32),
}

impl From<Cancelled> for DeletionError {
    fn from(_: Cancelled) -> Self {
        Self::Cancelled
    }
}

type Result<T, E = DeletionError> = std::result::Result<T, E>;

fn last_error() -> DeletionError {
    DeletionError::Os(io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO))
}

/// The error of a lookup, where a missing entry means that something moved.
fn entry_error() -> DeletionError {
    match last_error() {
        DeletionError::Os(libc::ENOENT | libc::ENOTDIR | libc::ELOOP) => DeletionError::EntryChanged,
        error => error,
    }
}

/// A status time as a volume recorded it. A network server stamps these with
/// its own clock, so they are compared only with each other.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct StatusTime {
    pub seconds: i64,
    pub nanoseconds: i64,
}

/// What the volume says about an entry.
#[derive(Clone, Copy)]
pub struct Status(libc::stat);

#[allow(clippy::unnecessary_cast, clippy::useless_conversion)] // The types differ by platform.
impl Status {
    #[must_use]
    pub const fn device(&self) -> u64 {
        // Sign-extended, as in the scan.
        self.0.st_dev as i64 as u64
    }

    #[must_use]
    pub const fn inode(&self) -> u64 {
        self.0.st_ino
    }

    /// Zero where the file system doesn't know it.
    #[must_use]
    pub const fn birth_time(&self) -> StatusTime {
        #[cfg(target_os = "macos")]
        let (seconds, nanoseconds) = (self.0.st_birthtime, self.0.st_birthtime_nsec);
        #[cfg(not(target_os = "macos"))]
        let (seconds, nanoseconds) = (0, 0);
        StatusTime { seconds, nanoseconds }
    }

    const fn changed_at(&self) -> StatusTime {
        StatusTime {
            seconds: self.0.st_ctime,
            nanoseconds: self.0.st_ctime_nsec,
        }
    }

    const fn modified_at(&self) -> StatusTime {
        StatusTime {
            seconds: self.0.st_mtime,
            nanoseconds: self.0.st_mtime_nsec,
        }
    }

    fn is_folder(&self) -> bool {
        self.0.st_mode & libc::S_IFMT == libc::S_IFDIR
    }

    fn is_same_entry(&self, other: &Self) -> bool {
        self.0.st_dev == other.0.st_dev
            && self.0.st_ino == other.0.st_ino
            && self.birth_time() == other.birth_time()
    }
}

fn status_of(folder: RawFd, name: &CStr) -> Result<Status> {
    let mut status = MaybeUninit::uninit();
    let flags = libc::AT_SYMLINK_NOFOLLOW | AT_NO_LINKS;
    // SAFETY: the name is NUL-terminated and there is room for the result.
    if unsafe { libc::fstatat(folder, name.as_ptr(), status.as_mut_ptr(), flags) } != 0 {
        return Err(entry_error());
    }
    // SAFETY: the call succeeded and filled the struct.
    Ok(Status(unsafe { status.assume_init() }))
}

fn status_of_open(descriptor: RawFd) -> Result<Status> {
    let mut status = MaybeUninit::uninit();
    // SAFETY: there is room for the result; a bad descriptor only fails.
    if unsafe { libc::fstat(descriptor, status.as_mut_ptr()) } != 0 {
        return Err(last_error());
    }
    // SAFETY: the call succeeded and filled the struct.
    Ok(Status(unsafe { status.assume_init() }))
}

fn open_unchecked(folder: RawFd, name: &CStr) -> Option<OwnedFd> {
    // SAFETY: the name is NUL-terminated.
    let descriptor = unsafe { libc::openat(folder, name.as_ptr(), FOLDER_FLAGS) };
    // SAFETY: `openat` just returned this descriptor and nothing else owns it.
    (descriptor >= 0).then(|| unsafe { OwnedFd::from_raw_fd(descriptor) })
}

fn open_folder(folder: RawFd, name: &CStr, expected: &Status) -> Result<OwnedFd> {
    let opened = open_unchecked(folder, name).ok_or_else(entry_error)?;
    if status_of_open(opened.as_raw_fd())?.is_same_entry(expected) {
        Ok(opened)
    } else {
        Err(DeletionError::EntryChanged)
    }
}

/// An open folder and how far it was read.
struct Listing(*mut libc::DIR);

impl Listing {
    fn new(folder: OwnedFd) -> Result<Self> {
        // SAFETY: the descriptor is open and, on success, owned by the stream.
        let stream = unsafe { libc::fdopendir(folder.as_raw_fd()) };
        if stream.is_null() {
            return Err(last_error());
        }
        let _ = folder.into_raw_fd();
        Ok(Self(stream))
    }

    fn descriptor(&self) -> RawFd {
        // SAFETY: the stream is open.
        unsafe { libc::dirfd(self.0) }
    }

    /// The next name, except for `.` and `..`.
    fn next_name(&mut self) -> Result<Option<CString>> {
        loop {
            // SAFETY: the address of this thread's `errno`.
            unsafe { *errno() = 0 };
            // SAFETY: the stream is open and only used through `&mut self`.
            let entry = unsafe { libc::readdir(self.0) };
            if entry.is_null() {
                return match last_error() {
                    DeletionError::Os(0) => Ok(None),
                    error => Err(error),
                };
            }
            // SAFETY: the entry stays valid until the next call, and its name is
            // NUL-terminated.
            let name = unsafe { CStr::from_ptr((&raw const (*entry).d_name).cast()) };
            if name != c"." && name != c".." {
                return Ok(Some(name.to_owned()));
            }
        }
    }
}

impl Drop for Listing {
    fn drop(&mut self) {
        // SAFETY: the stream is open and closed once.
        unsafe { libc::closedir(self.0) };
    }
}

#[cfg(target_os = "macos")]
unsafe fn errno() -> *mut c_int {
    // SAFETY: always callable.
    unsafe { libc::__error() }
}

#[cfg(not(target_os = "macos"))]
unsafe fn errno() -> *mut c_int {
    // SAFETY: always callable.
    unsafe { libc::__errno_location() }
}

struct Entry {
    name: CString,
    status: Status,
}

/// What the confirmation read of an item before the user confirmed it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Inspection {
    /// The item's newest status change. Anything newer changed afterwards.
    pub newest_change: StatusTime,
    /// Whether this computer's clock stamps the volume's status times.
    pub uses_local_clock: bool,
    /// Whether an entry moved or disappeared while the item was read.
    pub moved_while_read: bool,
}

/// Recognizes the changes a batch makes itself. Removing a link changes the
/// status time of the file's other links, but not their modification time.
/// Right after each removal this reads that status time through the file's
/// identity, so a later visit can tell the removal from a write after it, even
/// one that restored the modification time.
#[derive(Debug, Default)]
pub struct OwnChanges {
    /// By device and inode.
    removal_times: HashMap<(u64, u64), StatusTime>,
}

impl OwnChanges {
    fn is_changed(&self, status: &Status, limit: StatusTime) -> bool {
        if status.changed_at() <= limit {
            return false;
        }
        self.removal_times
            .get(&(status.device(), status.inode()))
            .is_none_or(|&removal| status.changed_at() > removal || status.modified_at() > limit)
    }

    /// `/.vol/<device>/<inode>` finds the file without a name or read
    /// permission. A file the volume cannot find that way keeps no time, so
    /// the batch stops at its next link.
    fn record_removal(&mut self, status: &Status) {
        if status.is_folder() || status.0.st_nlink <= 1 {
            return;
        }
        let Ok(path) = CString::new(format!("/.vol/{}/{}", status.0.st_dev, status.0.st_ino)) else {
            return;
        };
        let mut current = MaybeUninit::uninit();
        // SAFETY: the path is NUL-terminated and there is room for the result.
        if unsafe { libc::lstat(path.as_ptr(), current.as_mut_ptr()) } != 0 {
            return;
        }
        // SAFETY: the call succeeded and filled the struct.
        let current = Status(unsafe { current.assume_init() });
        if current.is_same_entry(status) {
            self.removal_times
                .insert((current.device(), current.inode()), current.changed_at());
        }
    }
}

/// Visits each entry at or below `name` on the root's volume, root first,
/// until `visit` returns false. Returns whether it visited them all.
/// Status-change times cover added, removed, renamed, and rewritten entries.
/// The walk follows no links and keeps a fixed number of descriptors open
/// however deep the tree is.
fn walk_tree(
    parent: RawFd,
    name: &CStr,
    root: &Status,
    check: Check<'_>,
    visit: &mut dyn FnMut(&Status) -> bool,
) -> Result<bool> {
    /// The folders to visit in `folder`, or `None` when the visit stopped.
    fn subfolders(
        folder: &OwnedFd,
        root: &Status,
        check: Check<'_>,
        visit: &mut dyn FnMut(&Status) -> bool,
    ) -> Result<Option<Vec<Entry>>> {
        let copy = folder.try_clone().map_err(|_| last_error())?;
        let mut listing = Listing::new(copy)?;
        let mut subfolders = Vec::new();
        while let Some(name) = listing.next_name()? {
            check()?;
            let status = status_of(folder.as_raw_fd(), &name)?;
            if status.device() != root.device() {
                continue;
            }
            if !visit(&status) {
                return Ok(None);
            }
            if status.is_folder() {
                subfolders.push(Entry { name, status });
            }
        }
        Ok(Some(subfolders))
    }

    if !visit(root) {
        return Ok(false);
    }
    if !root.is_folder() {
        return Ok(true);
    }
    let mut current = open_folder(parent, name, root)?;
    let mut current_status = *root;
    let Some(mut pending) = subfolders(&current, root, check, visit)? else {
        return Ok(false);
    };
    let mut ancestors: Vec<(Status, Vec<Entry>)> = Vec::new();
    loop {
        if let Some(next) = pending.pop() {
            let child = open_folder(current.as_raw_fd(), &next.name, &next.status)?;
            let Some(child_pending) = subfolders(&child, root, check, visit)? else {
                return Ok(false);
            };
            if child_pending.is_empty() {
                continue;
            }
            ancestors.push((current_status, pending));
            current = child;
            current_status = next.status;
            pending = child_pending;
        } else if let Some((status, enclosing_pending)) = ancestors.pop() {
            current = open_folder(current.as_raw_fd(), c"..", &status)?;
            current_status = status;
            pending = enclosing_pending;
        } else {
            return Ok(true);
        }
    }
}

/// Reads the newest status change at or below the item `name` in the folder
/// `parent`. A deletion later stops at anything newer.
///
/// # Errors
/// [`DeletionError::EntryChanged`] when there is no such item.
pub fn inspect(parent: &CStr, name: &CStr, check: Check<'_>) -> Result<Inspection> {
    let item = ConfirmedItem::open(parent, name)?;
    if !item.is_on_volume_of_folder() {
        return Err(DeletionError::OtherVolume);
    }
    let folder = item.parent.as_raw_fd();
    let uses_local_clock = is_local(folder)?;
    let mut newest_change = item.status.changed_at();
    let walked = walk_tree(folder, name, &item.status, check, &mut |status| {
        newest_change = newest_change.max(status.changed_at());
        true
    });
    let moved_while_read = match walked {
        Ok(_) => false,
        Err(DeletionError::EntryChanged) => true,
        Err(error) => return Err(error),
    };
    Ok(Inspection {
        newest_change,
        uses_local_clock,
        moved_while_read,
    })
}

#[cfg(target_os = "macos")]
fn is_local(descriptor: RawFd) -> Result<bool> {
    let mut volume = MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: there is room for the result; a bad descriptor only fails.
    if unsafe { libc::fstatfs(descriptor, volume.as_mut_ptr()) } != 0 {
        return Err(last_error());
    }
    // SAFETY: the call succeeded and filled the struct.
    let flags = unsafe { volume.assume_init() }.f_flags;
    Ok(flags & libc::MNT_LOCAL.cast_unsigned() != 0)
}

#[cfg(not(target_os = "macos"))]
#[allow(clippy::unnecessary_wraps)]
fn is_local(_descriptor: RawFd) -> Result<bool> {
    Ok(true)
}

/// An item in its folder, which stays open so that nothing else can take the
/// folder's place.
pub struct ConfirmedItem {
    parent: OwnedFd,
    parent_path: CString,
    parent_status: Status,
    name: CString,
    status: Status,
}

/// How a deletion ended early.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IncompleteDeletion {
    pub error: DeletionError,
    /// Whether some of the folder's contents are gone.
    pub removed_contents: bool,
}

impl ConfirmedItem {
    /// Finds the item `name` in the folder at `parent`, a path without links.
    ///
    /// # Errors
    /// [`DeletionError::EntryChanged`] when there is no such item, or why the
    /// folder could not be opened.
    pub fn open(parent: &CStr, name: &CStr) -> Result<Self> {
        let folder = open_unchecked(libc::AT_FDCWD, parent).ok_or_else(last_error)?;
        let bytes = name.to_bytes();
        if matches!(bytes, b"" | b"." | b"..") || bytes.contains(&b'/') {
            return Err(DeletionError::Os(libc::EINVAL));
        }
        Ok(Self {
            parent_status: status_of_open(folder.as_raw_fd())?,
            status: status_of(folder.as_raw_fd(), name)?,
            parent: folder,
            parent_path: parent.to_owned(),
            name: name.to_owned(),
        })
    }

    #[must_use]
    pub const fn status(&self) -> &Status {
        &self.status
    }

    /// A mount point is on another volume, which must not be deleted.
    #[must_use]
    pub fn is_on_volume_of_folder(&self) -> bool {
        self.status.device() == self.parent_status.device()
    }

    /// Where the open folder really is.
    ///
    /// # Errors
    /// When the system can't tell.
    #[cfg(target_os = "macos")]
    pub fn folder_path(&self) -> Result<CString> {
        let mut buffer = [0_u8; MAXIMUM_PATH_LENGTH];
        // SAFETY: the descriptor is open and the buffer holds `MAXPATHLEN` bytes.
        if unsafe { libc::fcntl(self.parent.as_raw_fd(), libc::F_GETPATH, buffer.as_mut_ptr()) } != 0 {
            return Err(last_error());
        }
        CStr::from_bytes_until_nul(&buffer)
            .map(CStr::to_owned)
            .map_err(|_| DeletionError::Os(libc::ENAMETOOLONG))
    }

    /// Where the open folder really is.
    ///
    /// # Errors
    /// When the system can't tell.
    #[cfg(not(target_os = "macos"))]
    pub fn folder_path(&self) -> Result<CString> {
        use std::os::unix::ffi::OsStringExt;
        let link = format!("/proc/self/fd/{}", self.parent.as_raw_fd());
        let path = std::fs::read_link(link).map_err(|_| last_error())?;
        CString::new(path.into_os_string().into_vec()).map_err(|_| DeletionError::Os(libc::EINVAL))
    }

    /// Whether nothing at or below the item changed after `limit`, apart from
    /// what this batch did.
    ///
    /// # Errors
    /// Cancellation, and whatever keeps the item from being read.
    pub fn is_unchanged(&self, limit: StatusTime, own: &OwnChanges, check: Check<'_>) -> Result<bool> {
        let parent = self.parent.as_raw_fd();
        match walk_tree(parent, &self.name, &self.status, check, &mut |status| {
            !own.is_changed(status, limit)
        }) {
            Err(DeletionError::EntryChanged) => Ok(false),
            result => result,
        }
    }

    /// What is at `relative_path` inside the item, or the item itself if that
    /// is empty.
    #[must_use]
    pub fn status_inside(&self, relative_path: &[u8]) -> Option<Status> {
        if relative_path.is_empty() {
            return Some(self.status);
        }
        let mut names = Vec::new();
        for name in relative_path.split(|&byte| byte == b'/') {
            if matches!(name, b"" | b"." | b"..") {
                return None;
            }
            names.push(CString::new(name).ok()?);
        }
        let name = names.pop()?;
        let mut folder = open_unchecked(self.parent.as_raw_fd(), &self.name)?;
        for name in &names {
            folder = open_unchecked(folder.as_raw_fd(), name)?;
        }
        status_of(folder.as_raw_fd(), &name).ok()
    }

    /// Deletes the item for good. Stops at anything that moved, and at
    /// anything in it that changed after `limit`.
    ///
    /// # Errors
    /// Why it stopped, and whether anything is gone already.
    pub fn delete(
        &self,
        limit: StatusTime,
        own: &mut OwnChanges,
        check: Check<'_>,
    ) -> Result<(), IncompleteDeletion> {
        let mut removed_contents = false;
        self.delete_entries(limit, own, check, &mut removed_contents)
            .map_err(|error| IncompleteDeletion {
                error,
                removed_contents,
            })
    }

    fn delete_entries(
        &self,
        limit: StatusTime,
        own: &mut OwnChanges,
        check: Check<'_>,
        removed_contents: &mut bool,
    ) -> Result<()> {
        check()?;
        let mut path = DeletionPath::default();
        path.push(Entry {
            name: self.name.clone(),
            status: self.status,
        });
        if !self.status.is_folder() {
            path.unlink_last(self, check)?;
            own.record_removal(&self.status);
            return Ok(());
        }

        let root = open_folder(self.parent.as_raw_fd(), &self.name, &self.status)?;
        let mut listing = Listing::new(root)?;
        loop {
            check()?;
            let folder = listing.descriptor();
            if let Some(name) = listing.next_name()? {
                let status = status_of(folder, &name)?;
                if status.device() != self.status.device() {
                    return Err(DeletionError::Os(libc::EXDEV));
                }
                // A folder that passed the change check can gain entries before its removal.
                if own.is_changed(&status, limit) {
                    return Err(DeletionError::ContentsChanged);
                }
                let child = if status.is_folder() {
                    Some(Listing::new(open_folder(folder, &name, &status)?)?)
                } else {
                    None
                };
                path.push(Entry { name, status });
                if let Some(child) = child {
                    listing = child;
                } else {
                    path.unlink_last(self, check)?;
                    own.record_removal(&status);
                    *removed_contents = true;
                }
            } else {
                let Some(ancestor) = path.parent().map(|entry| entry.status) else {
                    return path.unlink_last(self, check);
                };
                let enclosing = open_folder(folder, c"..", &ancestor)?;
                path.unlink_last(self, check)?;
                *removed_contents = true;
                listing = Listing::new(enclosing)?;
            }
        }
    }
}

/// The path from the confirmed folder to the entry being deleted. It is split
/// only where a single lookup would exceed [`MAXIMUM_PATH_LENGTH`].
#[derive(Default)]
struct DeletionPath {
    entries: Vec<Entry>,
    /// The parts before `tail`, each a path that ends in a folder.
    prefixes: Vec<(Vec<u8>, Status)>,
    /// Ends with a NUL.
    tail: Vec<u8>,
}

fn terminated(path: &[u8]) -> Result<&CStr> {
    CStr::from_bytes_until_nul(path).map_err(|_| DeletionError::Os(libc::EINVAL))
}

fn expect_entry(folder: RawFd, path: &[u8], expected: &Status) -> Result<()> {
    if status_of(folder, terminated(path)?)?.is_same_entry(expected) {
        Ok(())
    } else {
        Err(DeletionError::EntryChanged)
    }
}

impl DeletionPath {
    fn parent(&self) -> Option<&Entry> {
        self.entries
            .len()
            .checked_sub(2)
            .map(|index| &self.entries[index])
    }

    fn push(&mut self, entry: Entry) {
        let name = entry.name.as_bytes_with_nul();
        if let Some(parent) = self.entries.last() {
            if self.tail.len() + name.len() > MAXIMUM_PATH_LENGTH {
                self.prefixes
                    .push((std::mem::take(&mut self.tail), parent.status));
            } else if let Some(last) = self.tail.last_mut() {
                *last = b'/';
            }
        }
        self.tail.extend_from_slice(name);
        self.entries.push(entry);
    }

    /// Removes the last entry if it and the folders above it are still where
    /// they were found.
    fn unlink_last(&mut self, item: &ConfirmedItem, check: Check<'_>) -> Result<()> {
        let Some(entry) = self.entries.last() else {
            return Err(DeletionError::EntryChanged);
        };
        // An open folder stays valid if it moves. Look up removals from the confirmed
        // location, checking the selected root as well as the parent and the entry.
        expect_entry(
            libc::AT_FDCWD,
            item.parent_path.as_bytes_with_nul(),
            &item.parent_status,
        )?;
        let parent = item.parent.as_raw_fd();
        if self.entries.len() > 2 {
            let root = &self.entries[0];
            expect_entry(parent, root.name.as_bytes_with_nul(), &root.status)?;
        }
        let mut opened: Option<OwnedFd> = None;
        for (path, status) in &self.prefixes {
            let from = opened.as_ref().map_or(parent, AsRawFd::as_raw_fd);
            opened = Some(open_folder(from, terminated(path)?, status)?);
        }
        let anchor = opened.as_ref().map_or(parent, AsRawFd::as_raw_fd);

        let name_length = entry.name.as_bytes_with_nul().len();
        let parent_length = self.tail.len() - name_length;
        if parent_length > 0
            && let Some(folder) = self.parent()
        {
            let mut path = self.tail[..parent_length].to_vec();
            path[parent_length - 1] = 0;
            expect_entry(anchor, &path, &folder.status)?;
        }
        expect_entry(anchor, &self.tail, &entry.status)?;
        check()?;
        // The identity check and the removal are separate operations.
        let flags = if entry.status.is_folder() {
            libc::AT_REMOVEDIR | AT_NO_LINKS
        } else {
            AT_NO_LINKS
        };
        let path = terminated(&self.tail)?;
        // SAFETY: the path is NUL-terminated and the descriptor is open.
        if unsafe { libc::unlinkat(anchor, path.as_ptr(), flags) } != 0 {
            return Err(entry_error());
        }

        self.entries.pop();
        self.tail.truncate(parent_length);
        if let Some(last) = self.tail.last_mut() {
            *last = 0;
        } else if let Some((path, _)) = self.prefixes.pop() {
            self.tail = path;
        }
        Ok(())
    }
}

impl std::fmt::Debug for ConfirmedItem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConfirmedItem")
            .field("folder", &self.parent_path)
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for Status {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Status")
            .field("device", &self.device())
            .field("inode", &self.inode())
            .finish_non_exhaustive()
    }
}
