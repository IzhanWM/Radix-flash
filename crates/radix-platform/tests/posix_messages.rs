//! Checks the scan warnings' POSIX messages against Darwin on a Mac.
//!
//! Swift's scanner throws `NSError(domain: NSPOSIXErrorDomain, code:,
//! userInfo: [NSURLErrorKey: url])` and shows its `localizedDescription`.
//! `radix_scan::warnings::posix_error_message` must give the same text for
//! every Darwin error code, and `darwin_strerror` must equal `strerror`.
#![cfg(target_os = "macos")]

use std::ffi::CStr;

use objc2::rc::autoreleasepool;
use objc2::runtime::AnyObject;
use objc2_foundation::{NSDictionary, NSError, NSPOSIXErrorDomain, NSString, NSURL, NSURLErrorKey};
use radix_scan::warnings::{darwin_strerror, posix_error_message};

/// Darwin's last error code (`ELAST` in `sys/errno.h`).
const DARWIN_LAST_ERROR: i32 = 106;

fn strerror(code: i32) -> String {
    let mut buffer = [0 as libc::c_char; 256];
    // SAFETY: `buffer` is writable for its whole length, and `strerror_r`
    // NUL-terminates what it writes there (unknown codes included).
    unsafe {
        libc::strerror_r(code, buffer.as_mut_ptr(), buffer.len());
        CStr::from_ptr(buffer.as_ptr())
    }
    .to_string_lossy()
    .into_owned()
}

fn foundation_description(code: i32) -> String {
    autoreleasepool(|_| {
        let url = NSURL::fileURLWithPath(&NSString::from_str("/tmp/radix-posix-message"));
        let value: &AnyObject = &url;
        // SAFETY: `NSURLErrorKey` and `NSPOSIXErrorDomain` are Foundation
        // constants; the user-info dictionary maps a key to an `NSURL`, the
        // type `NSURLErrorKey` expects.
        let error = unsafe {
            let info = NSDictionary::from_slices(&[NSURLErrorKey], &[value]);
            NSError::errorWithDomain_code_userInfo(NSPOSIXErrorDomain, code as isize, Some(&info))
        };
        error.localizedDescription().to_string()
    })
}

#[test]
fn posix_messages_match_strerror() {
    let mismatches: Vec<String> = (1..=DARWIN_LAST_ERROR)
        .filter_map(|code| {
            let (ours, darwin) = (darwin_strerror(code), strerror(code));
            (ours != darwin).then(|| format!("{code}: ours {ours:?}, strerror {darwin:?}"))
        })
        .collect();
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[test]
fn posix_messages_match_foundation() {
    eprintln!(
        "EACCES through Foundation: {:?}",
        foundation_description(libc::EACCES)
    );
    let mismatches: Vec<String> = (1..=DARWIN_LAST_ERROR)
        .filter_map(|code| {
            let (ours, foundation) = (posix_error_message(code), foundation_description(code));
            (ours != foundation).then(|| format!("{code}: ours {ours:?}, Foundation {foundation:?}"))
        })
        .collect();
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}
