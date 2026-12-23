//! Reads what changed below a folder from its volume's FSEvents journal
//! (Swift `DarwinFileSystemEventHistoryProvider`).
//!
//! The few CoreServices, CoreFoundation and libdispatch functions it needs
//! are declared here rather than pulled in as binding crates.

use std::ffi::{CStr, CString, c_char, c_void};
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::ptr;
use std::sync::Arc;
use std::time::Duration;

use radix_core::Cancelled;
use radix_scan::rescan::FileSystemEventRecord;
use radix_scan::rescan::history::{Checkpoint, EventCollector, EventPaths, HistoryError};
use radix_scan::rescan::watch::{WatchedEvent, WatchedFolder};

mod ffi {
    use std::ffi::{c_char, c_void};

    pub(super) type CFTypeRef = *const c_void;
    pub(super) type FSEventStreamRef = *mut c_void;
    pub(super) type DispatchQueue = *mut c_void;

    pub(super) type Callback = extern "C" fn(
        stream: *const c_void,
        info: *mut c_void,
        event_count: usize,
        event_paths: *mut c_void,
        event_flags: *const u32,
        event_ids: *const u64,
    );

    #[repr(C)]
    pub(super) struct FSEventStreamContext {
        pub version: isize,
        pub info: *mut c_void,
        pub retain: Option<extern "C" fn(*const c_void) -> *const c_void>,
        pub release: Option<extern "C" fn(*const c_void)>,
        pub copy_description: Option<extern "C" fn(*const c_void) -> CFTypeRef>,
    }

    /// `CFArrayCallBacks`; only its address is used.
    #[repr(C)]
    pub(super) struct CFArrayCallBacks {
        opaque: [u8; 0],
    }

    /// `CFUUIDBytes`.
    #[repr(C)]
    pub(super) struct CFUUIDBytes {
        pub bytes: [u8; 16],
    }

    pub(super) const UTF8: u32 = 0x0800_0100;
    pub(super) const SINT64: isize = 4;
    pub(super) const CREATE_USE_CF_TYPES: u32 = 0x01;
    pub(super) const CREATE_USE_EXTENDED_DATA: u32 = 0x40;
    pub(super) const CREATE_NO_DEFER: u32 = 0x02;
    pub(super) const CREATE_WATCH_ROOT: u32 = 0x04;
    pub(super) const CREATE_FILE_EVENTS: u32 = 0x10;
    pub(super) const CREATE_FULL_HISTORY: u32 = 0x80;

    #[link(name = "CoreServices", kind = "framework")]
    unsafe extern "C" {
        pub(super) fn FSEventsGetCurrentEventId() -> u64;
        pub(super) fn FSEventsCopyUUIDForDevice(device: libc::dev_t) -> CFTypeRef;
        pub(super) fn FSEventStreamCreateRelativeToDevice(
            allocator: CFTypeRef,
            callback: Callback,
            context: *const FSEventStreamContext,
            device: libc::dev_t,
            relative_paths: CFTypeRef,
            since_when: u64,
            latency: f64,
            flags: u32,
        ) -> FSEventStreamRef;
        pub(super) fn FSEventStreamCreate(
            allocator: CFTypeRef,
            callback: Callback,
            context: *const FSEventStreamContext,
            paths: CFTypeRef,
            since_when: u64,
            latency: f64,
            flags: u32,
        ) -> FSEventStreamRef;
        pub(super) fn FSEventStreamSetDispatchQueue(stream: FSEventStreamRef, queue: DispatchQueue);
        pub(super) fn FSEventStreamStart(stream: FSEventStreamRef) -> u8;
        pub(super) fn FSEventStreamStop(stream: FSEventStreamRef);
        pub(super) fn FSEventStreamInvalidate(stream: FSEventStreamRef);
        pub(super) fn FSEventStreamRelease(stream: FSEventStreamRef);
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        #[link_name = "kCFTypeArrayCallBacks"]
        pub(super) static TYPE_ARRAY_CALLBACKS: CFArrayCallBacks;
        pub(super) fn CFRelease(object: CFTypeRef);
        pub(super) fn CFUUIDGetUUIDBytes(uuid: CFTypeRef) -> CFUUIDBytes;
        pub(super) fn CFStringCreateWithBytes(
            allocator: CFTypeRef,
            bytes: *const u8,
            length: isize,
            encoding: u32,
            is_external_representation: u8,
        ) -> CFTypeRef;
        pub(super) fn CFStringGetLength(string: CFTypeRef) -> isize;
        pub(super) fn CFStringGetMaximumSizeForEncoding(length: isize, encoding: u32) -> isize;
        pub(super) fn CFStringGetCString(
            string: CFTypeRef,
            buffer: *mut c_char,
            size: isize,
            encoding: u32,
        ) -> u8;
        pub(super) fn CFNumberGetValue(number: CFTypeRef, kind: isize, value: *mut c_void) -> u8;
        pub(super) fn CFArrayGetCount(array: CFTypeRef) -> isize;
        pub(super) fn CFArrayGetValueAtIndex(array: CFTypeRef, index: isize) -> CFTypeRef;
        pub(super) fn CFDictionaryGetValue(dictionary: CFTypeRef, key: CFTypeRef) -> CFTypeRef;
        pub(super) fn CFArrayCreate(
            allocator: CFTypeRef,
            values: *const CFTypeRef,
            count: isize,
            callbacks: *const CFArrayCallBacks,
        ) -> CFTypeRef;
    }

