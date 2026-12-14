//! Port of `ScanWarningFactory.swift`.
//!
//! The scanner's errors are POSIX codes. Swift wraps them in `NSError`s of
//! `NSPOSIXErrorDomain` (with only `NSURLErrorKey` in the user info), whose
//! `localizedDescription` is "The operation couldn’t be completed. " and then
//! the Darwin `strerror` text. Warnings use that English text for every
//! code, whatever the host. Codes that Darwin does not define use the host's
//! message after the same prefix. A macOS test in `radix-platform` checks
//! both halves against Foundation and `strerror_r` for every Darwin code.

use std::io;

use radix_core::record::{ScanWarning, WarningCategory};

/// Darwin's `strerror` text for the codes file-system calls return.
///
/// Keyed by the host's constants, so a Linux `ESTALE` (116) still gets the
/// Darwin message. Where two names share a host value (for example `ENOTSUP`
/// and `EOPNOTSUPP` on Linux), the first entry wins.
const DARWIN_MESSAGES: &[(i32, &str)] = &[
    (libc::EPERM, "Operation not permitted"),
    (libc::ENOENT, "No such file or directory"),
    (libc::ESRCH, "No such process"),
    (libc::EINTR, "Interrupted system call"),
    (libc::EIO, "Input/output error"),
    (libc::ENXIO, "Device not configured"),
    (libc::E2BIG, "Argument list too long"),
    (libc::ENOEXEC, "Exec format error"),
    (libc::EBADF, "Bad file descriptor"),
    (libc::ECHILD, "No child processes"),
    (libc::EDEADLK, "Resource deadlock avoided"),
    (libc::ENOMEM, "Cannot allocate memory"),
    (libc::EACCES, "Permission denied"),
    (libc::EFAULT, "Bad address"),
    (libc::ENOTBLK, "Block device required"),
    (libc::EBUSY, "Resource busy"),
    (libc::EEXIST, "File exists"),
    (libc::EXDEV, "Cross-device link"),
    (libc::ENODEV, "Operation not supported by device"),
    (libc::ENOTDIR, "Not a directory"),
    (libc::EISDIR, "Is a directory"),
    (libc::EINVAL, "Invalid argument"),
    (libc::ENFILE, "Too many open files in system"),
    (libc::EMFILE, "Too many open files"),
    (libc::ENOTTY, "Inappropriate ioctl for device"),
    (libc::ETXTBSY, "Text file busy"),
    (libc::EFBIG, "File too large"),
    (libc::ENOSPC, "No space left on device"),
    (libc::ESPIPE, "Illegal seek"),
    (libc::EROFS, "Read-only file system"),
    (libc::EMLINK, "Too many links"),
    (libc::EPIPE, "Broken pipe"),
    (libc::EDOM, "Numerical argument out of domain"),
    (libc::ERANGE, "Result too large"),
    (libc::EAGAIN, "Resource temporarily unavailable"),
    (libc::EINPROGRESS, "Operation now in progress"),
    (libc::EALREADY, "Operation already in progress"),
    (libc::ENOTSOCK, "Socket operation on non-socket"),
    (libc::ENOTSUP, "Operation not supported"),
    (libc::ENETDOWN, "Network is down"),
    (libc::ENETUNREACH, "Network is unreachable"),
    (libc::ECONNABORTED, "Software caused connection abort"),
    (libc::ECONNRESET, "Connection reset by peer"),
    (libc::ENOBUFS, "No buffer space available"),
    (libc::ENOTCONN, "Socket is not connected"),
    (libc::ETIMEDOUT, "Operation timed out"),
    (libc::ECONNREFUSED, "Connection refused"),
    (libc::ELOOP, "Too many levels of symbolic links"),
    (libc::ENAMETOOLONG, "File name too long"),
    (libc::EHOSTDOWN, "Host is down"),
    (libc::EHOSTUNREACH, "No route to host"),
    (libc::ENOTEMPTY, "Directory not empty"),
    (libc::EUSERS, "Too many users"),
    (libc::EDQUOT, "Disc quota exceeded"),
    (libc::ESTALE, "Stale NFS file handle"),
    (libc::EREMOTE, "Too many levels of remote in path"),
    (libc::ENOLCK, "No locks available"),
    (libc::ENOSYS, "Function not implemented"),
    (libc::EOVERFLOW, "Value too large to be stored in data type"),
    (libc::ECANCELED, "Operation canceled"),
    (libc::EIDRM, "Identifier removed"),
    (libc::ENOMSG, "No message of desired type"),
    (libc::EILSEQ, "Illegal byte sequence"),
    (libc::EBADMSG, "Bad message"),
    (libc::ENODATA, "No message available on STREAM"),
    (libc::EPROTO, "Protocol error"),
    (libc::EOPNOTSUPP, "Operation not supported on socket"),
];

