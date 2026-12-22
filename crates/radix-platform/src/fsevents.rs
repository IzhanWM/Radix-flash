//! The FSEvents history provider (Swift
//! `DarwinFileSystemEventHistoryProvider`): replays what changed below a
//! folder between two checkpoints of its volume's event journal.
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
use radix_core::snapshot::{ScanIncrementalCheckpoint, now};
use radix_scan::incremental::{
    EventHistoryCollector, EventPathProjection, FileSystemEventHistory, FileSystemEventHistoryError,
    FileSystemEventHistoryProvider,
};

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

type HistoryResult<T> = Result<T, FileSystemEventHistoryError>;

/// Reads the FSEvents journal of a target's volume.
#[derive(Clone, Copy, Debug)]
pub struct FsEventHistoryProvider {
    latency: Duration,
    history_timeout: Duration,
}

impl Default for FsEventHistoryProvider {
    /// Swift's defaults: 50 ms latency and a 10 s replay limit.
    fn default() -> Self {
        Self {
            latency: Duration::from_millis(50),
            history_timeout: Duration::from_secs(10),
        }
    }
}

impl FileSystemEventHistoryProvider for FsEventHistoryProvider {
    fn current_checkpoint(&self, target_path: &str) -> HistoryResult<ScanIncrementalCheckpoint> {
        let volume = VolumeContext::for_target(target_path)?;
        // SAFETY: takes no arguments and has no preconditions.
        let event_id = unsafe { ffi::FSEventsGetCurrentEventId() };
        if event_id == 0 {
            return Err(FileSystemEventHistoryError::EventIdUnavailable(
                target_path.to_owned(),
            ));
        }
        Ok(ScanIncrementalCheckpoint::new(&volume.uuid, event_id, now()))
    }

    fn history(
        &self,
        target_path: &str,
        since: &ScanIncrementalCheckpoint,
        through: &ScanIncrementalCheckpoint,
        check: &(dyn Fn() -> Result<(), Cancelled> + Send + Sync),
    ) -> HistoryResult<FileSystemEventHistory> {
        check()?;
        let volume = VolumeContext::for_target(target_path)?;
        if !since.volume_uuid.eq_ignore_ascii_case(&volume.uuid)
            || !through.volume_uuid.eq_ignore_ascii_case(&volume.uuid)
        {
            return Err(FileSystemEventHistoryError::VolumeChanged);
        }
        if through.event_id < since.event_id {
            return Err(FileSystemEventHistoryError::EventIdRolledBack);
        }
        if since.event_id == 0 {
            return Err(FileSystemEventHistoryError::InvalidCheckpointRange);
        }
        if through.event_id == since.event_id {
            return Ok(FileSystemEventHistory {
                since: since.clone(),
                through: through.clone(),
                events: Vec::new(),
            });
        }

        let relative_path = volume.projection.relative_target_path.clone();
        let collector = Arc::new(EventHistoryCollector::new(
            since.clone(),
            through.clone(),
            volume.projection,
        ));
        // Dropping the stream stops it, whichever way the wait ends.
        let _stream = EventStream::start(
            &collector,
            volume.device,
            &relative_path,
            since.event_id,
            self.latency,
        )?;
        collector.wait(self.history_timeout, check)
    }
}

/// The volume a target is on (Swift `VolumeContext`).
struct VolumeContext {
    device: libc::dev_t,
    uuid: String,
    projection: EventPathProjection,
}

