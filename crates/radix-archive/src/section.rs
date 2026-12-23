//! Section transport (port of `ScanArchiveSectionStream.swift`).
//!
//! A section is stored either as is ("identity") or as one LZFSE stream. The
//! checksum always covers the decoded bytes, independent of transport.

use std::fmt;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use radix_core::Cancelled;
use sha2::{Digest, Sha256};

use crate::codec::{LzfseDecoder, LzfseEncoder};
use crate::models::ScanArchiveSectionEncoding;

/// Bytes of encoded input read from disk at a time.
pub(crate) const ENCODED_READ_BYTE_COUNT: usize = 64 * 1_024;
/// Size of the codec's output buffer, and the most one read returns.
pub(crate) const CODEC_OUTPUT_BYTE_COUNT: usize = 64 * 1_024;

/// Failures of the compressed section transport.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SectionStreamError {
    Initialization,
    Encoding,
    Corrupted,
    Truncated,
    TrailingData,
    NoProgress,
    AlreadyFinished,
}

impl fmt::Display for SectionStreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Initialization => "Archive section compression could not be initialized.",
            Self::Encoding => "Archive section compression failed.",
            Self::Corrupted => "The compressed archive section is corrupt.",
            Self::Truncated => "The compressed archive section is truncated.",
            Self::TrailingData => "The compressed archive section contains trailing data.",
            Self::NoProgress => "Archive section compression made no progress.",
            Self::AlreadyFinished => "Archive section compression was already finished.",
        })
    }
}

impl std::error::Error for SectionStreamError {}

/// Why a section read or write stopped.
#[derive(Debug)]
pub(crate) enum SectionFailure {
    Cancelled,
    Stream(SectionStreamError),
    /// A file-system error with Foundation-style English text.
    Io(io::Error, String),
}

impl SectionFailure {
    pub(crate) fn io(error: io::Error, path: &Path) -> Self {
        let description = io_description(&error, path);
        Self::Io(error, description)
    }

    /// The text Swift's `error.localizedDescription` would give.
    pub(crate) fn description(&self) -> String {
        match self {
            Self::Cancelled => Cancelled.to_string(),
            Self::Stream(error) => error.to_string(),
            Self::Io(_, description) => description.clone(),
        }
    }
}

impl From<Cancelled> for SectionFailure {
    fn from(_: Cancelled) -> Self {
        Self::Cancelled
    }
}

impl From<SectionStreamError> for SectionFailure {
    fn from(error: SectionStreamError) -> Self {
        Self::Stream(error)
    }
}

/// Foundation's wording for file errors (`CocoaError.localizedDescription`).
pub(crate) fn io_description(error: &io::Error, path: &Path) -> String {
    let name = path
        .file_name()
        .map_or_else(|| path.to_string_lossy(), |name| name.to_string_lossy());
    match error.kind() {
        io::ErrorKind::NotFound => {
            format!("The file “{name}” couldn’t be opened because there is no such file.")
        }
        io::ErrorKind::PermissionDenied => {
            format!("The file “{name}” couldn’t be opened because you don’t have permission to view it.")
        }
        _ => format!("The file “{name}” couldn’t be opened."),
    }
}

/// Base64 SHA-256, the archive's checksum text.
pub(crate) fn checksum_text(hasher: Sha256) -> String {
    BASE64.encode(hasher.finalize())
}

/// Base64 SHA-256 of `data`.
pub(crate) fn checksum_of(data: &[u8]) -> String {
    checksum_text(Sha256::new_with_prefix(data))
}

/// Writes decoded section bytes directly or through one LZFSE stream.
#[derive(Debug)]
pub struct ScanArchiveSectionWriter {
    file: File,
    encoder: Option<LzfseEncoder>,
    hasher: Sha256,
    is_finished: bool,
}

impl ScanArchiveSectionWriter {
    /// A writer appending to `file`.
    ///
    /// # Errors
    /// [`SectionStreamError::Initialization`] when the codec cannot start.
    pub fn new(file: File, encoding: ScanArchiveSectionEncoding) -> Result<Self, SectionStreamError> {
        let encoder = match encoding {
            ScanArchiveSectionEncoding::Lzfse => Some(LzfseEncoder::new()?),
            ScanArchiveSectionEncoding::Identity => None,
            // Not a stream; see `tree_io`.
            ScanArchiveSectionEncoding::ColumnarLzfse => return Err(SectionStreamError::Initialization),
        };
        Ok(Self {
            file,
            encoder,
            hasher: Sha256::new(),
            is_finished: false,
        })
    }