    // libdispatch is part of libSystem, which every program links.
    unsafe extern "C" {
        pub(super) fn dispatch_queue_create(label: *const c_char, attributes: *const c_void)
        -> DispatchQueue;
        pub(super) fn dispatch_release(object: DispatchQueue);
    }
}

type HistoryResult<T> = Result<T, HistoryError>;

const LATENCY: Duration = Duration::from_millis(50);
const TIMEOUT: Duration = Duration::from_secs(10);
const DATA_VOLUME_PATH: &str = "/System/Volumes/Data";

/// The current position in the journal of the volume that holds `target_path`.
/// A scan that starts afterwards can replay later changes from here.
///
/// # Errors
/// When the volume has no usable journal.
pub fn checkpoint(target_path: &str) -> HistoryResult<Checkpoint> {
    let volume = Volume::holding(target_path)?;
    // SAFETY: takes no arguments and has no preconditions.
    let event_id = unsafe { ffi::FSEventsGetCurrentEventId() };
    if event_id == 0 {
        return Err(HistoryError::EventIdUnavailable);
    }
    Ok(Checkpoint {
        volume_uuid: volume.uuid,
        event_id,
    })
}

/// The events in `(since, through]`, and any that invalidate the history
/// whatever their ID.
///
/// # Errors
/// When the history cannot be read, or `check` cancels.
pub fn history(
    target_path: &str,
    since: &Checkpoint,
    through: &Checkpoint,
    check: &dyn Fn() -> Result<(), Cancelled>,
) -> HistoryResult<Vec<FileSystemEventRecord>> {
    check()?;
    let volume = Volume::holding(target_path)?;
    let is_same_volume = |checkpoint: &Checkpoint| checkpoint.volume_uuid.eq_ignore_ascii_case(&volume.uuid);
    if !is_same_volume(since) || !is_same_volume(through) {
        return Err(HistoryError::VolumeChanged);
    }
    if through.event_id < since.event_id {
        return Err(HistoryError::EventIdRolledBack);
    }
    if since.event_id == 0 {
        return Err(HistoryError::InvalidCheckpointRange);
    }
    if through.event_id == since.event_id {
        return Ok(Vec::new());
    }

    let relative_path = volume.paths.relative_target_path.clone();
    let collector = Arc::new(Collector {
        events: EventCollector::new(since.event_id..=through.event_id, volume.paths),
        path_key: CfObject::string("path").ok_or(HistoryError::StreamCreationFailed)?,
        file_id_key: CfObject::string("fileID").ok_or(HistoryError::StreamCreationFailed)?,
    });
    // Dropping the stream stops it, whichever way the wait ends.
    let paths = CfObject::string_array(&[&relative_path]).ok_or(HistoryError::StreamCreationFailed)?;
    let _stream = EventStream::start(
        &collector,
        c"io.github.izhanwm.radixflash.fsevents.history",
        |context| {
            // SAFETY: `context` and `paths` are live for the call, which copies the
            // context and retains the paths. The callback expects a `Collector`.
            unsafe {
                ffi::FSEventStreamCreateRelativeToDevice(
                    ptr::null(),
                    receive_events,
                    context,
                    volume.device,
                    paths.0,
                    since.event_id,
                    LATENCY.as_secs_f64(),
                    ffi::CREATE_FILE_EVENTS
                        | ffi::CREATE_WATCH_ROOT
                        | ffi::CREATE_NO_DEFER
                        | ffi::CREATE_FULL_HISTORY
                        | ffi::CREATE_USE_CF_TYPES
                        | ffi::CREATE_USE_EXTENDED_DATA,
                )
            }
        },
    )?;
    collector.events.wait(TIMEOUT, check)
}

