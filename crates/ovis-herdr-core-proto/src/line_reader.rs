//! Bounded newline-delimited UTF-8 line reader for herdr and herdr-core byte streams.
//!
//! Ported from `server/herdr/line-reader.ts`.

use serde::{Deserialize, Serialize};

use crate::js_blank::js_trim;

/// A single non-blank trimmed line decoded from the stream, along with its raw byte length
/// (excluding the terminating `\n` and before trimming).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineItem {
    pub line: String,
    pub bytes: usize,
}

/// Output of feeding one chunk into [`LineReader`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct LineFeedResult {
    pub lines: Vec<LineItem>,
    pub oversize: Option<usize>,
}

/// Splits incoming bytes into newline-terminated lines of at most `limit` bytes each.
///
/// Partial tails are retained as raw bytes and decoded as UTF-8 only once `\n` arrives,
/// keeping multi-byte UTF-8 code points split across reads intact. A line whose byte length
/// before `\n` exceeds `limit` triggers `oversize` once, drops buffered bytes, and latches
/// the reader into a failed state that ignores all subsequent input.
#[derive(Debug, Clone)]
pub struct LineReader {
    limit: usize,
    pending: Vec<u8>,
    failed: bool,
}

impl LineReader {
    #[must_use]
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            pending: Vec::new(),
            failed: false,
        }
    }

    #[must_use]
    pub const fn limit(&self) -> usize {
        self.limit
    }

    #[must_use]
    pub const fn is_failed(&self) -> bool {
        self.failed
    }

    #[must_use]
    pub fn held_bytes(&self) -> usize {
        self.pending.len()
    }

    /// Feeds a chunk of bytes, returning all non-empty trimmed lines extracted from this chunk
    /// and an optional oversize byte count if the limit was exceeded.
    pub fn feed(&mut self, chunk: &[u8]) -> LineFeedResult {
        let mut raw_lines: Vec<Vec<u8>> = Vec::new();
        let mut oversize: Option<usize> = None;
        let mut start = 0usize;

        while !self.failed && start < chunk.len() {
            let nl = chunk[start..].iter().position(|&b| b == b'\n');
            let piece = match nl {
                Some(rel) => &chunk[start..start + rel],
                None => &chunk[start..],
            };
            let total = self.pending.len().saturating_add(piece.len());
            if total > self.limit {
                self.failed = true;
                oversize = Some(total);
                self.pending.clear();
                break;
            }
            match nl {
                None => {
                    self.pending.extend_from_slice(piece);
                    break;
                }
                Some(rel) => {
                    let line_bytes = if self.pending.is_empty() {
                        piece.to_vec()
                    } else {
                        let mut combined =
                            Vec::with_capacity(self.pending.len().saturating_add(piece.len()));
                        combined.extend_from_slice(&self.pending);
                        combined.extend_from_slice(piece);
                        self.pending.clear();
                        combined
                    };
                    raw_lines.push(line_bytes);
                    start = start + rel + 1;
                }
            }
        }

        let mut lines = Vec::with_capacity(raw_lines.len());
        for raw in raw_lines {
            let decoded = String::from_utf8_lossy(&raw);
            let trimmed = js_trim(&decoded);
            if trimmed.is_empty() {
                continue;
            }
            lines.push(LineItem {
                line: trimmed.to_owned(),
                bytes: raw.len(),
            });
        }

        LineFeedResult { lines, oversize }
    }

    /// Feeds a chunk and invokes `on_line` / `on_oversize` after all chunk state is committed.
    pub fn feed_with<FL, FO>(&mut self, chunk: &[u8], mut on_line: FL, mut on_oversize: FO)
    where
        FL: FnMut(&str, usize),
        FO: FnMut(usize),
    {
        let res = self.feed(chunk);
        for item in &res.lines {
            on_line(&item.line, item.bytes);
        }
        if let Some(bytes) = res.oversize {
            on_oversize(bytes);
        }
    }

    /// Feeds a chunk and invokes fallible callbacks for every extracted line (and oversize event),
    /// returning the first error encountered after all items in the chunk have been delivered.
    pub fn feed_with_result<E, FL, FO>(
        &mut self,
        chunk: &[u8],
        mut on_line: FL,
        mut on_oversize: FO,
    ) -> Result<(), E>
    where
        FL: FnMut(&str, usize) -> Result<(), E>,
        FO: FnMut(usize) -> Result<(), E>,
    {
        let res = self.feed(chunk);
        let mut first_err: Option<E> = None;
        for item in &res.lines {
            if let Err(err) = on_line(&item.line, item.bytes)
                && first_err.is_none()
            {
                first_err = Some(err);
            }
        }
        if let Some(bytes) = res.oversize
            && let Err(err) = on_oversize(bytes)
            && first_err.is_none()
        {
            first_err = Some(err);
        }
        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}
