//! LZFSE stream codec.
//!
//! On macOS this is Apple's `libcompression` (`compression_stream` with
//! `COMPRESSION_LZFSE`), the system codec the Swift app uses, driven exactly
//! as `ScanArchiveSectionStream.swift` drives it. Other targets (Linux tests
//! and development) use the pure-Rust `lzfse_rust` crate, which reads and
//! writes the same stream format. That fallback buffers a whole section in
//! memory and is not meant for production imports.

#[cfg(target_os = "macos")]
pub(crate) use apple::{LzfseDecoder, LzfseEncoder, decode_exactly, encode_smaller};
#[cfg(not(target_os = "macos"))]
pub(crate) use portable::{LzfseDecoder, LzfseEncoder, decode_exactly, encode_smaller};

#[cfg(target_os = "macos")]
mod apple {
    use std::ffi::{c_int, c_void};
    use std::fs::File;
    use std::io::{self, Read, Write};

    use radix_core::Cancelled;

    use crate::section::{
        CODEC_OUTPUT_BYTE_COUNT, ENCODED_READ_BYTE_COUNT, SectionFailure, SectionStreamError,
    };

    /// `compression_stream` from `<compression.h>`.
    #[repr(C)]
    struct CompressionStream {
        dst_ptr: *mut u8,
        dst_size: usize,
        src_ptr: *const u8,
        src_size: usize,
        state: *mut c_void,
    }

    const COMPRESSION_STREAM_ENCODE: c_int = 0;
    const COMPRESSION_STREAM_DECODE: c_int = 1;
    const COMPRESSION_LZFSE: c_int = 0x801;
    const COMPRESSION_STATUS_OK: c_int = 0;
    const COMPRESSION_STATUS_ERROR: c_int = -1;
    const COMPRESSION_STATUS_END: c_int = 1;
    const COMPRESSION_STREAM_FINALIZE: c_int = 0x0001;

    #[link(name = "compression")]
    unsafe extern "C" {
        fn compression_stream_init(
            stream: *mut CompressionStream,
            operation: c_int,
            algorithm: c_int,
        ) -> c_int;
        fn compression_stream_process(stream: *mut CompressionStream, flags: c_int) -> c_int;
        fn compression_stream_destroy(stream: *mut CompressionStream) -> c_int;
        fn compression_encode_buffer(
            destination: *mut u8,
            destination_size: usize,
            source: *const u8,
            source_size: usize,
            scratch: *mut c_void,
            algorithm: c_int,
        ) -> usize;
    }

    /// `bytes` compressed, or `None` if that doesn't make them smaller.
    pub(crate) fn encode_smaller(bytes: &[u8]) -> Option<Vec<u8>> {
        let limit = bytes.len().checked_sub(1).filter(|&limit| limit > 0)?;
        let mut encoded = vec![0; limit];
        // SAFETY: both pointers come from live buffers of the given sizes; a
        // null scratch buffer lets the library allocate its own.
        let count = unsafe {
            compression_encode_buffer(
                encoded.as_mut_ptr(),
                limit,
                bytes.as_ptr(),
                bytes.len(),
                std::ptr::null_mut(),
                COMPRESSION_LZFSE,
            )
        };
        encoded.truncate(count);
        (count > 0).then_some(encoded)
    }

    /// Succeeds only when `source` is one complete stream that decodes to
    /// exactly as many bytes as `destination` holds.
    pub(crate) fn decode_exactly(source: &[u8], destination: &mut [u8]) -> bool {
        let Some(last) = source.len().checked_sub(1) else {
            return false;
        };
        let Ok(mut stream) = Stream::new(COMPRESSION_STREAM_DECODE) else {
            return false;
        };
        let (mut read, mut written) = (0, 0);
        // The decoder reads ahead, so it does not reveal bytes after the end marker.
        // Withholding the last byte does: no complete stream can end without it.
        while read < last {
            let (status, consumed, produced) =
                stream.process(&source[read..last], &mut destination[written..], 0);
            if status != COMPRESSION_STATUS_OK {
                return false;
            }
            read += consumed;
            written += produced;
            if consumed == 0 && produced == 0 {
                break;
            }
        }
        // The destination may fill up before the decoder has read the end marker.
        loop {
            let (status, consumed, produced) = stream.process(
                &source[read..],
                &mut destination[written..],
                COMPRESSION_STREAM_FINALIZE,
            );
            read += consumed;
            written += produced;
            match status {
                COMPRESSION_STATUS_END => return written == destination.len(),
                COMPRESSION_STATUS_OK if consumed > 0 || produced > 0 => {}
                _ => return false,
            }
        }
    }

