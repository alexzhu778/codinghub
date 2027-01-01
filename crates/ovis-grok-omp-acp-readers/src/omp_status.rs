//! OMP status bar context parser and TTL-cached screen reader (`server/omp-status.ts`).

use crate::error::ReaderError;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::OnceLock;

/// Cache entry time-to-live in milliseconds (`TTL_MS = 5_000`).
pub const OMP_STATUS_TTL_MS: u64 = 5_000;

/// Parsed context usage (`used` tokens and `window` size in tokens).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OmpContext {
    pub used: u64,
    pub window: u64,
}

/// Scrollbar snapshot returned by `OmpPaneIo::scroll_info`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrollInfo {
    pub offset_from_bottom: u64,
    pub max_offset_from_bottom: u64,
}

/// Injectable I/O boundary for [`OmpStatusCache::screen_context`].
pub trait OmpPaneIo {
    /// Reads current pane scroll info (`paneScrollInfo`).
    ///
    /// # Errors
    /// Returns an error if the pane scroll info could not be read.
    fn scroll_info(&mut self, pane_id: &str) -> Result<ScrollInfo, ReaderError>;

    /// Reads visible pane text (`paneRead({ source: "visible", format: "text" })`).
    ///
    /// # Errors
    /// Returns an error if the pane text could not be read.
    fn read_visible_text(&mut self, pane_id: &str) -> Result<String, ReaderError>;
}

/// Parses `◫ <pct>%/<size>[kKmM]` from the last matching status bar line (`ompStatusContext`).
#[must_use]
pub fn omp_status_context(screen: &str) -> Option<OmpContext> {
    static BAR: OnceLock<Option<Regex>> = OnceLock::new();
    let re = BAR
        .get_or_init(|| {
            Regex::new(r"◫\s*(\d+(?:\.\d+)?)\s*%\s*/\s*(\d+(?:\.\d+)?)\s*([kKmM])\b").ok()
        })
        .as_ref()?;

    let mut found: Option<(f64, f64)> = None;
    for line in screen.split('\n') {
        if let Some(caps) = re.captures(line) {
            let percent = caps.get(1)?.as_str().parse::<f64>().ok()?;
            let mult = if caps.get(3)?.as_str().eq_ignore_ascii_case("m") {
                1_000_000.0
            } else {
                1_000.0
            };
            let size = caps.get(2)?.as_str().parse::<f64>().ok()? * mult;
            found = Some((percent, size));
        }
    }
    let (percent, size) = found?;
    if !percent.is_finite() || !size.is_finite() || size <= 0.0 {
        return None;
    }
    let clamped = percent.min(100.0);
    let used_f = (size * clamped / 100.0).round();
    let window_f = size.round();
    if used_f < 0.0 || window_f <= 0.0 {
        return None;
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Some(OmpContext {
        used: used_f as u64,
        window: window_f as u64,
    })
}

#[derive(Debug, Clone, Copy)]
struct CacheEntry {
    at: u64,
    history: u64,
    context: Option<OmpContext>,
}

/// Per-pane 5-second TTL cache for [`omp_status_context`] (`ompScreenContext`).
#[derive(Debug, Default)]
pub struct OmpStatusCache {
    entries: HashMap<String, CacheEntry>,
}

impl OmpStatusCache {
    /// Creates an empty status cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Reads the pane's OMP context using the 5-second TTL + scroll-history guard (`ompScreenContext`).
    pub fn screen_context<IO: OmpPaneIo>(
        &mut self,
        pane_id: &str,
        now_ms: u64,
        io: &mut IO,
    ) -> Option<OmpContext> {
        let before = io.scroll_info(pane_id).ok()?;
        if before.offset_from_bottom != 0 {
            return None;
        }
        if let Some(hit) = self.entries.get(pane_id)
            && now_ms.saturating_sub(hit.at) < OMP_STATUS_TTL_MS
            && hit.history == before.max_offset_from_bottom
        {
            return hit.context;
        }
        let screen = io.read_visible_text(pane_id).unwrap_or_default();
        let after = if screen.is_empty() {
            None
        } else {
            io.scroll_info(pane_id).ok()
        };
        let after = after?;
        if after.offset_from_bottom != 0
            || after.max_offset_from_bottom != before.max_offset_from_bottom
        {
            return None;
        }
        let context = omp_status_context(&screen);
        self.entries
            .retain(|_, entry| now_ms.saturating_sub(entry.at) < OMP_STATUS_TTL_MS);
        self.entries.insert(
            pane_id.to_string(),
            CacheEntry {
                at: now_ms,
                history: before.max_offset_from_bottom,
                context,
            },
        );
        context
    }

    /// Clears all cached entries.
    pub fn clear(&mut self) {
        self.entries.clear();
    }
}
