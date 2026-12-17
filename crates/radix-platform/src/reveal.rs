//! Reveal in Finder (Swift `SystemIntegration.reveal`, which asks
//! `NSWorkspace` to select the items). Here `open -R` does the same
//! without linking AppKit; other systems open the parent folder.

use std::io;
use std::path::Path;
use std::process::Command;

/// Shows `paths` in the file manager, selected where the platform can.
///
/// # Errors
/// The file manager could not be started, or reported a failure.
pub fn reveal(paths: &[&str]) -> io::Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let status = platform_command(paths).status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("the file manager exited with {status}")))
    }
}

#[cfg(target_os = "macos")]
fn platform_command(paths: &[&str]) -> Command {
    let mut command = Command::new("/usr/bin/open");
    command.arg("-R").args(paths);
    command
}

#[cfg(not(target_os = "macos"))]
fn platform_command(paths: &[&str]) -> Command {
    // Freedesktop file managers have no portable "select" request, so the
    // first item's folder is opened.
    let folder = Path::new(paths[0]).parent().unwrap_or_else(|| Path::new("/"));
    let mut command = Command::new("xdg-open");
    command.arg(folder);
    command
}

/// Whether `path` names something on disk (Swift `fileExists`).
#[must_use]
pub fn exists(path: &str) -> bool {
    Path::new(path).symlink_metadata().is_ok()
}
