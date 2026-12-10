//! Port of `PackageClassifierTests.swift`. Foundation's package answer is a
//! test provider here; the cases that compare with real Foundation or set
//! the Finder bit through `com.apple.FinderInfo` need macOS.

mod common;

use std::sync::{Arc, Mutex};

use common::TempDir;
use radix_fs::posix::PosixFileSystem;
use radix_fs::{Directory, FileSystem};
use radix_scan::metadata::ScanMetadataLoader;
use radix_scan::package::{ClassificationSource, PackageClassifier};

#[derive(Default)]
struct Counters {
    foundation_paths: Mutex<Vec<String>>,
}

impl Counters {
    fn record(&self, path: &str) {
        self.foundation_paths.lock().unwrap().push(path.to_owned());
    }

    fn count(&self) -> usize {
        self.foundation_paths.lock().unwrap().len()
    }
}

#[test]
fn missing_finder_flag_preserves_foundation_package_decision() {
    let classifier = PackageClassifier::new(Arc::new(|path| Some(path == "/tmp/Ordinary.txt")));
    let classification = classifier.classification(&PosixFileSystem, "/tmp/Ordinary.txt", None);
    assert!(classification.is_package);
    assert_eq!(classification.source, ClassificationSource::Foundation);
}

#[test]
fn finder_bundle_bit_wins_without_foundation() {
    let counters = Arc::new(Counters::default());
    let recorder = Arc::clone(&counters);
    let classifier = PackageClassifier::new(Arc::new(move |path| {
        recorder.record(path);
        Some(false)
    }));
    for name in ["MarkedPackage", "MarkedPackage.txt"] {
        let classification = classifier.classification(&PosixFileSystem, &format!("/tmp/{name}"), Some(true));
        assert!(classification.is_package);
        assert_eq!(classification.source, ClassificationSource::FinderInfo);
    }
    assert_eq!(counters.count(), 0);
}

/// Swift `testBulkEnumerationUsesClassifierOnlyForNeededDirectories`, with
/// listing metadata that carries the Finder flag as the macOS backend does.
#[test]
fn listing_uses_classifier_only_for_needed_directories() {
    let root = TempDir::new("package-listing");
    for name in ["Ordinary.txt", "Sample.app", "Custom.weird", "Extensionless"] {
        std::fs::create_dir(root.join(name)).unwrap();
    }
    let counters = Arc::new(Counters::default());
    let recorder = Arc::clone(&counters);
    let classifier = PackageClassifier::new(Arc::new(move |path| {
        recorder.record(path);
        let name = path.rsplit('/').next().unwrap();
        Some(["Sample.app", "Custom.weird", "Extensionless"].contains(&name))
    }));
    let loader = ScanMetadataLoader::new().with_package_classifier(classifier);
    let fs = PosixFileSystem;
    let mut directory = fs.open_directory(root.str()).unwrap();
    let mut listed = Vec::new();
    while let Some(batch) = directory.read_batch().unwrap() {
        listed.extend(batch.entries);
    }
    let classify = |loads_package_metadata: bool| {
        let mut values: Vec<(String, bool)> = listed
            .iter()
            .map(|entry| {
                let mut metadata = entry.metadata.clone().unwrap();
                metadata.finder_package_flag = Some(false);
                let path = root.join(entry.name.as_str());
                let node =
                    loader.entry_metadata(&fs, &path, entry.name.as_str(), &metadata, loads_package_metadata);
                (entry.name.as_str().to_owned(), node.is_package)
            })
            .collect();
        values.sort();
        values
    };

    assert_eq!(
        classify(true),
        [
            ("Custom.weird".to_owned(), true),
            ("Extensionless".to_owned(), false),
            ("Ordinary.txt".to_owned(), false),
            ("Sample.app".to_owned(), true),
        ]
    );
    assert_eq!(counters.count(), 2);
    assert!(classify(false).iter().all(|(_, is_package)| !is_package));
    assert_eq!(counters.count(), 2);
}

