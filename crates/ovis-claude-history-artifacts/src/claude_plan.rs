//! Port of `server/claude-plan.ts`.
//!
//! Reads the plan file behind Claude Code's "Ready to code?" dialog from
//! `<config dir>/plans/<slug>.md`, using the last `"slug"` in the transcript's
//! 1 MiB tail.

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::js_blank::is_js_blank;
use crate::stubs::node_dirname;

pub const TAIL_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudePlanFile {
    pub path: PathBuf,
    pub text: String,
}

fn slug_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r#""slug":"([^"]*)""#).expect("valid regex")
    })
}

fn safe_slug_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"^[a-z0-9]+(?:-[a-z0-9]+)*$").expect("valid regex")
    })
}

/// Read the session's current plan file referenced by the last `"slug"` in the transcript's tail.
#[must_use]
pub fn claude_plan_file(transcript: &Path) -> Option<ClaudePlanFile> {
    let slug = last_slug(transcript)?;
    if !safe_slug_re().is_match(&slug) {
        return None;
    }
    let config_dir = node_dirname(&node_dirname(&node_dirname(transcript)));
    let path = config_dir.join("plans").join(format!("{slug}.md"));
    let text = fs::read_to_string(&path).ok()?;
    if is_js_blank(&text) {
        None
    } else {
        Some(ClaudePlanFile { path, text })
    }
}

/// The last `"slug"` in the transcript's tail: the session's current one.
fn last_slug(transcript: &Path) -> Option<String> {
    let mut file = File::open(transcript).ok()?;
    let size = file.metadata().ok()?.len();
    let length = usize::try_from(size.min(TAIL_BYTES)).ok()?;
    file.seek(SeekFrom::Start(size.saturating_sub(length as u64)))
        .ok()?;
    let mut buf = vec![0u8; length];
    let mut got = 0usize;
    while got < length {
        match file.read(&mut buf[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(_) => return None,
        }
    }
    let tail = String::from_utf8_lossy(&buf[..got]);
    let mut slug: Option<String> = None;
    for caps in slug_re().captures_iter(&tail) {
        if let Some(m) = caps.get(1) {
            slug = Some(m.as_str().to_owned());
        }
    }
    slug
}
