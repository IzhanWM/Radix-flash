//! Reference walker: a deliberately simple, serial `std::fs` scan.
//!
//! **Placeholder until milestone M2.** It exists so the benchmark pipeline,
//! tree builder and fingerprints can run end to end before the real engine
//! (`radix-scan`) lands. It does not match the Swift scanner's semantics:
//! no package detection, auto-summaries, exclusions, hard-link or clone
//! de-duplication, mount warnings or Finder name ordering. Its fingerprints
//! are therefore not expected to equal the Swift app's, and every record it
//! produces is labelled `engine: "reference-walker"`.

use std::cmp::Ordering;
use std::fs::{self, Metadata};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use radix_core::{
    DirectorySpec, FileIdentity, FileNodeRecord, FileTree, NodeIndex, RecordSpec, ScanWarning, Timestamp,
    TreeBuilder, WarningCategory,
};

/// Name recorded in benchmark output for this engine.
pub const ENGINE_NAME: &str = "reference-walker";

/// Work counters, named after the Swift `ScanMetrics` fields they stand in for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WalkMetrics {
    pub files_visited: i64,
    pub directories_visited: i64,
    pub discovered_items: i64,
    pub enumerated_directories: i64,
}

/// A finished walk.
#[derive(Debug)]
pub struct WalkOutput {
    pub tree: FileTree,
    pub warnings: Vec<ScanWarning>,
    pub metrics: WalkMetrics,
}

struct DirectoryInfo {
    path: String,
    name: String,
    last_modified: Option<Timestamp>,
    file_identity: FileIdentity,
    link_count: u64,
    is_readable: bool,
}

enum Frame {
    Enter(NodeIndex, PathBuf),
    Exit(NodeIndex),
}

/// Scans `root` without following symlinks or crossing devices.
///
/// # Errors
/// If the root itself cannot be inspected.
pub fn walk(root: &Path) -> io::Result<WalkOutput> {
    let root_metadata = fs::symlink_metadata(root)?;
    let root_path = root.to_string_lossy().into_owned();
    let root_name = display_name(root);
    let mut metrics = WalkMetrics::default();

    if !root_metadata.is_dir() {
        metrics.files_visited = 1;
        let record = leaf_record(root_path, root_name, &root_metadata);
        return Ok(WalkOutput {
            tree: FileTree::single(record),
            warnings: Vec::new(),
            metrics,
        });
    }

    let root_device = root_metadata.dev();
    let mut builder = TreeBuilder::new(placeholder(&root_path));
    let mut directories: Vec<Option<DirectoryInfo>> =
        vec![Some(directory_info(root_path.clone(), root_name, &root_metadata))];
    let mut warnings = Vec::new();
    let mut stack = vec![Frame::Enter(builder.root(), root.to_path_buf())];

    while let Some(frame) = stack.pop() {
        match frame {
            Frame::Enter(index, path) => {
                metrics.directories_visited += 1;
                stack.push(Frame::Exit(index));
                let entries = match fs::read_dir(&path) {
                    Ok(entries) => entries,
                    Err(error) => {
                        warnings.push(warning_for(&path, &error));
                        if let Some(Some(info)) = directories.get_mut(index.as_usize()) {
                            info.is_readable = false;
                        }
                        continue;
                    }
                };
                metrics.enumerated_directories += 1;
                let mut subdirectories = Vec::new();
                for entry in entries {
                    let entry = match entry {
                        Ok(entry) => entry,
                        Err(error) => {
                            warnings.push(warning_for(&path, &error));
                            continue;
                        }
                    };
                    metrics.discovered_items += 1;
                    let child_path = entry.path();
                    let metadata = match fs::symlink_metadata(&child_path) {
                        Ok(metadata) => metadata,
                        Err(error) => {
                            warnings.push(warning_for(&child_path, &error));
                            continue;
                        }
                    };
                    let child_id = child_path.to_string_lossy().into_owned();
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if metadata.is_dir() && metadata.dev() == root_device {
                        let child = builder.push_child(index, placeholder(&child_id));
                        directories.push(Some(directory_info(child_id, name, &metadata)));
                        subdirectories.push(Frame::Enter(child, child_path));
                    } else {
                        // Mount points become empty leaf directories here; the
                        // real engine adds an EXDEV warning (M2).
                        if !metadata.is_dir() {
                            metrics.files_visited += 1;
                        }
                        builder.push_child(index, leaf_record(child_id, name, &metadata));
                        directories.push(None);
                    }
                }
                stack.extend(subdirectories.into_iter().rev());
            }
            Frame::Exit(index) => {
                builder.sort_children_by(index, display_order);
                let info = directories[index.as_usize()]
                    .take()
                    .expect("directory visited once");
                let record = {
                    let children = builder.children(index).iter().map(|&child| builder.record(child));
                    FileNodeRecord::directory(
                        DirectorySpec {
                            id: info.path.clone(),
                            path: info.path,
                            name: info.name,
                            last_modified: info.last_modified,
                            file_identity: Some(info.file_identity),
                            link_count: info.link_count,
                            is_package: false,
                            is_accessible: info.is_readable,
                        },
                        children,
                    )
                };
                builder.set_record(index, record);
            }
        }
    }

    Ok(WalkOutput {
        tree: builder.build(),
        warnings,
        metrics,
    })
}

