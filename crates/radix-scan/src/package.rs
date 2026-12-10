//! Port of `PackageClassifier.swift`.
//!
//! Avoids Foundation package lookups where the Finder bundle bit or the
//! file name settles the answer. Without the bundle bit, only a file-name
//! extension can make a directory a package, so extensionless names never
//! need Foundation. Foundation's answer for an extension still depends on
//! each directory (`Contents/PkgInfo`, sandbox containers), so it is never
//! cached per extension.

use std::fmt;
use std::sync::Arc;

use radix_fs::FileSystem;

use crate::{child_path, last_path_component};

/// Where a classification came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ClassificationSource {
    /// The name ruled it out without Foundation.
    FastNegative,
    /// The Finder bundle bit was set.
    FinderInfo,
    /// The Foundation provider decided.
    Foundation,
}

/// A package decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Classification {
    pub is_package: bool,
    pub source: ClassificationSource,
}

/// Foundation's `URLResourceValues.isPackage` for a directory path, `None`
/// when unknown (Swift `FoundationPackageProvider`).
///
/// The default answers `None` ("not a package"); the macOS platform layer
/// supplies `NSURL`'s value through objc2.
pub type FoundationPackageProvider = Arc<dyn Fn(&str) -> Option<bool> + Send + Sync>;

/// Extensions that cannot imply a package on their own. All-digit
/// extensions such as `Versions/3.11` are also known non-packages. A Finder
/// bundle bit always takes precedence, unknown extensions go to Foundation,
/// and `Contents/PkgInfo` makes a directory with any extension a bundle.
const KNOWN_NON_PACKAGE_EXTENSIONS: &[&str] = &[
    "asset",
    "c",
    "cat",
    "cc",
    "cpp",
    "css",
    "csv",
    "dist-info",
    "framework",
    "h",
    "hpp",
    "htm",
    "html",
    "js",
    "json",
    "log",
    "lproj",
    "m",
    "md",
    "mm",
    "plist",
    "py",
    "sh",
    "strings",
    "swift",
    "swiftmodule",
    "text",
    "ts",
    "txt",
    "xml",
    "yaml",
    "yml",
];

/// Swift `PackageClassifier`.
#[derive(Clone)]
pub struct PackageClassifier {
    foundation_package_provider: FoundationPackageProvider,
}

impl fmt::Debug for PackageClassifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PackageClassifier").finish_non_exhaustive()
    }
}

impl Default for PackageClassifier {
    fn default() -> Self {
        Self::new(Arc::new(|_| None))
    }
}

impl PackageClassifier {
    /// A classifier that asks `foundation_package_provider` when needed.
    #[must_use]
    pub fn new(foundation_package_provider: FoundationPackageProvider) -> Self {
        Self {
            foundation_package_provider,
        }
    }

    /// Classifies the directory at `path`. `has_finder_package_flag` is the
    /// Finder bundle bit when the listing could read it.
    ///
    /// The `Contents/PkgInfo` check is an `lstat` through `fs`; a path that
    /// cannot be represented counts as present, as in Swift.
    pub fn classification<F: FileSystem + ?Sized>(
        &self,
        fs: &F,
        path: &str,
        has_finder_package_flag: Option<bool>,
    ) -> Classification {
        match has_finder_package_flag {
            Some(true) => {
                return Classification {
                    is_package: true,
                    source: ClassificationSource::FinderInfo,
                };
            }
            Some(false) => {
                let extension = path_extension(last_path_component(path)).to_lowercase();
                if extension.is_empty()
                    || (is_known_non_package_extension(&extension) && !has_package_info(fs, path))
                {
                    return Classification {
                        is_package: false,
                        source: ClassificationSource::FastNegative,
                    };
                }
            }
            None => {}
        }
        Classification {
            is_package: (self.foundation_package_provider)(path).unwrap_or(false),
            source: ClassificationSource::Foundation,
        }
    }
}

fn is_known_non_package_extension(extension: &str) -> bool {
    KNOWN_NON_PACKAGE_EXTENSIONS.contains(&extension) || extension.bytes().all(|byte| byte.is_ascii_digit())
}

fn has_package_info<F: FileSystem + ?Sized>(fs: &F, path: &str) -> bool {
    let info_path = child_path(path, "Contents/PkgInfo");
    match fs.metadata(&info_path) {
        Ok(_) => true,
        // An unrepresentable path (interior NUL) counts as present, as when
        // Swift cannot build a file-system representation.
        Err(error) => error.raw_os_error() == Some(libc::EINVAL) && info_path.contains('\0'),
    }
}

/// Swift `URL.pathExtension` of a file name: the text after the last `.`,
/// empty when the name has no dot, starts with its only dot, or ends with a dot.
#[must_use]
pub fn path_extension(name: &str) -> &str {
    match name.rfind('.') {
        Some(0) | None => "",
        Some(index) if index + 1 == name.len() => "",
        Some(index) => &name[index + 1..],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_extensions() {
        assert_eq!(path_extension("a.txt"), "txt");
        assert_eq!(path_extension("radix-1.0.dist-info"), "dist-info");
        assert_eq!(path_extension("Extensionless"), "");
        assert_eq!(path_extension(".hidden"), "");
        assert_eq!(path_extension("trailing."), "");
        assert_eq!(path_extension("3.11"), "11");
    }
}
