//! Core socket path resolution, TOML `socket` extraction, and test-session isolation rules.
//!
//! Ported from `server/herdr-core/core-socket.ts` (plus helpers from `server/user-home.ts`,
//! `server/herdr/test-session.ts`, and `server/herdr-sidebar.ts`).

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::js_blank::js_trim;
use crate::pipe::{Platform, posix_basename, posix_join, posix_normalize, win32_normalize};
use crate::restore_screen::EnvMap;

/// Maximum config.toml size read by `read_configured_socket` (1 MiB, matching `herdr-sidebar.ts`).
pub const MAX_CONFIG_BYTES: u64 = 1024 * 1024;

/// Controls how `/run/user/<uid>` is resolved when `XDG_RUNTIME_DIR` is not set.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum UserRuntimeDir {
    /// Probe `/run/user/<uid>` on Unix; returns `None` on non-Unix or if the directory doesn't exist.
    #[default]
    Auto,
    /// Explicitly treat `/run/user/<uid>` as unavailable (forces fallback to state dir).
    None,
    /// Explicitly inject a runtime directory path (for deterministic testing).
    Path(String),
}

/// Injectable options for [`core_socket`].
#[derive(Debug, Clone, Default)]
pub struct CoreSocketOptions {
    pub env: EnvMap,
    pub home: Option<String>,
    pub platform: Option<Platform>,
    pub user_runtime_dir: UserRuntimeDir,
    /// Fallback OS home directory when `home` is `None` and `platform == Platform::Win32`.
    pub os_homedir: Option<String>,
}

/// Resolved core socket endpoint and whether its socket path currently exists on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoreSocket {
    pub session: String,
    pub path: String,
    /// Whether the socket file exists on disk (never connects).
    pub running: bool,
}

/// Returns the home directory from `env` alone (`USERPROFILE || HOME` on Windows, `HOME` elsewhere).
#[must_use]
pub fn environment_home(env: &EnvMap, platform: Platform) -> String {
    if platform.is_win32()
        && let Some(up) = env.get("USERPROFILE")
        && !up.is_empty()
    {
        return up.clone();
    }
    env.get("HOME").cloned().unwrap_or_default()
}

/// Returns the user's home directory, falling back to `os_homedir` only on Windows.
#[must_use]
pub fn user_home(env: &EnvMap, platform: Platform, os_homedir: &str) -> String {
    let from_env = environment_home(env, platform);
    if !from_env.is_empty() {
        return from_env;
    }
    if platform.is_win32() {
        os_homedir.to_owned()
    } else {
        String::new()
    }
}

/// Resolves where the herdr-core of this environment listens, matching `server/herdr-core/core-socket.ts`.
#[must_use]
pub fn core_socket(options: &CoreSocketOptions) -> CoreSocket {
    let env = &options.env;
    let platform = options.platform.unwrap_or_else(Platform::current);
    let fallback_os_home = options.os_homedir.as_deref().unwrap_or("");
    let home = options
        .home
        .clone()
        .unwrap_or_else(|| user_home(env, platform, fallback_os_home));

    let session = env
        .get("HC_SESSION")
        .map(|s| js_trim(s))
        .filter(|s| !s.is_empty())
        .unwrap_or("default")
        .to_owned();

    let xdg_config = env.get("XDG_CONFIG_HOME").map(String::as_str).unwrap_or("");
    let config_root = if !xdg_config.is_empty() {
        xdg_config.to_owned()
    } else {
        posix_join(&[&home, ".config"])
    };
    let config_path = posix_join(&[&config_root, "herdr-core", "config.toml"]);

    let xdg_state = env.get("XDG_STATE_HOME").map(String::as_str).unwrap_or("");
    let state_root = if !xdg_state.is_empty() {
        xdg_state.to_owned()
    } else {
        posix_join(&[&home, ".local", "state"])
    };
    let state_dir = posix_join(&[&state_root, "herdr-core", &session]);

    let path = env
        .get("HC_SOCKET")
        .filter(|s| !s.is_empty())
        .cloned()
        .or_else(|| read_configured_socket(Path::new(&config_path)))
        .unwrap_or_else(|| default_socket(env, platform, &session, &state_dir, options));

    let running = path_exists(&path);
    CoreSocket {
        session,
        path,
        running,
    }
}

fn default_socket(
    env: &EnvMap,
    platform: Platform,
    session: &str,
    state_dir: &str,
    options: &CoreSocketOptions,
) -> String {
    if platform.is_win32() {
        let user: String = env
            .get("USERNAME")
            .map(|u| u.chars().filter(char::is_ascii_alphanumeric).collect())
            .unwrap_or_default();
        return format!(r"\\.\pipe\herdr-core-{user}-{session}.sock");
    }
    match runtime_dir(env, options) {
        Some(run) => posix_join(&[&run, "herdr-core", &format!("{session}.sock")]),
        None => posix_join(&[state_dir, &format!("{session}.sock")]),
    }
}