/// Allocated size descending, then name. The Swift app breaks ties with
/// Finder's `localizedStandardCompare`; that arrives with `TextOps` in M1.
fn display_order(lhs: &FileNodeRecord, rhs: &FileNodeRecord) -> Ordering {
    rhs.allocated_size
        .cmp(&lhs.allocated_size)
        .then_with(|| lhs.name.cmp(&rhs.name))
}

fn placeholder(id: &str) -> FileNodeRecord {
    FileNodeRecord::new(RecordSpec {
        id: id.to_owned(),
        is_directory: true,
        ..RecordSpec::default()
    })
}

fn display_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.to_string_lossy().into_owned(),
        |name| name.to_string_lossy().into_owned(),
    )
}

fn modification_time(metadata: &Metadata) -> Option<Timestamp> {
    Some(Timestamp::from_timespec(metadata.mtime(), metadata.mtime_nsec()))
}

fn identity(metadata: &Metadata) -> FileIdentity {
    FileIdentity::file_system(metadata.dev(), metadata.ino())
}

fn directory_info(path: String, name: String, metadata: &Metadata) -> DirectoryInfo {
    DirectoryInfo {
        path,
        name,
        last_modified: modification_time(metadata),
        file_identity: identity(metadata),
        link_count: metadata.nlink(),
        is_readable: true,
    }
}

#[allow(clippy::cast_possible_wrap)]
fn leaf_record(path: String, name: String, metadata: &Metadata) -> FileNodeRecord {
    let is_directory = metadata.is_dir();
    let allocated = if is_directory {
        0
    } else {
        metadata.blocks().saturating_mul(512) as i64
    };
    let logical = if is_directory { 0 } else { metadata.len() as i64 };
    FileNodeRecord::new(RecordSpec {
        id: path.clone(),
        path,
        name,
        is_directory,
        is_symbolic_link: metadata.file_type().is_symlink(),
        allocated_size: allocated.max(0),
        logical_size: logical.max(0),
        descendant_file_count: i64::from(!is_directory),
        last_modified: modification_time(metadata),
        file_identity: Some(identity(metadata)),
        link_count: metadata.nlink(),
        ..RecordSpec::default()
    })
}

fn warning_for(path: &Path, error: &io::Error) -> ScanWarning {
    let category = if error.kind() == io::ErrorKind::PermissionDenied {
        WarningCategory::PermissionDenied
    } else {
        WarningCategory::FileSystem
    };
    ScanWarning::new(path.to_string_lossy(), error.to_string(), category)
}

#[cfg(test)]
mod tests {
    use radix_core::TreeView;

    use super::*;

    #[test]
    fn walks_nested_tree_with_totals_and_order() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::create_dir(root.join("sub")).unwrap();
        fs::write(root.join("sub/big.bin"), vec![1_u8; 64 * 1024]).unwrap();
        fs::write(root.join("small.txt"), b"hello").unwrap();
        std::os::unix::fs::symlink("small.txt", root.join("link")).unwrap();

        let output = walk(&root).unwrap();
        let tree = &output.tree;
        let root_node = tree.node(tree.root());

        assert!(output.warnings.is_empty());
        assert_eq!(tree.node_count(), 5);
        assert_eq!(root_node.logical_size, 64 * 1024 + 5 + "small.txt".len() as i64);
        assert_eq!(root_node.descendant_file_count, 2, "symlinks are not files");
        assert_eq!(output.metrics.directories_visited, 2);
        assert_eq!(output.metrics.files_visited, 3);

        let first_child = tree.node(tree.children(tree.root())[0]);
        assert_eq!(first_child.name, "sub", "largest allocation sorts first");
        let order: Vec<&str> = tree
            .preorder()
            .map(|index| tree.node(index).name.as_str())
            .collect();
        assert_eq!(order[1..3], ["sub", "big.bin"]);
    }

    #[test]
    fn single_file_root_is_a_leaf() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("only.dat");
        fs::write(&file, b"abc").unwrap();
        let output = walk(&file).unwrap();
        assert_eq!(output.tree.node_count(), 1);
        assert_eq!(output.tree.node(output.tree.root()).logical_size, 3);
    }
}
