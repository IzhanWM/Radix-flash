//! Foundation lookups (macOS only). Each function returns `None` where Swift
//! would get `nil` or a thrown error from `URL.resourceValues(forKeys:)`.

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::AnyObject;
use objc2_foundation::{
    NSData, NSDate, NSNumber, NSProcessInfo, NSProcessInfoThermalState, NSString, NSURL,
    NSURLCreationDateKey, NSURLFileResourceIdentifierKey, NSURLIsPackageKey, NSURLResourceKey,
    NSURLVolumeAvailableCapacityForImportantUsageKey, NSURLVolumeURLKey,
};
use radix_core::record::{FileIdentity, Timestamp};
use radix_core::snapshot::ScanTarget;
use radix_scan::policy::ThermalState;

fn file_url(path: &str) -> Retained<NSURL> {
    NSURL::fileURLWithPath(&NSString::from_str(path))
}

/// One resource value of `path`, or `None` when Foundation reports none or fails.
fn resource_value(url: &NSURL, key: &NSURLResourceKey) -> Option<Retained<AnyObject>> {
    let mut value = None;
    // SAFETY: `value` is a valid out-slot for an object of any class; every
    // caller downcasts it before use, so no type is assumed here.
    let result = unsafe { url.getResourceValue_forKey_error(&mut value, key) };
    result.ok().and(value)
}

fn number(url: &NSURL, key: &NSURLResourceKey) -> Option<Retained<NSNumber>> {
    resource_value(url, key)?.downcast::<NSNumber>().ok()
}

/// `URL.resourceValues(forKeys: [.isPackageKey]).isPackage`.
pub(crate) fn is_package(path: &str) -> Option<bool> {
    autoreleasepool(|_| {
        // SAFETY: Foundation exports this key as an immutable global string.
        let key = unsafe { NSURLIsPackageKey };
        number(&file_url(path), key).map(|value| value.boolValue())
    })
}

/// The resource identifier (as archived data) with the creation date, as
/// Swift's `FileIdentity(resourceIdentifier:birthTime:)`.
pub(crate) fn resource_identity(path: &str) -> Option<FileIdentity> {
    autoreleasepool(|_| {
        let url = file_url(path);
        // SAFETY: Foundation exports these keys as immutable global strings.
        let (identifier_key, creation_key) =
            unsafe { (NSURLFileResourceIdentifierKey, NSURLCreationDateKey) };
        let data = resource_value(&url, identifier_key)?.downcast::<NSData>().ok()?;
        let birth_time = resource_value(&url, creation_key)
            .and_then(|value| value.downcast::<NSDate>().ok())
            .map(|date| Timestamp::from_reference_seconds(date.timeIntervalSinceReferenceDate()));
        Some(FileIdentity::ResourceIdentifier {
            data: data.to_vec(),
            scan_device: None,
            birth_time,
        })
    })
}

/// `volumeAvailableCapacityForImportantUsage` of the volume holding `path`.
pub(crate) fn important_usage_capacity(path: &str) -> Option<i64> {
    autoreleasepool(|_| {
        // SAFETY: Foundation exports this key as an immutable global string.
        let key = unsafe { NSURLVolumeAvailableCapacityForImportantUsageKey };
        number(&file_url(path), key).map(|value| value.longLongValue())
    })
}

/// `URL.resourceValues(forKeys: [.volumeURLKey]).volume?.standardizedFileURL.path`.
pub(crate) fn volume_root(path: &str) -> Option<String> {
    autoreleasepool(|_| {
        // SAFETY: Foundation exports this key as an immutable global string.
        let key = unsafe { NSURLVolumeURLKey };
        let volume = resource_value(&file_url(path), key)?.downcast::<NSURL>().ok()?;
        let volume_path = volume.path()?.to_string();
        Some(ScanTarget::normalized_path(&volume_path))
    })
}

/// `ProcessInfo.isLowPowerModeEnabled` and `ProcessInfo.thermalState`.
pub(crate) fn process_conditions() -> (bool, ThermalState) {
    autoreleasepool(|_| {
        let info = NSProcessInfo::processInfo();
        let thermal = match info.thermalState() {
            NSProcessInfoThermalState::Fair => ThermalState::Fair,
            NSProcessInfoThermalState::Serious => ThermalState::Serious,
            NSProcessInfoThermalState::Critical => ThermalState::Critical,
            _ => ThermalState::Nominal,
        };
        (info.isLowPowerModeEnabled(), thermal)
    })
}