struct Collector {
    events: EventCollector,
    /// Keys of the dictionaries that describe events.
    path_key: CfObject,
    file_id_key: CfObject,
}

/// The volume a target is on (Swift `VolumeContext`).
struct Volume {
    device: libc::dev_t,
    uuid: String,
    paths: EventPaths,
}

impl Volume {
    fn holding(target_path: &str) -> HistoryResult<Self> {
        // The system volume is read-only, so the startup disk's history is that of
        // the Data volume, seen through the firmlinks.
        if target_path == "/"
            && let Ok(mut data) = Self::holding(DATA_VOLUME_PATH)
            && data.paths.relative_target_path.is_empty()
        {
            data.paths.scan_target_path = target_path.to_owned();
            data.paths.shows_data_volume_through_firmlinks = true;
            return Ok(data);
        }
        let unavailable = |_| HistoryError::TargetUnavailable;
        let target = open_directory(target_path).map_err(unavailable)?;
        let device = device_of(&target).map_err(unavailable)?;
        let file_system = file_system_of(&target).map_err(unavailable)?;
        if file_system.f_flags & libc::MNT_LOCAL.cast_unsigned() == 0 {
            return Err(HistoryError::NonLocalVolume);
        }

        let physical_target = physical_path(&target).map_err(unavailable)?;
        // SAFETY: the kernel NUL-terminates `f_mntonname`, and
        // `file_system` outlives the borrow.
        let mount_path = unsafe { CStr::from_ptr(file_system.f_mntonname.as_ptr()) };
        let mount = open_directory_c(mount_path).map_err(unavailable)?;
        if device_of(&mount).map_err(unavailable)? != device {
            return Err(HistoryError::TargetUnavailable);
        }
        let root_path = physical_path(&mount).map_err(unavailable)?;
        let relative_target_path = if physical_target == root_path {
            String::new()
        } else {
            physical_target
                .strip_prefix(root_path.trim_end_matches('/'))
                .and_then(|rest| rest.strip_prefix('/'))
                .ok_or(HistoryError::TargetUnavailable)?
                .to_owned()
        };
        Ok(Self {
            device,
            uuid: volume_uuid(device).ok_or(HistoryError::VolumeUuidUnavailable)?,
            paths: EventPaths {
                root_path,
                relative_target_path,
                scan_target_path: target_path.to_owned(),
                shows_data_volume_through_firmlinks: false,
            },
        })
    }
}

fn open_directory(path: &str) -> io::Result<OwnedFd> {
    open_directory_c(&CString::new(path)?)
}

fn open_directory_c(path: &CStr) -> io::Result<OwnedFd> {
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
    // SAFETY: `path` is NUL-terminated and outlives the call.
    let descriptor = unsafe { libc::open(path.as_ptr(), flags) };
    if descriptor < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `open` just returned this descriptor and nothing else owns it.
    Ok(unsafe { OwnedFd::from_raw_fd(descriptor) })
}

