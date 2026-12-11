//! Times a bare recursive walk through a backend (no scanner), as the floor
//! for engine overhead: `cargo run --release -p radix-fs --example walk -- PATH`.

use std::time::Instant;

use radix_fs::posix::PosixFileSystem;
use radix_fs::{Directory, FileSystem};

fn walk(dir: &mut <PosixFileSystem as FileSystem>::Dir, count: &mut usize) {
    let mut subdirectories = Vec::new();
    while let Ok(Some(batch)) = dir.read_batch() {
        for entry in batch.entries {
            *count += 1;
            if entry
                .metadata
                .as_ref()
                .is_ok_and(|metadata| metadata.is_directory && !metadata.is_symbolic_link)
            {
                subdirectories.push(entry.name);
            }
        }
    }
    for name in subdirectories {
        if let Ok(mut child) = dir.open_child(&name, None) {
            walk(&mut child, count);
        }
    }
}

fn main() {
    let path = std::env::args().nth(1).unwrap_or_else(|| "/usr/share".to_owned());
    for _ in 0..3 {
        let start = Instant::now();
        let mut count = 0;
        let mut root = PosixFileSystem.open_directory(&path).expect("open root");
        walk(&mut root, &mut count);
        println!("{count} entries in {:.3} s", start.elapsed().as_secs_f64());
    }
}