    pub(crate) fn append(
        &mut self,
        data: &[u8],
        check: &mut dyn FnMut() -> Result<(), Cancelled>,
    ) -> Result<(), SectionFailure> {
        if self.is_finished {
            return Err(SectionStreamError::AlreadyFinished.into());
        }
        check()?;
        self.hasher.update(data);
        match &mut self.encoder {
            Some(encoder) => encoder.append(data, &mut self.file, check),
            None => self
                .file
                .write_all(data)
                .map_err(|error| SectionFailure::Io(error, "The file couldn’t be saved.".to_owned())),
        }
    }

    /// Appends decoded bytes.
    ///
    /// # Errors
    /// Codec, file and cancellation failures, as text.
    pub fn append_bytes(
        &mut self,
        data: &[u8],
        mut check: impl FnMut() -> Result<(), Cancelled>,
    ) -> Result<(), String> {
        self.append(data, &mut check)
            .map_err(|failure| failure.description())
    }

    pub(crate) fn finish_checked(
        &mut self,
        check: &mut dyn FnMut() -> Result<(), Cancelled>,
    ) -> Result<String, SectionFailure> {
        if self.is_finished {
            return Err(SectionStreamError::AlreadyFinished.into());
        }
        check()?;
        if let Some(encoder) = &mut self.encoder {
            encoder.finish(&mut self.file, check)?;
        }
        self.is_finished = true;
        Ok(checksum_text(std::mem::take(&mut self.hasher)))
    }

    /// Ends the stream and returns the checksum of the decoded bytes.
    ///
    /// # Errors
    /// Codec, file and cancellation failures, as text.
    pub fn finish(&mut self, mut check: impl FnMut() -> Result<(), Cancelled>) -> Result<String, String> {
        self.finish_checked(&mut check)
            .map_err(|failure| failure.description())
    }
}

/// Presents decoded section bytes from identity or LZFSE transport.
#[derive(Debug)]
pub struct ScanArchiveSectionReader {
    identity: Option<File>,
    decoder: Option<LzfseDecoder>,
    is_closed: bool,
}

impl ScanArchiveSectionReader {
    pub(crate) fn open_checked(
        path: &Path,
        encoding: ScanArchiveSectionEncoding,
    ) -> Result<Self, SectionFailure> {
        let file = File::open(path).map_err(|error| SectionFailure::io(error, path))?;
        Ok(match encoding {
            ScanArchiveSectionEncoding::Lzfse => Self {
                identity: None,
                decoder: Some(LzfseDecoder::new(file)?),
                is_closed: false,
            },
            ScanArchiveSectionEncoding::Identity => Self {
                identity: Some(file),
                decoder: None,
                is_closed: false,
            },
            ScanArchiveSectionEncoding::ColumnarLzfse => {
                return Err(SectionStreamError::Initialization.into());
            }
        })
    }

    /// Opens the section at `path`.
    ///
    /// # Errors
    /// File and codec initialization failures, as text.
    pub fn open(path: &Path, encoding: ScanArchiveSectionEncoding) -> Result<Self, String> {
        Self::open_checked(path, encoding).map_err(|failure| failure.description())
    }

    pub(crate) fn read_checked(
        &mut self,
        byte_count: usize,
        check: &mut dyn FnMut() -> Result<(), Cancelled>,
    ) -> Result<Vec<u8>, SectionFailure> {
        if self.is_closed || byte_count == 0 {
            return Ok(Vec::new());
        }
        check()?;
        if let Some(decoder) = &mut self.decoder {
            return decoder.read(byte_count, check);
        }
        let Some(file) = &mut self.identity else {
            return Ok(Vec::new());
        };
        let mut chunk = vec![0; byte_count];
        let mut filled = 0;
        while filled < byte_count {
            match file.read(&mut chunk[filled..]) {
                Ok(0) => break,
                Ok(read) => filled += read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => {
                    return Err(SectionFailure::Io(error, "The file couldn’t be read.".to_owned()));
                }
            }
        }
        chunk.truncate(filled);
        Ok(chunk)
    }

    /// Reads up to `byte_count` decoded bytes; empty at the end.
    ///
    /// # Errors
    /// Codec, file and cancellation failures, as text.
    pub fn read(
        &mut self,
        byte_count: usize,
        mut check: impl FnMut() -> Result<(), Cancelled>,
    ) -> Result<Vec<u8>, String> {
        self.read_checked(byte_count, &mut check)
            .map_err(|failure| failure.description())
    }

    /// Releases the codec and the file.
    pub fn close(&mut self) {
        if self.is_closed {
            return;
        }
        self.is_closed = true;
        self.decoder = None;
        self.identity = None;
    }
}