fn device_of(file: &OwnedFd) -> io::Result<libc::dev_t> {
    let mut status = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: the descriptor is open and `status` has room for a `stat`.
    if unsafe { libc::fstat(file.as_raw_fd(), status.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fstat` succeeded, so it filled `status`.
    Ok(unsafe { status.assume_init() }.st_dev)
}

fn file_system_of(file: &OwnedFd) -> io::Result<libc::statfs> {
    let mut status = MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: the descriptor is open and `status` has room for a `statfs`.
    if unsafe { libc::fstatfs(file.as_raw_fd(), status.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fstatfs` succeeded, so it filled `status`.
    Ok(unsafe { status.assume_init() })
}

/// The descriptor's path with symlinks resolved and firmlinks not followed,
/// which is how FSEvents names items relative to their volume.
fn physical_path(file: &OwnedFd) -> io::Result<String> {
    // MAXPATHLEN, which `F_GETPATH…` requires.
    let mut buffer = [0u8; 1024];
    // SAFETY: the descriptor is open and the buffer holds MAXPATHLEN bytes.
    let result = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH_NOFIRMLINK, buffer.as_mut_ptr()) };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    CStr::from_bytes_until_nul(&buffer)
        .map(|path| path.to_string_lossy().into_owned())
        .map_err(io::Error::other)
}

/// The journal's UUID; `None` when the volume keeps no journal.
fn volume_uuid(device: libc::dev_t) -> Option<String> {
    // SAFETY: any device number is allowed; the result is null or owned.
    let uuid = CfObject::new(unsafe { ffi::FSEventsCopyUUIDForDevice(device) })?;
    // SAFETY: `uuid` is a live CFUUID.
    let bytes = unsafe { ffi::CFUUIDGetUUIDBytes(uuid.0) }.bytes;
    let mut text = String::with_capacity(36);
    for (index, byte) in bytes.iter().enumerate() {
        if matches!(index, 4 | 6 | 8 | 10) {
            text.push('-');
        }
        text.push_str(&format!("{byte:02X}"));
    }
    Some(text)
}

/// An owned CoreFoundation reference.
struct CfObject(ffi::CFTypeRef);

// SAFETY: these hold immutable CoreFoundation objects, which any thread may
// use and release.
unsafe impl Send for CfObject {}
// SAFETY: as above.
unsafe impl Sync for CfObject {}

impl CfObject {
    fn new(object: ffi::CFTypeRef) -> Option<Self> {
        (!object.is_null()).then_some(Self(object))
    }

    fn string(text: &str) -> Option<Self> {
        let length = isize::try_from(text.len()).ok()?;
        // SAFETY: the bytes are valid UTF-8 for `length`, and are copied.
        Self::new(unsafe { ffi::CFStringCreateWithBytes(ptr::null(), text.as_ptr(), length, ffi::UTF8, 0) })
    }

    /// A `CFArray` of `CFString`s.
    fn string_array(texts: &[&str]) -> Option<Self> {
        let strings = texts
            .iter()
            .map(|text| Self::string(text))
            .collect::<Option<Vec<_>>>()?;
        let values: Vec<ffi::CFTypeRef> = strings.iter().map(|string| string.0).collect();
        let count = isize::try_from(values.len()).ok()?;
        // SAFETY: `values` holds `count` live CFStrings, which the array
        // retains through the standard callbacks.
        Self::new(unsafe {
            ffi::CFArrayCreate(
                ptr::null(),
                values.as_ptr(),
                count,
                &raw const ffi::TYPE_ARRAY_CALLBACKS,
            )
        })
    }
}

/// # Safety
/// `string` is null or a live `CFString`.
unsafe fn text_of(string: ffi::CFTypeRef) -> Option<String> {
    if string.is_null() {
        return None;
    }
    // SAFETY: a live CFString, as the caller promises.
    let length = unsafe { ffi::CFStringGetLength(string) };
    // SAFETY: a plain calculation. The result leaves out the terminator.
    let size = unsafe { ffi::CFStringGetMaximumSizeForEncoding(length, ffi::UTF8) }.checked_add(1)?;
    let mut buffer = vec![0_u8; usize::try_from(size).ok()?];
    // SAFETY: the buffer has room for `size` bytes, terminator included.
    let is_copied =
        unsafe { ffi::CFStringGetCString(string, buffer.as_mut_ptr().cast(), size, ffi::UTF8) } != 0;
    if !is_copied {
        return None;
    }
    let text = CStr::from_bytes_until_nul(&buffer).ok()?;
    Some(text.to_string_lossy().into_owned())
}