    /// An initialized `compression_stream`, boxed so its address is stable
    /// for the codec's lifetime, and destroyed on drop.
    struct Stream {
        raw: Box<CompressionStream>,
    }

    // SAFETY: the codec state is owned exclusively by this value and is only
    // touched through `&mut self`; libcompression streams carry no thread
    // affinity.
    unsafe impl Send for Stream {}

    impl Stream {
        fn new(operation: c_int) -> Result<Self, SectionStreamError> {
            let mut raw = Box::new(CompressionStream {
                dst_ptr: std::ptr::null_mut(),
                dst_size: 0,
                src_ptr: std::ptr::null(),
                src_size: 0,
                state: std::ptr::null_mut(),
            });
            // SAFETY: `raw` points to a live, writable `compression_stream`;
            // on success libcompression owns `state` until `destroy`.
            let status = unsafe { compression_stream_init(&raw mut *raw, operation, COMPRESSION_LZFSE) };
            if status != COMPRESSION_STATUS_OK {
                return Err(SectionStreamError::Initialization);
            }
            Ok(Self { raw })
        }

        /// One `compression_stream_process` call from `source` into
        /// `destination`; returns the status and the bytes consumed and
        /// produced.
        fn process(&mut self, source: &[u8], destination: &mut [u8], flags: c_int) -> (c_int, usize, usize) {
            let raw = &mut *self.raw;
            raw.src_ptr = source.as_ptr();
            raw.src_size = source.len();
            raw.dst_ptr = destination.as_mut_ptr();
            raw.dst_size = destination.len();
            // SAFETY: the stream was initialized by `new`; the source and
            // destination pointers come from live slices whose lengths are
            // passed with them, and both outlive this call.
            let status = unsafe { compression_stream_process(raw, flags) };
            let consumed = source.len() - raw.src_size;
            let produced = destination.len() - raw.dst_size;
            // Drop the borrowed pointers so none outlive the slices.
            raw.src_ptr = std::ptr::null();
            raw.src_size = 0;
            raw.dst_ptr = std::ptr::null_mut();
            raw.dst_size = 0;
            (status, consumed, produced)
        }
    }

    impl Drop for Stream {
        fn drop(&mut self) {
            // SAFETY: the stream was initialized by `new` and is destroyed
            // exactly once, here.
            let _ = unsafe { compression_stream_destroy(&raw mut *self.raw) };
        }
    }