fn runtime_dir(env: &EnvMap, options: &CoreSocketOptions) -> Option<String> {
    if let Some(xdg) = env.get("XDG_RUNTIME_DIR")
        && !xdg.is_empty()
    {
        return Some(xdg.clone());
    }
    match &options.user_runtime_dir {
        UserRuntimeDir::Path(dir) => Some(dir.clone()),
        UserRuntimeDir::None => None,
        UserRuntimeDir::Auto => detect_unix_user_runtime_dir(),
    }
}

#[cfg(unix)]
fn detect_unix_user_runtime_dir() -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let uid = fs::metadata("/proc/self").ok()?.uid();
    let dir = format!("/run/user/{uid}");
    match fs::metadata(&dir) {
        Ok(meta) if meta.is_dir() => Some(dir),
        _ => None,
    }
}

#[cfg(not(unix))]
fn detect_unix_user_runtime_dir() -> Option<String> {
    None
}

fn path_exists(path: &str) -> bool {
    match fs::metadata(path) {
        Ok(_) => true,
        Err(err) => err.kind() == io::ErrorKind::ResourceBusy || err.raw_os_error() == Some(16),
    }
}

/// Validates a plain session name: 1..=64 chars of `[A-Za-z0-9_.-]`, excluding `"."` and `".."`.
#[must_use]
pub fn plain_session(session: &str) -> Option<&str> {
    if session.is_empty() || session.len() > 64 || session == "." || session == ".." {
        return None;
    }
    if session
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    {
        Some(session)
    } else {
        None
    }
}

/// Returns `true` when `HERDR_TEST_SESSION` is set and neither `OVIS_ALLOW_LIVE_HERDR=1`
/// nor `HERDR_TEST_LIVE=1` is set.
#[must_use]
pub fn live_sessions_refused(env: &EnvMap) -> bool {
    let has_test = env.get("HERDR_TEST_SESSION").is_some_and(|v| !v.is_empty());
    let allow_live = env.get("OVIS_ALLOW_LIVE_HERDR").map(String::as_str) == Some("1");
    let test_live = env.get("HERDR_TEST_LIVE").map(String::as_str) == Some("1");
    has_test && !allow_live && !test_live
}

/// Canonicalizes a socket path for equality comparison across symlinks / Windows pipe case.
#[must_use]
pub fn same_socket(path: &str, platform: Platform) -> String {
    let cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "/".to_owned());
    same_socket_with_cwd(path, platform, &cwd)
}

/// Deterministic variant of [`same_socket`] with an explicit `cwd`.
#[must_use]
pub fn same_socket_with_cwd(path: &str, platform: Platform, cwd: &str) -> String {
    if platform.is_win32() {
        let stripped = strip_pipe_prefix_ci(path);
        return win32_normalize(stripped).to_lowercase();
    }
    let absolute = if path.starts_with('/') {
        posix_normalize(path)
    } else {
        posix_join(&[cwd, path])
    };
    let dir = posix_dirname(&absolute);
    let base = posix_basename(&absolute);
    match fs::canonicalize(dir) {
        Ok(real_dir) => posix_join(&[&real_dir.to_string_lossy(), base]),
        Err(_) => absolute,
    }
}

fn strip_pipe_prefix_ci(path: &str) -> &str {
    const PREFIX: &str = r"\\.\pipe\";
    if path
        .as_bytes()
        .get(..PREFIX.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(PREFIX.as_bytes()))
    {
        &path[PREFIX.len()..]
    } else {
        path
    }
}

fn posix_dirname(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return "/";
    }
    match trimmed.rfind('/') {
        Some(0) => "/",
        Some(idx) => &trimmed[..idx],
        None => ".",
    }
}