/// # Safety
/// `number` is null or a live `CFNumber`.
unsafe fn integer_of(number: ffi::CFTypeRef) -> Option<u64> {
    if number.is_null() {
        return None;
    }
    let mut value = 0_i64;
    // SAFETY: a live CFNumber, as the caller promises, and room for an `i64`.
    let is_exact = unsafe { ffi::CFNumberGetValue(number, ffi::SINT64, (&raw mut value).cast()) } != 0;
    is_exact.then_some(value.cast_unsigned())
}

impl Drop for CfObject {
    fn drop(&mut self) {
        // SAFETY: this value owns one reference to a non-null object.
        unsafe { ffi::CFRelease(self.0) };
    }
}

/// A running stream and its queue (Swift `FSEventStreamLifetime`). The
/// stream holds its own reference to what its callback uses, so one still in
/// flight when the stream stops keeps it alive.
struct EventStream {
    stream: ffi::FSEventStreamRef,
    queue: ffi::DispatchQueue,
}

// SAFETY: any thread may stop and release a stream, which `Drop` does once.
unsafe impl Send for EventStream {}
// SAFETY: a shared reference allows nothing.
unsafe impl Sync for EventStream {}

impl EventStream {
    /// `create` gets the context that makes the stream hold `info` and must
    /// pass it on to a callback for that type.
    fn start<T: Send + Sync>(
        info: &Arc<T>,
        label: &CStr,
        create: impl FnOnce(*const ffi::FSEventStreamContext) -> ffi::FSEventStreamRef,
    ) -> HistoryResult<Self> {
        let failed = HistoryError::StreamCreationFailed;
        let context = ffi::FSEventStreamContext {
            version: 0,
            info: Arc::as_ptr(info).cast_mut().cast::<c_void>(),
            retain: Some(retain::<T>),
            release: Some(release::<T>),
            copy_description: None,
        };
        let stream = create(&raw const context);
        if stream.is_null() {
            return Err(failed);
        }
        // SAFETY: the label is NUL-terminated; null attributes ask for a
        // serial queue.
        let queue = unsafe { ffi::dispatch_queue_create(label.as_ptr(), ptr::null()) };
        if queue.is_null() {
            // SAFETY: the stream was created above and never scheduled.
            unsafe { ffi::FSEventStreamRelease(stream) };
            return Err(failed);
        }
        // SAFETY: both objects are live; the stream retains the queue.
        unsafe { ffi::FSEventStreamSetDispatchQueue(stream, queue) };
        // From here `Drop` invalidates and releases both.
        let started = Self { stream, queue };
        // SAFETY: the stream is live and scheduled on a queue.
        if unsafe { ffi::FSEventStreamStart(stream) } == 0 {
            return Err(HistoryError::StreamStartFailed);
        }
        Ok(started)
    }
}

impl Drop for EventStream {
    fn drop(&mut self) {
        // SAFETY: this value owns the stream, which is scheduled on
        // `queue`, and one reference to the queue. Both are released once.
        unsafe {
            ffi::FSEventStreamStop(self.stream);
            ffi::FSEventStreamInvalidate(self.stream);
            ffi::FSEventStreamRelease(self.stream);
            ffi::dispatch_release(self.queue);
        }
    }
}

extern "C" fn retain<T>(info: *const c_void) -> *const c_void {
    // SAFETY: `info` came from `Arc::as_ptr` of a `T` that is alive, because
    // whoever retains it holds a reference.
    unsafe { Arc::increment_strong_count(info.cast::<T>()) };
    info
}

extern "C" fn release<T>(info: *const c_void) {
    // SAFETY: balances one `retain`.
    unsafe { Arc::decrement_strong_count(info.cast::<T>()) };
}

