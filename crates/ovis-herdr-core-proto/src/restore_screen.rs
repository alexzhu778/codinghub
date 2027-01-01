//! `restore_screen` capability detection and atomic config.toml updates.
//!
//! Ported from `server/herdr-core/restore-screen.ts`.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;

use crate::js_blank::js_trim_start;
use crate::pipe::posix_join;

/// Environment map type used by injectable path/config helpers.
pub type EnvMap = BTreeMap<String, String>;

/// Returns `true` if `version` satisfies Bun's semver range `>=0.1.23`.
///
/// Mirrors `Bun.semver.satisfies(version, ">=0.1.23")`:
/// - Leading ASCII whitespace, `=`, and lowercase `v` prefixes are skipped.
/// - Requires `major.minor.patch` numeric components.
/// - Any non-empty prerelease tag (`-alpha.1`, `-0`, etc.) returns `false` because
///   the `>=0.1.23` comparator has no prerelease tag.
/// - Optional build metadata (`+build.1`) is validated (`[A-Za-z0-9.-]*`) and ignored.
#[must_use]
pub fn restore_screen_supported(version: &str) -> bool {
    let Some((major, minor, patch, has_prerelease)) = parse_bun_semver(version) else {
        return false;
    };
    if has_prerelease {
        return false;
    }
    (major, minor, patch) >= (0, 1, 23)
}

fn parse_bun_semver(input: &str) -> Option<(u64, u64, u64, bool)> {
    let bytes = input.as_bytes();
    let mut i = 0usize;
    let is_ascii_ws = |b: u8| matches!(b, b' ' | b'\t' | b'\r' | b'\n');

    while i < bytes.len() && (is_ascii_ws(bytes[i]) || bytes[i] == b'=' || bytes[i] == b'v') {
        i += 1;
    }

    let (major, next) = parse_u64_digits(bytes, i)?;
    i = next;
    if i >= bytes.len() || bytes[i] != b'.' {
        return None;
    }
    i += 1;

    let (minor, next) = parse_u64_digits(bytes, i)?;
    i = next;
    if i >= bytes.len() || bytes[i] != b'.' {
        return None;
    }
    i += 1;

    let (patch, next) = parse_u64_digits(bytes, i)?;
    i = next;

    let mut has_prerelease = false;
    if i < bytes.len() && bytes[i] == b'-' {
        i += 1;
        let pre_start = i;
        while i < bytes.len()
            && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'.' || bytes[i] == b'-')
        {
            i += 1;
        }
        if i > pre_start {
            has_prerelease = true;
        }
    }

    if i < bytes.len() && bytes[i] == b'+' {
        i += 1;
        while i < bytes.len()
            && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'.' || bytes[i] == b'-')
        {
            i += 1;
        }
    }

    while i < bytes.len() && is_ascii_ws(bytes[i]) {
        i += 1;
    }

    if i != bytes.len() {
        return None;
    }

    Some((major, minor, patch, has_prerelease))
}

fn parse_u64_digits(bytes: &[u8], start: usize) -> Option<(u64, usize)> {
    let mut i = start;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == start {
        return None;
    }
    let slice = std::str::from_utf8(&bytes[start..i]).ok()?;
    let value = slice.parse::<u64>().ok()?;
    Some((value, i))
}

/// Returns hc's settings file path: `<XDG_CONFIG_HOME or <HOME or fallback_home>/.config>/herdr-core/config.toml`.
#[must_use]
pub fn hc_config_path(env: &EnvMap, fallback_home: &str) -> String {
    let xdg = env.get("XDG_CONFIG_HOME").map(String::as_str).unwrap_or("");
    let config_root = if !xdg.is_empty() {
        xdg.to_owned()
    } else {
        let home = env.get("HOME").map(String::as_str).unwrap_or("");
        let base = if !home.is_empty() {
            home
        } else {
            fallback_home
        };
        posix_join(&[base, ".config"])
    };
    posix_join(&[&config_root, "herdr-core", "config.toml"])
}

fn is_table_line(line: &str) -> bool {
    js_trim_start(line).starts_with('[')
}

fn is_restore_screen_key_line(line: &str) -> bool {
    let trimmed = js_trim_start(line);
    let rest = trimmed
        .strip_prefix("restore_screen")
        .or_else(|| trimmed.strip_prefix("\"restore_screen\""))
        .or_else(|| trimmed.strip_prefix("'restore_screen'"));
    matches!(rest, Some(r) if js_trim_start(r).starts_with('='))
}

/// Returns `text` with its top-level `restore_screen` key set to `on`.
///
/// Replaces the first matching top-level key before any `[table]` header, or prepends
/// `restore_screen = true\n` when `on` is `true` and no top-level key exists. When `on` is
/// `false` and no top-level key exists, `text` is returned unchanged.
#[must_use]
pub fn with_restore_screen(text: &str, on: bool) -> String {
    let mut lines: Vec<String> = text.split('\n').map(str::to_owned).collect();
    let table_idx = lines
        .iter()
        .position(|line| is_table_line(line))
        .unwrap_or(lines.len());
    if let Some(at) = lines[..table_idx]
        .iter()
        .position(|line| is_restore_screen_key_line(line))
    {
        lines[at] = format!("restore_screen = {on}");
        return lines.join("\n");
    }
    if !on {
        return text.to_owned();
    }
    format!("restore_screen = true\n{text}")
}

/// Atomically writes `restore_screen = <on>` into hc's config file at `path` if it differs.
///
/// Missing files are treated as empty; parent directories are created with mode `0o700` on Unix.
/// Returns `Ok(true)` if the file was written/updated, `Ok(false)` if unchanged.
pub fn write_restore_screen(path: &Path, on: bool) -> io::Result<bool> {
    let text = match fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(err) if err.kind() == io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(err),
    };
    let next = with_restore_screen(&text, on);
    if next == text {
        return Ok(false);
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        create_dir_all_private(parent)?;
    }
    let partial = format!("{}.ovis-{}", path.display(), std::process::id());
    fs::write(&partial, next.as_bytes())?;
    fs::rename(&partial, path)?;
    Ok(true)
}

fn create_dir_all_private(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir)
    }
}