    impl std::fmt::Debug for Stream {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("compression_stream")
        }
    }

    fn write_output(file: &mut File, bytes: &[u8]) -> Result<(), SectionFailure> {
        file.write_all(bytes)
            .map_err(|error| SectionFailure::Io(error, "The file couldn’t be saved.".to_owned()))
    }

    /// Streaming LZFSE encoder.
    #[derive(Debug)]
    pub(crate) struct LzfseEncoder {
        stream: Stream,
        output: Vec<u8>,
        did_finish: bool,
    }

    impl LzfseEncoder {
        pub(crate) fn new() -> Result<Self, SectionStreamError> {
            Ok(Self {
                stream: Stream::new(COMPRESSION_STREAM_ENCODE)?,
                output: vec![0; CODEC_OUTPUT_BYTE_COUNT],
                did_finish: false,
            })
        }

        pub(crate) fn append(
            &mut self,
            data: &[u8],
            file: &mut File,
            check: &mut dyn FnMut() -> Result<(), Cancelled>,
        ) -> Result<(), SectionFailure> {
            if self.did_finish {
                return Err(SectionStreamError::AlreadyFinished.into());
            }
            let mut remaining = data;
            while !remaining.is_empty() {
                check()?;
                let (status, consumed, produced) = self.stream.process(remaining, &mut self.output, 0);
                if status == COMPRESSION_STATUS_ERROR {
                    return Err(SectionStreamError::Encoding.into());
                }
                remaining = &remaining[consumed..];
                if produced > 0 {
                    write_output(file, &self.output[..produced])?;
                }
                if status == COMPRESSION_STATUS_END {
                    return Err(SectionStreamError::Encoding.into());
                }
                if consumed == 0 && produced == 0 {
                    return Err(SectionStreamError::NoProgress.into());
                }
            }
            Ok(())
        }

        pub(crate) fn finish(
            &mut self,
            file: &mut File,
            check: &mut dyn FnMut() -> Result<(), Cancelled>,
        ) -> Result<(), SectionFailure> {
            if self.did_finish {
                return Err(SectionStreamError::AlreadyFinished.into());
            }
            loop {
                check()?;
                let (status, _, produced) =
                    self.stream
                        .process(&[], &mut self.output, COMPRESSION_STREAM_FINALIZE);
                if status == COMPRESSION_STATUS_ERROR {
                    return Err(SectionStreamError::Encoding.into());
                }
                if produced > 0 {
                    write_output(file, &self.output[..produced])?;
                }
                if status == COMPRESSION_STATUS_END {
                    self.did_finish = true;
                    return Ok(());
                }
                if produced == 0 {
                    return Err(SectionStreamError::NoProgress.into());
                }
            }
        }
    }

    /// Streaming LZFSE decoder over a file.
    #[derive(Debug)]
    pub(crate) struct LzfseDecoder {
        file: File,
        stream: Stream,
        output: Vec<u8>,
        encoded: Vec<u8>,
        encoded_offset: usize,
        reached_source_eof: bool,
        reached_stream_end: bool,
    }

    impl LzfseDecoder {
        pub(crate) fn new(file: File) -> Result<Self, SectionStreamError> {
            Ok(Self {
                file,
                stream: Stream::new(COMPRESSION_STREAM_DECODE)?,
                output: vec![0; CODEC_OUTPUT_BYTE_COUNT],
                encoded: Vec::new(),
                encoded_offset: 0,
                reached_source_eof: false,
                reached_stream_end: false,
            })
        }

        fn read_encoded(&mut self, byte_count: usize) -> Result<Vec<u8>, SectionFailure> {
            let mut chunk = vec![0; byte_count];
            let mut filled = 0;
            while filled < byte_count {
                match self.file.read(&mut chunk[filled..]) {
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

        pub(crate) fn read(
            &mut self,
            requested: usize,
            check: &mut dyn FnMut() -> Result<(), Cancelled>,
        ) -> Result<Vec<u8>, SectionFailure> {
            if self.reached_stream_end || requested == 0 {
                return Ok(Vec::new());
            }
            let output_byte_count = requested.min(CODEC_OUTPUT_BYTE_COUNT);
            let mut may_consume_retained_byte = false;
            loop {
                check()?;
                if self.encoded_offset == self.encoded.len() && !self.reached_source_eof {
                    self.encoded = self.read_encoded(ENCODED_READ_BYTE_COUNT)?;
                    self.encoded_offset = 0;
                    self.reached_source_eof = self.encoded.is_empty();
                }
                let available = self.encoded.len() - self.encoded_offset;
                // The system decoder reads ahead, so drain buffered output
                // before offering the retained byte.
                let offered = if available > 1 {
                    available - 1
                } else if may_consume_retained_byte {
                    available
                } else {
                    0
                };
                let flags = if self.reached_source_eof {
                    COMPRESSION_STREAM_FINALIZE
                } else {
                    0
                };
                let source = &self.encoded[self.encoded_offset..self.encoded_offset + offered];
                let (status, consumed, produced) =
                    self.stream
                        .process(source, &mut self.output[..output_byte_count], flags);
                self.encoded_offset += consumed;

                if status == COMPRESSION_STATUS_ERROR {
                    return Err(if self.reached_source_eof {
                        SectionStreamError::Truncated
                    } else {
                        SectionStreamError::Corrupted
                    }
                    .into());
                }
                if status == COMPRESSION_STATUS_END {
                    self.validate_no_trailing_data()?;
                    self.reached_stream_end = true;
                    return Ok(self.output[..produced].to_vec());
                }
                if produced > 0 {
                    return Ok(self.output[..produced].to_vec());
                }
                if consumed > 0 {
                    may_consume_retained_byte = false;
                    continue;
                }
                if self.reached_source_eof {
                    return Err(SectionStreamError::Truncated.into());
                }
                if available == 1 && !may_consume_retained_byte {
                    may_consume_retained_byte = true;
                    continue;
                }
                if available == 0 {
                    continue;
                }
                return Err(SectionStreamError::NoProgress.into());
            }
        }

        fn validate_no_trailing_data(&mut self) -> Result<(), SectionFailure> {
            if self.encoded_offset != self.encoded.len() {
                return Err(SectionStreamError::TrailingData.into());
            }
            if !self.read_encoded(1)?.is_empty() {
                return Err(SectionStreamError::TrailingData.into());
            }
            self.reached_source_eof = true;
            Ok(())
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod portable {
    use std::fs::File;
    use std::io::{self, Read, Write};

    use radix_core::Cancelled;

    use crate::section::{
        CODEC_OUTPUT_BYTE_COUNT, ENCODED_READ_BYTE_COUNT, SectionFailure, SectionStreamError,
    };

    /// `bytes` compressed, or `None` if that doesn't make them smaller.
    pub(crate) fn encode_smaller(bytes: &[u8]) -> Option<Vec<u8>> {
        let mut encoded = Vec::new();
        lzfse_rust::encode_bytes(bytes, &mut encoded).ok()?;
        (encoded.len() < bytes.len()).then_some(encoded)
    }

    /// Succeeds only when `source` is one complete stream that decodes to
    /// exactly as many bytes as `destination` holds.
    pub(crate) fn decode_exactly(source: &[u8], destination: &mut [u8]) -> bool {
        let mut decoded = Vec::new();
        if lzfse_rust::decode_bytes(source, &mut decoded).is_err() || decoded.len() != destination.len() {
            return false;
        }
        destination.copy_from_slice(&decoded);
        true
    }

    /// LZFSE encoder that compresses the whole section when it finishes.
    #[derive(Debug, Default)]
    pub(crate) struct LzfseEncoder {
        decoded: Vec<u8>,
        did_finish: bool,
    }

    impl LzfseEncoder {
        #[allow(clippy::unnecessary_wraps)]
        pub(crate) fn new() -> Result<Self, SectionStreamError> {
            Ok(Self::default())
        }

        pub(crate) fn append(
            &mut self,
            data: &[u8],
            _file: &mut File,
            check: &mut dyn FnMut() -> Result<(), Cancelled>,
        ) -> Result<(), SectionFailure> {
            if self.did_finish {
                return Err(SectionStreamError::AlreadyFinished.into());
            }
            if !data.is_empty() {
                check()?;
                self.decoded.extend_from_slice(data);
            }
            Ok(())
        }

        pub(crate) fn finish(
            &mut self,
            file: &mut File,
            check: &mut dyn FnMut() -> Result<(), Cancelled>,
        ) -> Result<(), SectionFailure> {
            if self.did_finish {
                return Err(SectionStreamError::AlreadyFinished.into());
            }
            check()?;
            let mut encoded = Vec::new();
            lzfse_rust::encode_bytes(&self.decoded, &mut encoded)
                .map_err(|_| SectionStreamError::Encoding)?;
            file.write_all(&encoded)
                .map_err(|error| SectionFailure::Io(error, "The file couldn’t be saved.".to_owned()))?;
            self.decoded = Vec::new();
            self.did_finish = true;
            Ok(())
        }
    }

    /// LZFSE decoder that decodes the whole section on first read.
    #[derive(Debug)]
    pub(crate) struct LzfseDecoder {
        file: File,
        decoded: Option<Vec<u8>>,
        offset: usize,
    }

    impl LzfseDecoder {
        #[allow(clippy::unnecessary_wraps)]
        pub(crate) fn new(file: File) -> Result<Self, SectionStreamError> {
            Ok(Self {
                file,
                decoded: None,
                offset: 0,
            })
        }

        fn decode_all(
            &mut self,
            check: &mut dyn FnMut() -> Result<(), Cancelled>,
        ) -> Result<Vec<u8>, SectionFailure> {
            let mut encoded = Vec::new();
            let mut chunk = vec![0; ENCODED_READ_BYTE_COUNT];
            loop {
                check()?;
                match self.file.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(read) => encoded.extend_from_slice(&chunk[..read]),
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => {
                        return Err(SectionFailure::Io(error, "The file couldn’t be read.".to_owned()));
                    }
                }
            }
            let mut decoded = Vec::new();
            lzfse_rust::decode_bytes(&encoded, &mut decoded).map_err(|error| {
                SectionFailure::Stream(match error {
                    lzfse_rust::Error::PayloadUnderflow => SectionStreamError::Truncated,
                    lzfse_rust::Error::Io(io) if io.kind() == io::ErrorKind::UnexpectedEof => {
                        SectionStreamError::Truncated
                    }
                    lzfse_rust::Error::PayloadOverflow => SectionStreamError::TrailingData,
                    _ => SectionStreamError::Corrupted,
                })
            })?;
            Ok(decoded)
        }

        pub(crate) fn read(
            &mut self,
            requested: usize,
            check: &mut dyn FnMut() -> Result<(), Cancelled>,
        ) -> Result<Vec<u8>, SectionFailure> {
            if requested == 0 {
                return Ok(Vec::new());
            }
            if self.decoded.is_none() {
                self.decoded = Some(self.decode_all(check)?);
            }
            let decoded = self.decoded.as_deref().unwrap_or_default();
            let end = decoded
                .len()
                .min(self.offset + requested.min(CODEC_OUTPUT_BYTE_COUNT));
            let chunk = decoded[self.offset..end].to_vec();
            self.offset = end;
            Ok(chunk)
        }
    }
}