extern "C" fn receive_events(
    _stream: *const c_void,
    info: *mut c_void,
    event_count: usize,
    event_paths: *mut c_void,
    event_flags: *const u32,
    event_ids: *const u64,
) {
    if info.is_null() || event_count == 0 {
        return;
    }
    // SAFETY: the stream holds a reference to the collector while its
    // callback runs.
    let collector = unsafe { &*info.cast_const().cast::<Collector>() };
    let items = event_paths.cast_const();
    // SAFETY: with `UseCFTypes` this is an array, live during the callback.
    let item_count = unsafe { ffi::CFArrayGetCount(items) };
    collector.events.receive((0..event_count).map(|index| {
        // SAFETY: FSEvents passes `event_count` flags and IDs.
        let (flags, event_id) = unsafe { (*event_flags.add(index), *event_ids.add(index)) };
        let item = match isize::try_from(index) {
            // SAFETY: the index is within the array.
            Ok(index) if index < item_count => unsafe { ffi::CFArrayGetValueAtIndex(items, index) },
            _ => ptr::null(),
        };
        if item.is_null() {
            return (String::new(), None, flags, event_id);
        }
        // SAFETY: with `UseExtendedData`, items are dictionaries that map these
        // keys to a string and a number.
        let (path, file_id) = unsafe {
            (
                text_of(ffi::CFDictionaryGetValue(item, collector.path_key.0)),
                integer_of(ffi::CFDictionaryGetValue(item, collector.file_id_key.0)),
            )
        };
        (path.unwrap_or_default(), file_id, flags, event_id)
    }));
}

/// Receives the events of a watched folder on a thread of the system's.
pub type Listener = Box<dyn Fn(Vec<WatchedEvent>) + Send + Sync>;

struct Watcher {
    folder: WatchedFolder,
    listener: Listener,
}

/// Reports changes until it is dropped. One report may still arrive while
/// that happens.
pub struct FolderWatch(#[allow(dead_code)] EventStream);

impl std::fmt::Debug for FolderWatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FolderWatch")
    }
}

/// Replays the events since `folder.since` and goes on with new ones, each
/// batch at most `latency` late.
///
/// # Errors
/// When the stream does not start.
pub fn watch(folder: WatchedFolder, latency: Duration, listener: Listener) -> HistoryResult<FolderWatch> {
    let paths = CfObject::string_array(&folder.paths_to_watch()).ok_or(HistoryError::StreamCreationFailed)?;
    let since = folder.since;
    let watcher = Arc::new(Watcher { folder, listener });
    EventStream::start(
        &watcher,
        c"io.github.izhanwm.radixflash.fsevents.changes",
        |context| {
            // SAFETY: `context` and `paths` are live for the call, which copies the
            // context and retains the paths. The callback expects a `Watcher`.
            unsafe {
                ffi::FSEventStreamCreate(
                    ptr::null(),
                    receive_changes,
                    context,
                    paths.0,
                    since,
                    latency.as_secs_f64(),
                    ffi::CREATE_FILE_EVENTS | ffi::CREATE_WATCH_ROOT | ffi::CREATE_FULL_HISTORY,
                )
            }
        },
    )
    .map(FolderWatch)
}

extern "C" fn receive_changes(
    _stream: *const c_void,
    info: *mut c_void,
    event_count: usize,
    event_paths: *mut c_void,
    event_flags: *const u32,
    event_ids: *const u64,
) {
    if info.is_null() || event_count == 0 {
        return;
    }
    // SAFETY: the stream holds a reference to the watcher while its callback
    // runs.
    let watcher = unsafe { &*info.cast_const().cast::<Watcher>() };
    let paths = event_paths.cast_const().cast::<*const c_char>();
    let events = watcher.folder.events((0..event_count).map(|index| {
        // SAFETY: without `UseCFTypes`, FSEvents passes three arrays of
        // `event_count` elements, valid during the callback, and each path is
        // NUL-terminated.
        unsafe {
            (
                CStr::from_ptr(*paths.add(index)).to_string_lossy().into_owned(),
                *event_flags.add(index),
                *event_ids.add(index),
            )
        }
    }));
    if !events.is_empty() {
        (watcher.listener)(events);
    }
}
