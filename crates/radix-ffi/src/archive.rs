//! Saving, opening and previewing scans (`.radixscan`). Like
//! [`crate::radix_engine_scan`], these block and report through events.

use std::ffi::c_void;
use std::path::Path;

use radix_archive::{ScanArchiveError, ScanArchiveExportOptions, ScanArchiveProgress, ScanArchiveService};
use radix_core::record::{ScanWarning, Timestamp};
use radix_core::snapshot::{ScanArchivePathMode, ScanSnapshot, SnapshotSpec};
use radix_core::store::FileTreeStore;

use crate::handle::{self, Tree};
use crate::message::{
    ArchiveContents, ArchiveExport, ArchivePath, ArchivePreview, ArchiveProgress, Failure, Warning,
};
use crate::{Cancellation, EventCallback, EventKind, Events, check, flag, guarded, json, parse, send_tree};

/// Saves the scan that the JSON [`ArchiveExport`] in `request` describes. Ends
/// with an [`EventKind::ArchivePath`].
///
/// # Safety
/// `tree` is live for the call, `request` points at `length` readable bytes,
/// `cancellation` is null or live for the call, and `event` accepts `context`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn radix_archive_export(
    tree: *const Tree,
    request: *const u8,
    length: usize,
    cancellation: *const Cancellation,
    context: *mut c_void,
    event: EventCallback,
) -> i32 {
    // SAFETY: null, live or readable, as the caller promises.
    let (tree, request, cancelled) = unsafe { (&*tree, handle::bytes(request, length), flag(cancellation)) };
    guarded(context, event, |send| {
        export(tree.store(), parse(request)?, check(&cancelled), send)
    })
}

/// Opens the scan at the JSON [`ArchivePath`] in `request`. Ends with an
/// [`EventKind::ArchiveManifest`], the tree and an
/// [`EventKind::ArchiveContents`].
///
/// # Safety
/// `request` points at `length` readable bytes, `cancellation` is null or
/// live for the call, and `event` accepts `context`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn radix_archive_import(
    request: *const u8,
    length: usize,
    cancellation: *const Cancellation,
    context: *mut c_void,
    event: EventCallback,
) -> i32 {
    // SAFETY: null, live or readable, as the caller promises.
    let (request, cancelled) = unsafe { (handle::bytes(request, length), flag(cancellation)) };
    guarded(context, event, |send| {
        let ArchivePath { path } = parse(request)?;
        let mut progress = |progress: &ScanArchiveProgress| report(progress, send);
        let result = ScanArchiveService::new()
            .import_snapshot(Path::new(&path), Some(&mut progress), check(&cancelled))
            .map_err(failure)?;
        send(EventKind::ArchiveManifest, &result.manifest.encoded());
        let warnings = result.snapshot.scan_warnings.iter().map(Warning::from).collect();
        send_tree(result.snapshot.tree_store, send);
        send(EventKind::ArchiveContents, &json(&ArchiveContents { warnings }));
        Ok(())
    })
}

/// Describes the scan at the JSON [`ArchivePath`] in `request` without its
/// tree: an [`EventKind::ArchiveManifest`] and an
/// [`EventKind::ArchivePreview`].
///
/// # Safety
/// As [`radix_archive_import`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn radix_archive_preview(
    request: *const u8,
    length: usize,
    cancellation: *const Cancellation,
    context: *mut c_void,
    event: EventCallback,
) -> i32 {
    // SAFETY: null, live or readable, as the caller promises.
    let (request, cancelled) = unsafe { (handle::bytes(request, length), flag(cancellation)) };
    guarded(context, event, |send| {
        let ArchivePath { path } = parse(request)?;
        let preview = ScanArchiveService::new()
            .preview_snapshot(Path::new(&path), check(&cancelled))
            .map_err(failure)?;
        send(EventKind::ArchiveManifest, &preview.manifest.encoded());
        let preview = ArchivePreview {
            archive_size: preview.archive_size,
            total_allocated_size: preview.total_allocated_size,
            total_logical_size: preview.total_logical_size,
            file_count: preview.file_count,
            directory_count: preview.directory_count,
            accessible_item_count: preview.accessible_item_count,
            inaccessible_item_count: preview.inaccessible_item_count,
        };
        send(EventKind::ArchivePreview, &json(&preview));
        Ok(())
    })
}

fn export(
    tree: &FileTreeStore,
    request: ArchiveExport,
    check: impl FnMut() -> Result<(), radix_core::Cancelled>,
    send: Events<'_>,
) -> Result<(), Failure> {
    let id = u128::from_str_radix(&request.id.replace('-', ""), 16).map_err(|_| Failure::Internal {
        message: format!("unreadable scan ID {}", request.id),
    })?;
    let snapshot = ScanSnapshot::new(SnapshotSpec {
        id: Some(id),
        scan_options: request.options.map(Into::into),
        volume_capacity: request.volume_capacity.map(Into::into),
        ..SnapshotSpec::new(
            request.target.into(),
            tree.clone(),
            Timestamp::from_reference_seconds(request.started_at),
            request.finished_at.map(Timestamp::from_reference_seconds),
            request.warnings.into_iter().map(ScanWarning::from).collect(),
            request.is_complete,
        )
    });
    let options = ScanArchiveExportOptions {
        path_mode: ScanArchivePathMode::Absolute,
        app_version: request.app_version,
        format_version: radix_archive::CURRENT_FORMAT_VERSION,
        keep_both: request.keep_both,
    };
    let mut progress = |progress: &ScanArchiveProgress| report(progress, send);
    let result = ScanArchiveService::new()
        .export(
            &snapshot,
            Path::new(&request.path),
            &options,
            Some(&mut progress),
            check,
        )
        .map_err(failure)?;
    let path = result.archive_path.to_string_lossy().into_owned();
    send(EventKind::ArchivePath, &json(&ArchivePath { path }));
    Ok(())
}

fn report(progress: &ScanArchiveProgress, send: Events<'_>) {
    let progress = ArchiveProgress {
        phase: progress.phase.raw_value(),
        completed: progress.completed_unit_count,
        total: progress.total_unit_count,
    };
    send(EventKind::ArchiveProgress, &json(&progress));
}

fn failure(error: ScanArchiveError) -> Failure {
    let (case, detail) = match error {
        ScanArchiveError::Cancelled => return Failure::Cancelled,
        ScanArchiveError::IncompleteSnapshot => ("incompleteSnapshot", String::new()),
        ScanArchiveError::InvalidArchivePackage(detail) => ("invalidArchivePackage", detail),
        ScanArchiveError::UnsupportedFormat(format) => ("unsupportedFormat", format),
        ScanArchiveError::UnsupportedVersion(version) => ("unsupportedVersion", version.to_string()),
        ScanArchiveError::Manifest(detail) => ("manifest", detail),
        ScanArchiveError::Nodes(detail) => ("nodes", detail),
        ScanArchiveError::Topology(detail) => ("topology", detail),
        ScanArchiveError::Integrity(detail) => ("integrity", detail),
        ScanArchiveError::Stats(detail) => ("stats", detail),
        error @ (ScanArchiveError::Io { .. }
        | ScanArchiveError::SectionStream(_)
        | ScanArchiveError::Encoding(_)) => {
            return Failure::Internal {
                message: error.to_string(),
            };
        }
    };
    Failure::Archive { case, detail }
}
