//! On a Mac, the archive's LZFSE sections go through Apple's
//! `libcompression`, as the Swift app's do. These tests cross-check that
//! path against an independent decoder and encoder (`lzfse_rust`, the codec
//! used on other platforms), so a section written by either can be read by
//! the other.
#![cfg(target_os = "macos")]

use std::fs::File;

use radix_archive::{ScanArchiveSectionEncoding, ScanArchiveSectionReader, ScanArchiveSectionWriter};
use radix_core::Cancelled;

fn never() -> Result<(), Cancelled> {
    Ok(())
}

/// Compressible JSON-like lines followed by incompressible bytes, so both
/// LZFSE block kinds (and raw blocks) appear.
fn payload(size: usize) -> Vec<u8> {
    let mut data = Vec::with_capacity(size);
    let mut line = 0u64;
    while data.len() < size / 2 {
        data.extend_from_slice(
            format!(
                "{{\"n\":\"file-{line}.bin\",\"a\":{},\"l\":{}}}\n",
                line * 4096,
                line * 3000
            )
            .as_bytes(),
        );
        line += 1;
    }
    let mut state = 0x2545_F491_4F6C_DD1Du64;
    while data.len() < size {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        data.push(state.to_le_bytes()[0]);
    }
    data
}

fn temp_path(label: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "radix-lzfse-{label}-{}-{}",
        std::process::id(),
        radix_core::snapshot::new_snapshot_id()
    ))
}

fn write_section(path: &std::path::Path, data: &[u8]) {
    let mut writer =
        ScanArchiveSectionWriter::new(File::create(path).unwrap(), ScanArchiveSectionEncoding::Lzfse)
            .unwrap();
    for chunk in data.chunks(300_000) {
        writer.append_bytes(chunk, never).unwrap();
    }
    writer.finish(never).unwrap();
}

fn read_section(path: &std::path::Path) -> Vec<u8> {
    let mut reader = ScanArchiveSectionReader::open(path, ScanArchiveSectionEncoding::Lzfse).unwrap();
    let mut data = Vec::new();
    loop {
        let chunk = reader.read(1 << 20, never).unwrap();
        if chunk.is_empty() {
            return data;
        }
        data.extend_from_slice(&chunk);
    }
}

#[test]
fn libcompression_sections_decode_with_the_portable_codec() {
    for size in [0, 1, 70_000, 5 * 1024 * 1024] {
        let data = payload(size);
        let path = temp_path("write");
        write_section(&path, &data);
        let encoded = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        let mut decoded = Vec::new();
        lzfse_rust::decode_bytes(&encoded, &mut decoded)
            .expect("lzfse_rust decodes the libcompression stream");
        assert_eq!(decoded, data, "size {size}");
        if size > 1_000_000 {
            assert!(encoded.len() < data.len(), "the compressible half shrinks");
        }
    }
}

#[test]
fn portable_codec_sections_decode_with_libcompression() {
    for size in [0, 1, 70_000, 5 * 1024 * 1024] {
        let data = payload(size);
        let mut encoded = Vec::new();
        lzfse_rust::encode_bytes(&data, &mut encoded).unwrap();
        let path = temp_path("read");
        std::fs::write(&path, &encoded).unwrap();
        let decoded = read_section(&path);
        let _ = std::fs::remove_file(&path);
        assert_eq!(decoded, data, "size {size}");
    }
}