impl VolumeContext {
    fn for_target(target_path: &str) -> HistoryResult<Self> {
        let unavailable = || FileSystemEventHistoryError::TargetUnavailable(target_path.to_owned());
        let target = open_directory(target_path).map_err(|error| {
            if error.raw_os_error() == Some(libc::ENOTDIR) {
                FileSystemEventHistoryError::TargetIsNotDirectory(target_path.to_owned())
            } else {
                unavailable()
            }
        })?;
        let device = device_of(&target).map_err(|_| unavailable())?;
        let file_system = file_system_of(&target).map_err(|_| unavailable())?;
        if file_system.f_flags & libc::MNT_LOCAL.cast_unsigned() == 0 {
            return Err(FileSystemEventHistoryError::NonLocalVolume(
                target_path.to_owned(),
            ));
        }

        let physical_target = physical_path(&target).map_err(|_| unavailable())?;
        // SAFETY: the kernel NUL-terminates `f_mntonname`, and
        // `file_system` outlives the borrow.
        let mount_path = unsafe { CStr::from_ptr(file_system.f_mntonname.as_ptr()) };
        let mount = open_directory_c(mount_path).map_err(|_| unavailable())?;
        if device_of(&mount).map_err(|_| unavailable())? != device {
            return Err(unavailable());
        }
        let root_path = physical_path(&mount).map_err(|_| unavailable())?;
        let relative_target_path = if physical_target == root_path {
            String::new()
        } else {
            physical_target
                .strip_prefix(root_path.trim_end_matches('/'))
                .and_then(|rest| rest.strip_prefix('/'))
                .ok_or_else(unavailable)?
                .to_owned()
        };
        let uuid = volume_uuid(device)
            .ok_or_else(|| FileSystemEventHistoryError::VolumeUuidUnavailable(target_path.to_owned()))?;
        Ok(Self {
            device,
            uuid,
            projection: EventPathProjection {
                root_path,
                relative_target_path,
                scan_target_path: target_path.to_owned(),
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

impl CfObject {
    fn new(object: ffi::CFTypeRef) -> Option<Self> {
        (!object.is_null()).then_some(Self(object))
    }

    /// A one-element `CFArray` holding `text` as a `CFString`.
    fn string_array(text: &str) -> Option<Self> {
        let length = isize::try_from(text.len()).ok()?;
        // SAFETY: the bytes are valid UTF-8 for `length`, and are copied.
        let string = Self::new(unsafe {
            ffi::CFStringCreateWithBytes(ptr::null(), text.as_ptr(), length, ffi::UTF8, 0)
        })?;
        // SAFETY: `values` points at one live CFString, which the array
        // retains through the standard callbacks.
        Self::new(unsafe {
            ffi::CFArrayCreate(
                ptr::null(),
                &raw const string.0,
                1,
                &raw const ffi::TYPE_ARRAY_CALLBACKS,
            )
        })
    }
}

impl Drop for CfObject {
    fn drop(&mut self) {
        // SAFETY: this value owns one reference to a non-null object.
        unsafe { ffi::CFRelease(self.0) };
    }
}

/// A running stream and its queue (Swift `FSEventStreamLifetime`). The
/// stream holds its own reference to the collector, so a callback still in
/// flight when the stream stops keeps it alive.
struct EventStream {
    stream: ffi::FSEventStreamRef,
    queue: ffi::DispatchQueue,
}

impl EventStream {
    fn start(
        collector: &Arc<EventHistoryCollector>,
        device: libc::dev_t,
        relative_path: &str,
        since: u64,
        latency: Duration,
    ) -> HistoryResult<Self> {
        let failed = FileSystemEventHistoryError::StreamCreationFailed;
        let Some(paths) = CfObject::string_array(relative_path) else {
            return Err(failed);
        };
        let context = ffi::FSEventStreamContext {
            version: 0,
            info: Arc::as_ptr(collector).cast_mut().cast::<c_void>(),
            retain: Some(retain_collector),
            release: Some(release_collector),
            copy_description: None,
        };
        let flags = ffi::CREATE_FILE_EVENTS
            | ffi::CREATE_WATCH_ROOT
            | ffi::CREATE_NO_DEFER
            | ffi::CREATE_FULL_HISTORY;
        // SAFETY: `context` and `paths` are live for the call, which copies
        // the context and retains both the paths and, through
        // `retain_collector`, the collector.
        let stream = unsafe {
            ffi::FSEventStreamCreateRelativeToDevice(
                ptr::null(),
                receive_events,
                &raw const context,
                device,
                paths.0,
                since,
                latency.as_secs_f64(),
                flags,
            )
        };
        if stream.is_null() {
            return Err(failed);
        }
        let label = c"io.github.izhanwm.radixflash.fsevents.history";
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
            return Err(FileSystemEventHistoryError::StreamStartFailed);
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

extern "C" fn retain_collector(info: *const c_void) -> *const c_void {
    // SAFETY: `info` came from `Arc::as_ptr` of a collector that is alive,
    // because whoever retains it holds a reference.
    unsafe { Arc::increment_strong_count(info.cast::<EventHistoryCollector>()) };
    info
}

extern "C" fn release_collector(info: *const c_void) {
    // SAFETY: balances one `retain_collector`.
    unsafe { Arc::decrement_strong_count(info.cast::<EventHistoryCollector>()) };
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
    let collector = unsafe { &*info.cast_const().cast::<EventHistoryCollector>() };
    let paths = event_paths.cast_const().cast::<*const c_char>();
    collector.receive((0..event_count).map(|index| {
        // SAFETY: without `UseCFTypes` or `UseExtendedData`, FSEvents passes
        // three arrays of `event_count` elements, and each path is a
        // NUL-terminated string. All are valid during the callback.
        unsafe {
            (
                CStr::from_ptr(*paths.add(index)).to_string_lossy(),
                *event_flags.add(index),
                *event_ids.add(index),
            )
        }
    }));
}