#[test]
fn default_policy_fast_negatives_only_known_content_extensions() {
    let counters = Arc::new(Counters::default());
    let recorder = Arc::clone(&counters);
    let classifier = PackageClassifier::new(Arc::new(move |path| {
        recorder.record(path);
        Some(false)
    }));
    for name in [
        "Ordinary.txt",
        "English.lproj",
        "Python.framework",
        "3.11",
        "Version.2026",
        "radix-1.0.dist-info",
        "Radix.swiftmodule",
    ] {
        let classification =
            classifier.classification(&PosixFileSystem, &format!("/tmp/{name}"), Some(false));
        assert!(!classification.is_package, "{name}");
        assert_eq!(
            classification.source,
            ClassificationSource::FastNegative,
            "{name}"
        );
    }
    assert_eq!(counters.count(), 0);

    for name in ["Unknown.radixunknown", "Release.1a"] {
        let classification =
            classifier.classification(&PosixFileSystem, &format!("/tmp/{name}"), Some(false));
        assert!(!classification.is_package, "{name}");
    }
    assert_eq!(counters.count(), 2);
}

/// Stands in for Foundation: a directory with `Contents/PkgInfo` is a bundle.
fn pkg_info_provider() -> PackageClassifier {
    PackageClassifier::new(Arc::new(|path| {
        Some(
            PosixFileSystem
                .metadata(&format!("{path}/Contents/PkgInfo"))
                .is_ok(),
        )
    }))
}

fn make_bundle(root: &TempDir, name: &str) -> String {
    let path = root.join(name);
    std::fs::create_dir_all(format!("{path}/Contents")).unwrap();
    std::fs::write(format!("{path}/Contents/PkgInfo"), b"BNDL????").unwrap();
    path
}

#[test]
fn package_decisions_do_not_depend_on_classification_order() {
    let root = TempDir::new("package-order");
    let bundle = make_bundle(&root, "Bundle.component");
    let folder = root.join("Folder.component");
    std::fs::create_dir(&folder).unwrap();

    for order in [[&bundle, &folder], [&folder, &bundle]] {
        let classifier = pkg_info_provider();
        let mut decisions: Vec<(String, bool)> = order
            .iter()
            .map(|path| {
                let name = path.rsplit('/').next().unwrap().to_owned();
                (
                    name,
                    classifier
                        .classification(&PosixFileSystem, path, Some(false))
                        .is_package,
                )
            })
            .collect();
        decisions.sort();
        assert_eq!(
            decisions,
            [
                ("Bundle.component".to_owned(), true),
                ("Folder.component".to_owned(), false)
            ]
        );
    }
}

#[test]
fn known_content_extensions_with_package_info_ask_foundation() {
    let root = TempDir::new("package-pkginfo");
    let plain = root.join("Plain.lproj");
    std::fs::create_dir(&plain).unwrap();
    let classifier = pkg_info_provider();
    for name in ["Bundle.lproj", "Bundle.txt", "Bundle.framework", "Bundle.42"] {
        let bundle = make_bundle(&root, name);
        let classification = classifier.classification(&PosixFileSystem, &bundle, Some(false));
        assert!(classification.is_package, "{name}");
        assert_eq!(classification.source, ClassificationSource::Foundation, "{name}");
    }
    let classification = classifier.classification(&PosixFileSystem, &plain, Some(false));
    assert!(!classification.is_package);
    assert_eq!(classification.source, ClassificationSource::FastNegative);
}

#[test]
fn default_classifier_without_foundation_is_not_a_package() {
    let classifier = PackageClassifier::default();
    assert!(
        !classifier
            .classification(&PosixFileSystem, "/tmp/Application.app", None)
            .is_package
    );
    assert!(
        classifier
            .classification(&PosixFileSystem, "/tmp/Application.app", Some(true))
            .is_package
    );
}