/// Returns `true` if `env` resolves to the user's default core socket (matching `userCore(env)`).
#[must_use]
pub fn is_user_core(
    env: &EnvMap,
    process_env: &EnvMap,
    os_homedir: &str,
    platform: Platform,
    user_runtime_dir: UserRuntimeDir,
    cwd: &str,
) -> bool {
    let mut unnamed = process_env.clone();
    unnamed.remove("HC_SOCKET");
    unnamed.remove("HC_SESSION");

    let default_from_env = core_socket(&CoreSocketOptions {
        env: unnamed.clone(),
        home: None,
        platform: Some(platform),
        user_runtime_dir: user_runtime_dir.clone(),
        os_homedir: Some(os_homedir.to_owned()),
    })
    .path;

    let default_from_home = core_socket(&CoreSocketOptions {
        env: unnamed,
        home: Some(os_homedir.to_owned()),
        platform: Some(platform),
        user_runtime_dir: user_runtime_dir.clone(),
        os_homedir: Some(os_homedir.to_owned()),
    })
    .path;

    let candidate = core_socket(&CoreSocketOptions {
        env: env.clone(),
        home: None,
        platform: Some(platform),
        user_runtime_dir,
        os_homedir: Some(os_homedir.to_owned()),
    })
    .path;

    let cand_norm = same_socket_with_cwd(&candidate, platform, cwd);
    cand_norm == same_socket_with_cwd(&default_from_env, platform, cwd)
        || cand_norm == same_socket_with_cwd(&default_from_home, platform, cwd)
}

/// Strips line-start UTF-8 BOM (`\u{FEFF}`) outside quoted TOML strings, matching `normalizeConfigBom`.
#[must_use]
pub fn normalize_config_bom(text: &str) -> String {
    let mut quote: Option<&'static str> = None;
    let mut out_lines: Vec<String> = Vec::new();

    for line in text.split('\n') {
        let normalized = if quote.is_none() {
            line.strip_prefix('\u{FEFF}').unwrap_or(line)
        } else {
            line
        };
        let bytes = normalized.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            let b = bytes[i];
            match quote {
                None => {
                    if b == b'#' {
                        break;
                    }
                    if b == b'"' || b == b'\'' {
                        let triple = if b == b'"' { "\"\"\"" } else { "'''" };
                        let single = if b == b'"' { "\"" } else { "'" };
                        let q = if bytes[i..].starts_with(triple.as_bytes()) {
                            triple
                        } else {
                            single
                        };
                        quote = Some(q);
                        i += q.len();
                    } else {
                        i += 1;
                    }
                }
                Some(q) => {
                    if q.as_bytes()[0] == b'"' && b == b'\\' {
                        i = (i + 2).min(bytes.len());
                    } else if bytes[i..].starts_with(q.as_bytes()) {
                        i += q.len();
                        if q.len() == 3 {
                            let qb = q.as_bytes()[0];
                            while i < bytes.len() && bytes[i] == qb {
                                i += 1;
                            }
                        }
                        quote = None;
                    } else {
                        i += 1;
                    }
                }
            }
        }
        if let Some(q) = quote
            && q.len() == 1
        {
            quote = None;
        }
        out_lines.push(normalized.to_owned());
    }
    out_lines.join("\n")
}

/// Reads the top-level `socket` string from `config.toml`, returning `None` if the file is missing,
/// not a regular file, larger than [`MAX_CONFIG_BYTES`], grows while reading, or does not set a
/// non-empty top-level `socket` string.
#[must_use]
pub fn read_configured_socket(config_path: &Path) -> Option<String> {
    let pre_meta = fs::metadata(config_path).ok()?;
    if !pre_meta.is_file() || pre_meta.len() > MAX_CONFIG_BYTES {
        return None;
    }
    let mut file = File::open(config_path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_CONFIG_BYTES {
        return None;
    }
    let expected_len = usize::try_from(meta.len()).ok()?;
    let mut buf = Vec::with_capacity(expected_len.saturating_add(1));
    let mut limited = file.by_ref().take(meta.len().saturating_add(1));
    limited.read_to_end(&mut buf).ok()?;
    if buf.len() > expected_len {
        return None;
    }
    let text = String::from_utf8(buf).ok()?;
    parse_top_level_socket_toml(&normalize_config_bom(&text))
}

/// Extracts the top-level `socket = "..."` / `socket = '...'` value from TOML text.
#[must_use]
pub fn parse_top_level_socket_toml(text: &str) -> Option<String> {
    let mut in_table = false;
    let mut socket: Option<String> = None;
    let lines: Vec<&str> = text.split('\n').collect();
    let mut idx = 0usize;

    while idx < lines.len() {
        let raw = lines[idx].trim_end_matches('\r');
        let trimmed = raw.trim_start_matches([' ', '\t']);
        idx += 1;

        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('[') {
            in_table = true;
            continue;
        }
        if in_table {
            continue;
        }

        let (key_raw, val_raw) = split_toml_key_value(trimmed)?;
        let key = unquote_toml_key(key_raw.trim_matches([' ', '\t']))?;
        let val_trimmed = val_raw.trim_start_matches([' ', '\t']);
        if key == "socket" {
            let parsed = parse_toml_string_value(val_trimmed, &lines, &mut idx)?;
            if !parsed.is_empty() {
                socket = Some(parsed);
            } else {
                socket = None;
            }
        }
    }

    socket
}

fn split_toml_key_value(line: &str) -> Option<(&str, &str)> {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    let mut in_quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match in_quote {
            None => {
                if b == b'=' {
                    return Some((&line[..i], &line[i + 1..]));
                }
                if b == b'"' || b == b'\'' {
                    in_quote = Some(b);
                } else if b == b'#' {
                    return None;
                }
            }
            Some(q) => {
                if q == b'"' && b == b'\\' {
                    i += 1;
                } else if b == q {
                    in_quote = None;
                }
            }
        }
        i += 1;
    }
    None
}