/// What Foundation puts before the `strerror` text in an
/// `NSPOSIXErrorDomain` error's `localizedDescription` (U+2019 apostrophe).
pub const FOUNDATION_POSIX_PREFIX: &str = "The operation couldn\u{2019}t be completed. ";

/// Darwin's `strerror` text for a POSIX error code, on any host.
#[must_use]
pub fn darwin_strerror(code: i32) -> String {
    DARWIN_MESSAGES
        .iter()
        .find(|(known, _)| *known == code)
        .map_or_else(
            || {
                // Not a Darwin code; describe it as the host does, without
                // std's " (os error N)" suffix.
                let text = io::Error::from_raw_os_error(code).to_string();
                match text.rfind(" (os error ") {
                    Some(index) => text[..index].to_owned(),
                    None => text,
                }
            },
            |(_, message)| (*message).to_owned(),
        )
}

/// The English message Swift shows for a POSIX error code: Foundation's
/// `localizedDescription` of the scanner's `NSPOSIXErrorDomain` error.
#[must_use]
pub fn posix_error_message(code: i32) -> String {
    format!("{FOUNDATION_POSIX_PREFIX}{}", darwin_strerror(code))
}

/// Swift `makeWarning(for:error:)`: permission errors (`EACCES`, `EPERM`)
/// are `permissionDenied`, everything else is `fileSystem`.
#[must_use]
pub fn make_warning(path: &str, error: &io::Error) -> ScanWarning {
    match error.raw_os_error() {
        Some(code) => make_errno_warning(path, code),
        None => ScanWarning::new(path, error.to_string(), WarningCategory::FileSystem),
    }
}

/// [`make_warning`] for a bare POSIX code (per-entry enumeration errors).
#[must_use]
pub fn make_errno_warning(path: &str, code: i32) -> ScanWarning {
    let category = if code == libc::EACCES || code == libc::EPERM {
        WarningCategory::PermissionDenied
    } else {
        WarningCategory::FileSystem
    };
    ScanWarning::new(path, posix_error_message(code), category)
}

/// Swift `makeDuplicateNodeWarning(for:)`.
#[must_use]
pub fn make_duplicate_node_warning(path: &str) -> ScanWarning {
    ScanWarning::new(
        path,
        "A duplicate filesystem path was collapsed in the scan results.",
        WarningCategory::FileSystem,
    )
}

/// Swift `makeAllocationOverlapWarning(for:overlappingBytes:)`; it does not
/// affect coverage.
#[must_use]
pub fn make_allocation_overlap_warning(path: &str, overlapping_bytes: i64) -> ScanWarning {
    let mut warning = ScanWarning::new(
        path,
        format!(
            "File allocations overlap by {overlapping_bytes} bytes; APFS clones or files changed \
             during the scan may share physical storage."
        ),
        WarningCategory::FileSystem,
    );
    warning.affects_coverage = false;
    warning
}

/// Swift `diagnosticErrorDescription(_:)`: `domain:code`.
#[must_use]
pub fn diagnostic_error_description(error: &io::Error) -> String {
    match error.raw_os_error() {
        Some(code) => format!("NSPOSIXErrorDomain:{code}"),
        None => format!("{:?}", error.kind()),
    }
}
