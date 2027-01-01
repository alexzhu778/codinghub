use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use serde::{Deserialize, Serialize};

use crate::error::StorePrimitivesError;

/// Zstd compression level used by Ovis terminal output streams.
pub const ZSTD_LEVEL: u32 = 3;
/// Zstd window log (1 MiB window = 2^20 bytes).
pub const ZSTD_WINDOW_LOG: u32 = 20;
/// Output chunk buffer size (64 KiB).
pub const ZSTD_OUT_BYTES: usize = 64 * 1024;
/// Wire identifier for Zstd terminal output compression.
pub const TERMINAL_ZSTD: &str = "zstd";
/// Minimum payload byte length before compression is attempted.
pub const TERMINAL_ZSTD_MIN_BYTES: usize = 256;
/// RFC 8878 Zstd frame magic bytes (`0xFD2FB528` little-endian).
pub const ZSTD_FRAME_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];

const MAX_ZSTD_BLOCK_SIZE: usize = 128 * 1024;
const RLE_MIN_RUN: usize = 6;

/// Returns `true` when `compress` equals `"zstd"`.
pub fn offers_zstd(compress: Option<&str>) -> bool {
    compress == Some(TERMINAL_ZSTD)
}

/// Returns `true` when `base64` starts with the 4-byte RFC 8878 Zstd frame magic header.
pub fn opens_zstd_stream(base64_str: &str) -> bool {
    let prefix = if base64_str.len() >= 8 {
        &base64_str[..8]
    } else {
        base64_str
    };
    let Ok(bytes) = BASE64_STANDARD.decode(prefix) else {
        return false;
    };
    bytes.len() >= 4 && bytes[..4] == ZSTD_FRAME_MAGIC
}

/// Injectable Zstd codec trait abstracting the underlying streaming compressor/decompressor.
///
/// Enables zero-FFI, zero-`unsafe`, offline testing while allowing production callers to plug in
/// any streaming Zstd implementation.
pub trait ZstdCompressor {
    /// Compresses `input` and flushes the current frame/block so a receiver can decode it immediately.
    fn compress_flush(&mut self, input: &[u8]) -> Result<Vec<u8>, StorePrimitivesError>;

    /// Decompresses a flushed Zstd chunk produced by this stream.
    fn decompress(&mut self, input: &[u8]) -> Result<Vec<u8>, StorePrimitivesError>;

    /// Closes the compressor and releases any internal state.
    fn close(&mut self) {}
}

/// Pure-Rust RFC 8878 Zstd Raw+RLE streaming compressor/decompressor (zero FFI, zero `unsafe`).
///
/// Produces standard RFC 8878 Zstd frames (magic `28 B5 2F FD`, window log 20, Raw + RLE blocks)
/// that are decodable both by [`PureRustZstdCompressor::decompress`] and by standard Zstd decoders.
#[derive(Debug, Default)]
pub struct PureRustZstdCompressor {
    encode_header_sent: bool,
    decode_header_seen: bool,
    closed: bool,
}

impl PureRustZstdCompressor {
    pub fn new() -> Self {
        Self::default()
    }
}

