//! Files that processes have open for writing (Swift
//! `UnloggedFileChanges.filesOpenForWriting`). The change log mentions a write
//! only once the file is closed.

use std::collections::HashSet;
use std::ffi::{CStr, c_int, c_void};
use std::mem::{MaybeUninit, size_of};

use radix_core::Cancelled;

/// `PROC_PIDFDVNODEPATHINFO` from `<sys/proc_info.h>`.
const VNODE_PATH_INFO: c_int = 2;
/// `FWRITE` from `<sys/fcntl.h>`.
const OPEN_FOR_WRITING: u32 = 2;

/// `proc_fileinfo` from `<sys/proc_info.h>`.
#[repr(C)]
struct FileInfo {
    open_flags: u32,
    status: u32,
    offset: libc::off_t,
    kind: i32,
    guard_flags: u32,
}

/// `vnode_fdinfowithpath` from `<sys/proc_info.h>`.
#[repr(C)]
struct VnodeInfo {
    file: FileInfo,
    vnode: libc::vnode_info_path,
}

/// Regular files that processes of this user have open for writing. Processes
/// of other users don't reveal theirs.
///
/// # Errors
/// [`Cancelled`] when `check` does.
pub fn files_open_for_writing(
    check: &dyn Fn() -> Result<(), Cancelled>,
) -> Result<HashSet<String>, Cancelled> {
    let mut paths = HashSet::new();
    for process in processes() {
        check()?;
        for descriptor in descriptors(process) {
            check()?;
            if c_int::try_from(descriptor.proc_fdtype) == Ok(libc::PROX_FDTYPE_VNODE) {
                paths.extend(written_file(process, descriptor.proc_fd));
            }
        }
    }
    Ok(paths)
}

/// The size of `count` values, for functions that take an `int`.
fn byte_count<T>(count: usize) -> c_int {
    c_int::try_from(count * size_of::<T>()).unwrap_or(c_int::MAX)
}

fn processes() -> Vec<libc::pid_t> {
    // SAFETY: without a buffer, it only returns how many processes there are.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    // Leave room for those that start in the meantime.
    let mut processes = vec![0; usize::try_from(count).unwrap_or(0) + 256];
    let size = byte_count::<libc::pid_t>(processes.len());
    // SAFETY: the buffer has room for `size` bytes.
    let count = unsafe { libc::proc_listallpids(processes.as_mut_ptr().cast(), size) };
    processes.truncate(usize::try_from(count).unwrap_or(0));
    processes
}

fn descriptors(process: libc::pid_t) -> Vec<libc::proc_fdinfo> {
    let list = |buffer: *mut c_void, size: c_int| {
        // SAFETY: `buffer` is null with a size of 0, or has room for `size` bytes.
        let filled = unsafe { libc::proc_pidinfo(process, libc::PROC_PIDLISTFDS, 0, buffer, size) };
        usize::try_from(filled).unwrap_or(0) / size_of::<libc::proc_fdinfo>()
    };
    let count = list(std::ptr::null_mut(), 0);
    if count == 0 {
        return Vec::new();
    }
    let mut descriptors: Vec<libc::proc_fdinfo> = Vec::with_capacity(count + 32);
    let filled = list(
        descriptors.as_mut_ptr().cast(),
        byte_count::<libc::proc_fdinfo>(descriptors.capacity()),
    );
    // SAFETY: the call filled this many, which is within the capacity.
    unsafe { descriptors.set_len(filled.min(descriptors.capacity())) };
    descriptors
}

fn written_file(process: libc::pid_t, descriptor: i32) -> Option<String> {
    let mut info = MaybeUninit::<VnodeInfo>::uninit();
    let size = byte_count::<VnodeInfo>(1);
    // SAFETY: there is room for `size` bytes.
    let filled = unsafe {
        libc::proc_pidfdinfo(
            process,
            descriptor,
            VNODE_PATH_INFO,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if filled != size {
        return None;
    }
    // SAFETY: the call filled the whole struct, which any bytes are valid for.
    let info = unsafe { info.assume_init() };
    let is_regular = info.vnode.vip_vi.vi_stat.vst_mode & libc::S_IFMT == libc::S_IFREG;
    if info.file.open_flags & OPEN_FOR_WRITING == 0 || !is_regular {
        return None;
    }
    let path = info.vnode.vip_path.as_flattened();
    // SAFETY: the kernel NUL-terminates the path, and `info` outlives the borrow.
    let path = unsafe { CStr::from_ptr(path.as_ptr()) };
    Some(path.to_string_lossy().into_owned())
}