fn unquote_toml_key(raw: &str) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    if raw.starts_with('"') && raw.ends_with('"') && raw.len() >= 2 {
        parse_basic_string_body(&raw[1..raw.len() - 1])
    } else if raw.starts_with('\'') && raw.ends_with('\'') && raw.len() >= 2 {
        Some(raw[1..raw.len() - 1].to_owned())
    } else if raw
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        Some(raw.to_owned())
    } else {
        None
    }
}

fn parse_toml_string_value(val: &str, lines: &[&str], idx: &mut usize) -> Option<String> {
    if let Some(after) = val.strip_prefix("\"\"\"") {
        return parse_multiline_string(after, "\"\"\"", true, lines, idx);
    }
    if let Some(after) = val.strip_prefix("'''") {
        return parse_multiline_string(after, "'''", false, lines, idx);
    }
    if let Some(after) = val.strip_prefix('"') {
        let mut i = 0usize;
        let bytes = after.as_bytes();
        while i < bytes.len() {
            if bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i] == b'"' {
                let trailing = after[i + 1..].trim_start_matches([' ', '\t']);
                if !trailing.is_empty() && !trailing.starts_with('#') {
                    return None;
                }
                return parse_basic_string_body(&after[..i]);
            }
            i += 1;
        }
        return None;
    }
    if let Some(after) = val.strip_prefix('\'') {
        let end = after.find('\'')?;
        let trailing = after[end + 1..].trim_start_matches([' ', '\t']);
        if !trailing.is_empty() && !trailing.starts_with('#') {
            return None;
        }
        return Some(after[..end].to_owned());
    }
    None
}

fn parse_multiline_string(
    first_rest: &str,
    delim: &str,
    unescape: bool,
    lines: &[&str],
    idx: &mut usize,
) -> Option<String> {
    let mut acc = String::new();
    let mut cur = first_rest.to_owned();
    let mut first = true;
    loop {
        if let Some(pos) = cur.find(delim) {
            let chunk = &cur[..pos];
            if first && chunk.is_empty() && acc.is_empty() {
                // empty multiline on same line
            } else {
                acc.push_str(chunk);
            }
            let trailing = cur[pos + 3..].trim_start_matches([' ', '\t']);
            if !trailing.is_empty() && !trailing.starts_with('#') {
                return None;
            }
            let body = acc.strip_prefix('\n').unwrap_or(&acc);
            return if unescape {
                parse_basic_string_body(body)
            } else {
                Some(body.to_owned())
            };
        }
        if !(first && cur.is_empty()) {
            acc.push_str(&cur);
            acc.push('\n');
        }
        first = false;
        if *idx >= lines.len() {
            return None;
        }
        cur = lines[*idx].trim_end_matches('\r').to_owned();
        *idx += 1;
    }
}

fn parse_basic_string_body(raw: &str) -> Option<String> {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next()? {
            'b' => out.push('\u{0008}'),
            't' => out.push('\t'),
            'n' => out.push('\n'),
            'f' => out.push('\u{000C}'),
            'r' => out.push('\r'),
            '"' => out.push('"'),
            '\\' => out.push('\\'),
            'u' => {
                let hex: String = chars.by_ref().take(4).collect();
                if hex.len() != 4 {
                    return None;
                }
                let code = u32::from_str_radix(&hex, 16).ok()?;
                out.push(char::from_u32(code)?);
            }
            'U' => {
                let hex: String = chars.by_ref().take(8).collect();
                if hex.len() != 8 {
                    return None;
                }
                let code = u32::from_str_radix(&hex, 16).ok()?;
                out.push(char::from_u32(code)?);
            }
            _ => return None,
        }
    }
    Some(out)
}

#[cfg(test)]
mod carbon_004_regression {
    use super::*;

    #[test]
    fn strip_pipe_prefix_ci_does_not_panic_on_multibyte_utf8() {
        // Carbon 004 #2: byte index 9 inside '中' must not panic
        let _ = same_socket_with_cwd("a中中中中", Platform::Win32, r"C:\");
    }
}