impl ZstdCompressor for PureRustZstdCompressor {
    fn compress_flush(&mut self, input: &[u8]) -> Result<Vec<u8>, StorePrimitivesError> {
        if self.closed {
            return Err(StorePrimitivesError::CompressionError(
                "zstd compressor is closed".to_string(),
            ));
        }

        let mut out = Vec::new();
        if !self.encode_header_sent {
            out.extend_from_slice(&ZSTD_FRAME_MAGIC);
            // Frame_Header_Descriptor = 0x00 (single_segment=0, checksum=0, dict_id=0, fcs=0)
            out.push(0x00);
            // Window_Descriptor for window_log = 20 => exponent = 20 - 10 = 10 => (10 << 3) = 0x50
            let exponent = ZSTD_WINDOW_LOG.saturating_sub(10) as u8;
            out.push(exponent << 3);
            self.encode_header_sent = true;
        }

        if input.is_empty() {
            // 0-byte Raw block with Last_Block = 0
            out.extend_from_slice(&[0x00, 0x00, 0x00]);
            return Ok(out);
        }

        let mut pos = 0usize;
        while pos < input.len() {
            // Check for a run of identical bytes worth encoding as an RLE block (Block_Type = 1).
            let b = input[pos];
            let mut run_len = 1usize;
            while pos + run_len < input.len()
                && run_len < MAX_ZSTD_BLOCK_SIZE
                && input[pos + run_len] == b
            {
                run_len += 1;
            }
            if run_len >= RLE_MIN_RUN {
                let header = ((run_len as u32) << 3) | (1u32 << 1); // Last_Block=0, Block_Type=1 (RLE)
                out.push((header & 0xFF) as u8);
                out.push(((header >> 8) & 0xFF) as u8);
                out.push(((header >> 16) & 0xFF) as u8);
                out.push(b);
                pos += run_len;
                continue;
            }

            // Collect raw bytes until a worthwhile RLE run starts or MAX_ZSTD_BLOCK_SIZE is reached.
            let raw_start = pos;
            pos += 1;
            while pos < input.len() && (pos - raw_start) < MAX_ZSTD_BLOCK_SIZE {
                let ch = input[pos];
                let mut lookahead = 1usize;
                while pos + lookahead < input.len()
                    && lookahead < RLE_MIN_RUN
                    && input[pos + lookahead] == ch
                {
                    lookahead += 1;
                }
                if lookahead >= RLE_MIN_RUN {
                    break;
                }
                pos += 1;
            }
            let raw_len = pos - raw_start;
            let header = (raw_len as u32) << 3; // Last_Block=0, Block_Type=0 (Raw)
            out.push((header & 0xFF) as u8);
            out.push(((header >> 8) & 0xFF) as u8);
            out.push(((header >> 16) & 0xFF) as u8);
            out.extend_from_slice(&input[raw_start..pos]);
        }

        Ok(out)
    }

    fn decompress(&mut self, input: &[u8]) -> Result<Vec<u8>, StorePrimitivesError> {
        let mut cursor = 0usize;
        if !self.decode_header_seen {
            if input.len() < 6 || input[..4] != ZSTD_FRAME_MAGIC {
                return Err(StorePrimitivesError::CompressionError(
                    "invalid zstd frame magic".to_string(),
                ));
            }
            let fhd = input[4];
            let single_segment = (fhd & 0x20) != 0;
            cursor = 5;
            if !single_segment {
                if cursor >= input.len() {
                    return Err(StorePrimitivesError::CompressionError(
                        "truncated zstd window descriptor".to_string(),
                    ));
                }
                cursor += 1;
            }
            self.decode_header_seen = true;
        }

        let mut out = Vec::new();
        while cursor < input.len() {
            if cursor + 3 > input.len() {
                return Err(StorePrimitivesError::CompressionError(
                    "truncated zstd block header".to_string(),
                ));
            }
            let header = (input[cursor] as u32)
                | ((input[cursor + 1] as u32) << 8)
                | ((input[cursor + 2] as u32) << 16);
            cursor += 3;

            let _last_block = (header & 1) != 0;
            let block_type = (header >> 1) & 0x3;
            let block_size = (header >> 3) as usize;

            match block_type {
                0 => {
                    // Raw block
                    if cursor + block_size > input.len() {
                        return Err(StorePrimitivesError::CompressionError(
                            "truncated raw zstd block".to_string(),
                        ));
                    }
                    out.extend_from_slice(&input[cursor..cursor + block_size]);
                    cursor += block_size;
                }
                1 => {
                    // RLE block
                    if cursor >= input.len() {
                        return Err(StorePrimitivesError::CompressionError(
                            "truncated RLE zstd block".to_string(),
                        ));
                    }
                    let byte = input[cursor];
                    cursor += 1;
                    out.resize(out.len() + block_size, byte);
                }
                _ => {
                    return Err(StorePrimitivesError::CompressionError(format!(
                        "unsupported zstd block type {block_type} in pure-Rust decoder"
                    )));
                }
            }
        }

        Ok(out)
    }

