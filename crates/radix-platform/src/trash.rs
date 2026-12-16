//! Moving items to the Trash: Foundation's `trashItemAtURL` on macOS (the
//! Finder's Trash, with "Put Back"), the freedesktop.org Trash elsewhere.

use std::io;

/// Moves `path` to the Trash; returns where it went, when known.
///
/// # Errors
/// The item is missing, protected by the file system, or (outside macOS) on
/// a different volume from the home Trash.
pub fn move_to_trash(path: &str) -> io::Result<Option<String>> {
    platform::move_to_trash(path)
}

#[cfg(target_os = "macos")]
mod platform {
    use std::io;

    use objc2::rc::{Retained, autoreleasepool};
    use objc2_foundation::{NSFileManager, NSString, NSURL};

    pub(super) fn move_to_trash(path: &str) -> io::Result<Option<String>> {
        autoreleasepool(|_| {
            let url = NSURL::fileURLWithPath(&NSString::from_str(path));
            let mut resulting: Option<Retained<NSURL>> = None;
            NSFileManager::defaultManager()
                .trashItemAtURL_resultingItemURL_error(&url, Some(&mut resulting))
                .map_err(|error| io::Error::other(error.localizedDescription().to_string()))?;
            Ok(resulting.and_then(|url| url.path()).map(|path| path.to_string()))
        })
    }
}

#[cfg(not(target_os = "macos"))]
mod platform {
    use std::fs;
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};
    use std::time::{SystemTime, UNIX_EPOCH};

    /// The home Trash (`$XDG_DATA_HOME/Trash`, by default
    /// `~/.local/share/Trash`).
    fn home_trash() -> io::Result<PathBuf> {
        let data_home = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::home_dir().map(|home| home.join(".local/share")))
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no home folder for the Trash"))?;
        Ok(data_home.join("Trash"))
    }

    /// Percent-encodes a path for `.trashinfo` (RFC 2396, `/` kept).
    fn encoded(path: &Path) -> String {
        let mut text = String::new();
        for &byte in path.as_os_str().as_bytes() {
            if byte.is_ascii_alphanumeric() || b"/-_.~".contains(&byte) {
                text.push(char::from(byte));
            } else {
                text.push_str(&format!("%{byte:02X}"));
            }
        }
        text
    }

    /// `YYYY-MM-DDThh:mm:ss` in UTC.
    fn deletion_date() -> String {
        let seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| i64::try_from(elapsed.as_secs()).unwrap_or(0));
        let (days, time) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
        // Howard Hinnant's civil_from_days.
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let day_of_era = z.rem_euclid(146_097);
        let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
        let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
        let month_index = (5 * day_of_year + 2) / 153;
        let day = day_of_year - (153 * month_index + 2) / 5 + 1;
        let month = if month_index < 10 {
            month_index + 3
        } else {
            month_index - 9
        };
        let year = year_of_era + era * 400 + i64::from(month <= 2);
        format!(
            "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}",
            time / 3600,
            time % 3600 / 60,
            time % 60
        )
    }

    pub(super) fn move_to_trash(path: &str) -> io::Result<Option<String>> {
        move_into_trash(path, &home_trash()?)
    }

    /// Moves `path` into the freedesktop.org Trash at `trash`.
    pub(super) fn move_into_trash(path: &str, trash: &Path) -> io::Result<Option<String>> {
        let source = Path::new(path);
        let metadata = fs::symlink_metadata(source)?;
        let (files, info) = (trash.join("files"), trash.join("info"));
        fs::create_dir_all(&files)?;
        fs::create_dir_all(&info)?;
        if fs::metadata(&files)?.dev() != metadata.dev() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Items on this volume can't be moved to the Trash.",
            ));
        }
        let name = source
            .file_name()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no file name"))?
            .to_string_lossy()
            .into_owned();
        // Reserve a unique name by creating its .trashinfo exclusively.
        for attempt in 1u32.. {
            let candidate = if attempt == 1 {
                name.clone()
            } else {
                format!("{name}.{attempt}")
            };
            let info_path = info.join(format!("{candidate}.trashinfo"));
            let created = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&info_path);
            let mut file = match created {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            };
            if files.join(&candidate).symlink_metadata().is_ok() {
                drop(file);
                let _ = fs::remove_file(&info_path);
                continue;
            }
            let absolute = fs::canonicalize(source.parent().unwrap_or(Path::new("/")))?.join(&name);
            io::Write::write_all(
                &mut file,
                format!(
                    "[Trash Info]\nPath={}\nDeletionDate={}\n",
                    encoded(&absolute),
                    deletion_date()
                )
                .as_bytes(),
            )?;
            let destination = files.join(&candidate);
            if let Err(error) = fs::rename(source, &destination) {
                let _ = fs::remove_file(&info_path);
                return Err(error);
            }
            return Ok(Some(destination.to_string_lossy().into_owned()));
        }
        unreachable!("attempt numbers are unbounded")
    }
}

#[cfg(all(test, not(target_os = "macos")))]
mod tests {
    use super::platform::move_into_trash;

    #[test]
    fn moves_items_into_the_freedesktop_trash_with_unique_names() {
        let root = std::env::temp_dir().join(format!(
            "radix-trash-test-{}-{}",
            std::process::id(),
            radix_core::snapshot::new_snapshot_id()
        ));
        let data_home = root.join("data");
        let trash = data_home.join("Trash");
        let move_to_trash = |path: &std::path::Path| move_into_trash(path.to_str().unwrap(), &trash);
        let items = root.join("items");
        std::fs::create_dir_all(items.join("folder")).unwrap();
        std::fs::write(items.join("folder/inner.txt"), b"x").unwrap();
        std::fs::write(items.join("my file.txt"), b"one").unwrap();

        let first = move_to_trash(&items.join("my file.txt")).unwrap().unwrap();
        std::fs::write(items.join("my file.txt"), b"two").unwrap();
        let second = move_to_trash(&items.join("my file.txt")).unwrap().unwrap();
        let folder = move_to_trash(&items.join("folder")).unwrap().unwrap();

        assert!(first.ends_with("Trash/files/my file.txt"), "{first}");
        assert!(second.ends_with("Trash/files/my file.txt.2"), "{second}");
        assert_eq!(std::fs::read(&second).unwrap(), b"two");
        assert!(std::path::Path::new(&folder).join("inner.txt").exists());
        assert!(!items.join("my file.txt").exists() && !items.join("folder").exists());
        let info = std::fs::read_to_string(data_home.join("Trash/info/my file.txt.trashinfo")).unwrap();
        assert!(info.starts_with("[Trash Info]\nPath=/"), "{info}");
        assert!(info.contains("my%20file.txt\n"), "{info}");
        assert!(info.contains("DeletionDate=20"), "{info}");
        assert!(move_to_trash(&items.join("missing")).is_err());
        let _ = std::fs::remove_dir_all(root);
    }
}