    fn close(&mut self) {
        self.closed = true;
    }
}

/// Output frame produced after applying threshold gating, compression benefit check, and fallback.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "encoding", rename_all = "lowercase")]
pub enum EncodedOutputFrame {
    /// Sent uncompressed (below threshold, no compression benefit, or fallback after error).
    Plain { data: String },
    /// Sent as base64-encoded Zstd bytes with original UTF-8 byte count.
    Zstd { zstd: String, raw_bytes: usize },
}

/// Streaming Zstd encoder for a single terminal attachment stream.
///
/// Mirrors `OutputZstd` from `server/output-zstd.ts`, parameterized over an injectable [`ZstdCompressor`].
pub struct OutputZstd<C: ZstdCompressor = PureRustZstdCompressor> {
    compressor: C,
    closed: bool,
}

impl OutputZstd<PureRustZstdCompressor> {
    /// Creates a new `OutputZstd` backed by [`PureRustZstdCompressor`].
    pub fn new() -> Self {
        Self::with_compressor(PureRustZstdCompressor::new())
    }
}

impl Default for OutputZstd<PureRustZstdCompressor> {
    fn default() -> Self {
        Self::new()
    }
}

impl<C: ZstdCompressor> OutputZstd<C> {
    /// Creates a new `OutputZstd` with a custom [`ZstdCompressor`] backend.
    pub fn with_compressor(compressor: C) -> Self {
        Self {
            compressor,
            closed: false,
        }
    }

    /// Compresses `text` and returns the flushed Zstd chunk encoded as standard Base64.
    ///
    /// Mirrors `OutputZstd.compressBase64(text)` from `server/output-zstd.ts`.
    pub fn compress_base64(&mut self, text: &str) -> Result<String, StorePrimitivesError> {
        if self.closed {
            return Err(StorePrimitivesError::CompressionError(
                "OutputZstd stream is closed".to_string(),
            ));
        }
        let compressed = self.compressor.compress_flush(text.as_bytes())?;
        Ok(BASE64_STANDARD.encode(&compressed))
    }

    /// Decompresses a base64 Zstd chunk and verifies it decodes to `expected_bytes` UTF-8 bytes.
    pub fn decompress_base64(
        &mut self,
        base64_str: &str,
        expected_bytes: usize,
    ) -> Result<String, StorePrimitivesError> {
        let compressed = BASE64_STANDARD
            .decode(base64_str)
            .map_err(|e| StorePrimitivesError::CompressionError(format!("invalid base64: {e}")))?;
        let raw = self.compressor.decompress(&compressed)?;
        if raw.len() != expected_bytes {
            return Err(StorePrimitivesError::CompressionError(format!(
                "zstd frame decoded to {} bytes, not {expected_bytes}",
                raw.len()
            )));
        }
        String::from_utf8(raw)
            .map_err(|e| StorePrimitivesError::CompressionError(format!("invalid UTF-8: {e}")))
    }

    /// Applies threshold gating (`min_bytes`), compression benefit check (`encoded.len() < text.len()`),
    /// and safe plain-text fallback on compression failure.
    pub fn encode_frame(&mut self, text: &str, min_bytes: usize) -> EncodedOutputFrame {
        if self.closed || text.len() < min_bytes {
            return EncodedOutputFrame::Plain {
                data: text.to_string(),
            };
        }
        match self.compress_base64(text) {
            Ok(zstd) if zstd.len() < text.len() => EncodedOutputFrame::Zstd {
                zstd,
                raw_bytes: text.len(),
            },
            Ok(_) | Err(_) => EncodedOutputFrame::Plain {
                data: text.to_string(),
            },
        }
    }

    /// Closes the stream (idempotent). Subsequent `compress_base64` calls return `CompressionError`.
    pub fn close(&mut self) {
        if !self.closed {
            self.closed = true;
            self.compressor.close();
        }
    }

    /// Returns whether this stream has been closed.
    pub fn is_closed(&self) -> bool {
        self.closed
    }
}
