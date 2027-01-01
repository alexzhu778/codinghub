//! Port of `work/ovis/server/paste.ts` (and `imageType` from `server/codex-images.ts`).

use std::fs::{self, OpenOptions};
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::js_blank::js_trim;
use crate::types::HerdrError;

/// Largest file a pane takes as an attachment (`MAX_ATTACHMENT_BYTES` = 32 MiB).
pub const MAX_IMAGE_BYTES: usize = 32 * 1024 * 1024;

/// Maximum base64-encoded byte length for a payload of `bytes` raw bytes.
#[must_use]
pub const fn encoded_bytes(bytes: usize) -> usize {
    bytes.div_ceil(3) * 4 + 4
}

pub const ENVELOPE_ALLOWANCE: usize = 1024 * 1024;

pub const MAX_IMAGE_BODY_BYTES: usize = encoded_bytes(MAX_IMAGE_BYTES) + ENVELOPE_ALLOWANCE;

/// Error returned for invalid, empty, or oversized pasted images (`PasteImageError`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{message}")]
pub struct PasteImageError {
    pub code: String,
    pub message: String,
    pub status: u16,
}

impl PasteImageError {
    #[must_use]
    pub fn new(code: impl Into<String>, message: impl Into<String>, status: u16) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            status,
        }
    }

    #[must_use]
    pub fn too_large(max_bytes: usize) -> Self {
        Self::new(
            "image_too_large",
            format!("file exceeds {max_bytes} bytes"),
            413,
        )
    }
}

/// Error returned by `save_pane_image`, distinguishing validation, herdr lookup, and I/O failures.
#[derive(Debug, thiserror::Error)]
pub enum SavePaneImageError {
    #[error(transparent)]
    Validation(#[from] PasteImageError),
    #[error(transparent)]
    Herdr(#[from] HerdrError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Injectable environment for paste directory resolution and filesystem operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasteEnv {
    pub ovis_paste_dir: Option<String>,
    pub home_dir: PathBuf,
    pub tmp_dir: PathBuf,
    pub current_dir: PathBuf,
}

impl PasteEnv {
    #[must_use]
    pub fn from_system() -> Self {
        let ovis_paste_dir = std::env::var("OVIS_PASTE_DIR").ok();
        let home_dir = std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("/"));
        let tmp_dir = std::env::temp_dir();
        let current_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
        Self {
            ovis_paste_dir,
            home_dir,
            tmp_dir,
            current_dir,
        }
    }

    #[must_use]
    pub fn override_trimmed(&self) -> &str {
        self.ovis_paste_dir.as_deref().map(js_trim).unwrap_or("")
    }
}

/// Sniffs raster image MIME type by magic bytes (`imageType` in `server/codex-images.ts`).
#[must_use]
pub fn image_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if bytes.starts_with(b"\xff\xd8\xff") {
        return Some("image/jpeg");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

/// Maps a supported raster MIME type to its file extension.
#[must_use]
pub fn extension_for_content_type(content_type: &str) -> Option<&'static str> {
    match content_type {
        "image/png" => Some("png"),
        "image/jpeg" => Some("jpg"),
        "image/gif" => Some("gif"),
        "image/webp" => Some("webp"),
        _ => None,
    }
}

/// Mirrors `readImageBody(request, maxBytes)` in `server/paste.ts`.
pub fn read_image_body(
    content_length: Option<&str>,
    chunks: &[&[u8]],
    max_bytes: usize,
) -> Result<String, PasteImageError> {
    let most = encoded_bytes(max_bytes) + ENVELOPE_ALLOWANCE;
    if let Some(raw_len) = content_length
        && let Some(announced) = parse_js_number(raw_len)
        && announced.is_finite()
        && announced > most as f64
    {
        return Err(PasteImageError::too_large(max_bytes));
    }
    let mut total: usize = 0;
    let mut buf = Vec::new();
    for chunk in chunks {
        total = total.saturating_add(chunk.len());
        if total > most {
            return Err(PasteImageError::too_large(max_bytes));
        }
        buf.extend_from_slice(chunk);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn parse_js_number(raw: &str) -> Option<f64> {
    let trimmed = js_trim(raw);
    if trimmed.is_empty() {
        return Some(0.0);
    }
    trimmed.parse::<f64>().ok()
}

/// Sanitizes an uploaded filename into `(base, extension)` matching `storedName` in `server/paste.ts`.
#[must_use]
pub fn stored_name(name: Option<&str>) -> (String, String) {
    let raw = name.unwrap_or("");
    let mut replaced = String::with_capacity(raw.len());
    let mut in_bad_run = false;
    for ch in raw.chars() {
        let allowed = ch.is_alphabetic() || ch.is_numeric() || matches!(ch, '.' | '_' | '-');
        if allowed {
            in_bad_run = false;
            replaced.push(ch);
        } else if !in_bad_run {
            in_bad_run = true;
            replaced.push('_');
        }
    }
    let stripped = replaced.trim_start_matches(['.', '_']);
    // JS `.slice(-80)` keeps at most the last 80 UTF-16 code units.
    let clean = slice_last_utf16(stripped, 80);

    let dot = clean.rfind('.');
    let (raw_base, raw_ext) = match dot {
        Some(idx) if idx > 0 => (&clean[..idx], clean[idx + 1..].to_lowercase()),
        _ => (clean, String::new()),
    };
    let base = if raw_base.is_empty() {
        "file".to_string()
    } else {
        raw_base.to_string()
    };
    let valid_ext = !raw_ext.is_empty()
        && raw_ext.len() <= 10
        && raw_ext
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    let extension = if valid_ext {
        raw_ext
    } else {
        "bin".to_string()
    };
    (base, extension)
}

fn slice_last_utf16(s: &str, max_units: usize) -> &str {
    let mut units = 0usize;
    for (idx, ch) in s.char_indices().rev() {
        let u = ch.len_utf16();
        if units + u > max_units {
            return &s[idx + ch.len_utf8()..];
        }
        units += u;
    }
    s
}

/// Lexically resolves a POSIX path like Node's `path.resolve(base, target)`.
fn resolve_posix(base: &Path, target: &str) -> PathBuf {
    let combined = if target.is_empty() {
        base.to_string_lossy().into_owned()
    } else if target.starts_with('/') {
        target.to_string()
    } else {
        let b = base.to_string_lossy();
        if b.ends_with('/') {
            format!("{b}{target}")
        } else {
            format!("{b}/{target}")
        }
    };
    normalize_posix(&combined, true)
}

fn normalize_posix(raw: &str, force_abs: bool) -> PathBuf {
    let is_abs = force_abs || raw.starts_with('/');
    let mut stack: Vec<&str> = Vec::new();
    for part in raw.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if let Some(last) = stack.last()
                    && *last != ".."
                {
                    stack.pop();
                } else if !is_abs {
                    stack.push("..");
                }
            }
            other => stack.push(other),
        }
    }
    let joined = stack.join("/");
    if is_abs {
        PathBuf::from(format!("/{joined}"))
    } else if joined.is_empty() {
        PathBuf::from(".")
    } else {
        PathBuf::from(joined)
    }
}

fn join_posix(parts: &[&str]) -> PathBuf {
    let mut combined = String::new();
    for (i, part) in parts.iter().enumerate() {
        if i > 0 && !combined.ends_with('/') {
            combined.push('/');
        }
        combined.push_str(part);
    }
    normalize_posix(&combined, combined.starts_with('/'))
}

/// Mirrors `pasteDirectory(cwd)` in `server/paste.ts`.
#[must_use]
pub fn paste_directory(cwd: Option<&str>, env: &PasteEnv) -> PathBuf {
    let override_str = env.override_trimmed();
    if !override_str.is_empty() {
        if override_str == "~" {
            return resolve_posix(&env.home_dir, "");
        }
        if let Some(after_tilde) = override_str.strip_prefix('~')
            && (after_tilde.starts_with('/') || after_tilde.starts_with('\\'))
        {
            let rest = after_tilde.trim_start_matches(['/', '\\']);
            return resolve_posix(&env.home_dir, rest);
        }
        return resolve_posix(&env.current_dir, override_str);
    }
    match cwd {
        Some(dir) => join_posix(&[dir, ".ovis"]),
        None => {
            let tmp = env.tmp_dir.to_string_lossy();
            join_posix(&[&tmp, "ovis", ".ovis"])
        }
    }
}

/// Mirrors `pasteDirectoryForAll()` in `server/paste.ts`.
#[must_use]
pub fn paste_directory_for_all(env: &PasteEnv) -> Option<PathBuf> {
    if env.override_trimmed().is_empty() {
        None
    } else {
        Some(paste_directory(None, env))
    }
}

/// Mirrors `preparePasteDirectory(cwd)` in `server/paste.ts`.
pub fn prepare_paste_directory(
    cwd: Option<&str>,
    env: &PasteEnv,
) -> Result<PathBuf, std::io::Error> {
    let directory = paste_directory(cwd, env);
    fs::create_dir_all(&directory)?;
    if env.override_trimmed().is_empty()
        && !fs::symlink_metadata(&directory)?.file_type().is_symlink()
    {
        let gitignore_path = directory.join(".gitignore");
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);
        match opts.open(&gitignore_path) {
            Ok(mut file) => {
                file.write_all(b"*\n")?;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }
    Ok(directory)
}

/// Options for `pasted_image`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PastedImageOptions {
    pub content_type: String,
    pub data_base64: String,
    pub name: Option<String>,
}

/// Validated pasted image bytes and generated unique filename.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PastedImage {
    pub data: Vec<u8>,
    pub name: String,
}

/// Decodes base64 leniently like Node's `Buffer.from(input, "base64")`:
/// ignores non-base64 characters (whitespace, etc.), stops at `=`, handles unpadded tails.
#[must_use]
pub fn decode_node_base64(input: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity((input.len() / 4) * 3);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for b in input.bytes() {
        if b == b'=' {
            break;
        }
        let val = match b {
            b'A'..=b'Z' => (b - b'A') as u32,
            b'a'..=b'z' => (b - b'a' + 26) as u32,
            b'0'..=b'9' => (b - b'0' + 52) as u32,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => continue,
        };
        buf = (buf << 6) | val;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    out
}

static UNIQUE_SEQ: AtomicU64 = AtomicU64::new(1);

fn default_unique_parts() -> (String, String) {
    let seq = UNIQUE_SEQ.fetch_add(1, Ordering::Relaxed);
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (year, month, day, hour, minute, second) = unix_secs_to_utc(secs);
    let stamp = format!("{year:04}{month:02}{day:02}-{hour:02}{minute:02}{second:02}");
    let mut hasher = Sha256::new();
    hasher.update(secs.to_le_bytes());
    hasher.update(seq.to_le_bytes());
    hasher.update(std::process::id().to_le_bytes());
    let digest = hasher.finalize();
    let hex = format!(
        "{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3]
    );
    (stamp, hex)
}

fn unix_secs_to_utc(secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = (rem / 3_600) as u32;
    let minute = ((rem % 3_600) / 60) as u32;
    let second = (rem % 60) as u32;
    // Howard Hinnant's civil_from_days algorithm.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let year = if m <= 2 { y + 1 } else { y };
    (year, m, d, hour, minute, second)
}

/// Mirrors `pastedImage(options, maxBytes)` with injectable `stamp` and `uuid_prefix`.
pub fn pasted_image_with_id(
    options: &PastedImageOptions,
    max_bytes: usize,
    stamp: &str,
    uuid_prefix: &str,
) -> Result<PastedImage, PasteImageError> {
    let raster_claim = extension_for_content_type(&options.content_type).is_some();
    let named = if raster_claim {
        None
    } else {
        Some(stored_name(options.name.as_deref()))
    };
    if options.data_base64.len() > encoded_bytes(max_bytes) {
        return Err(PasteImageError::too_large(max_bytes));
    }
    let data = decode_node_base64(&options.data_base64);
    if data.is_empty() {
        return Err(PasteImageError::new("empty_image", "file is empty", 400));
    }
    if data.len() > max_bytes {
        return Err(PasteImageError::too_large(max_bytes));
    }
    let image_ext = if raster_claim {
        match image_type(&data).and_then(extension_for_content_type) {
            Some(ext) => Some(ext),
            None => {
                return Err(PasteImageError::new(
                    "invalid_image",
                    "file does not contain a supported raster image",
                    400,
                ));
            }
        }
    } else {
        None
    };

    let unique = format!("{stamp}-{uuid_prefix}");
    let name = match (named, image_ext) {
        (None, Some(ext)) => format!("paste-{unique}.{ext}"),
        (Some((base, ext)), _) => format!("{base}-{unique}.{ext}"),
        (None, None) => format!("paste-{unique}.bin"),
    };
    Ok(PastedImage { data, name })
}

/// Mirrors `pastedImage(options, maxBytes = MAX_IMAGE_BYTES)`.
pub fn pasted_image(
    options: &PastedImageOptions,
    max_bytes: usize,
) -> Result<PastedImage, PasteImageError> {
    let (stamp, hex) = default_unique_parts();
    pasted_image_with_id(options, max_bytes, &stamp, &hex)
}

/// Mirrors `pastedImagePath(cwd, image)` in `server/paste.ts`.
#[must_use]
pub fn pasted_image_path(cwd: Option<&str>, image_name: &str, env: &PasteEnv) -> PathBuf {
    paste_directory(cwd, env).join(image_name)
}

/// Mirrors `storePastedImage(cwd, image)` in `server/paste.ts`.
pub fn store_pasted_image(
    cwd: Option<&str>,
    image: &PastedImage,
    env: &PasteEnv,
) -> Result<PathBuf, std::io::Error> {
    let dir = prepare_paste_directory(cwd, env)?;
    if fs::symlink_metadata(&dir)?.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to write pasted image through symlink directory",
        ));
    }
    let path = dir.join(&image.name);
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600).custom_flags(libc_o_nofollow());
    }
    let mut file = opts.open(&path)?;
    file.write_all(&image.data)?;
    Ok(path)
}

#[cfg(unix)]
fn libc_o_nofollow() -> i32 {
    libc::O_NOFOLLOW
}

/// Mirrors `savePaneImage(options)` in `server/paste.ts` with injectable pane lookup and env.
pub fn save_pane_image<F>(
    pane_id: &str,
    options: &PastedImageOptions,
    env: &PasteEnv,
    mut pane_get: F,
) -> Result<PathBuf, SavePaneImageError>
where
    F: FnMut(&str) -> Result<Option<String>, HerdrError>,
{
    let image = pasted_image(options, MAX_IMAGE_BYTES)?;
    let cwd = pane_get(pane_id)?;
    let path = store_pasted_image(cwd.as_deref(), &image, env)?;
    Ok(path)
}

#[cfg(test)]
mod carbon_004_regression {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn store_pasted_image_rejects_symlink_directory() {
        // Carbon 004 #5: must refuse writing through symlink .ovis directory
        let base = std::env::temp_dir().join(format!(
            "ovis-paste-c004-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let outside = base.join("outside");
        let ws = base.join("workspace");
        fs::create_dir_all(&outside).expect("outside");
        fs::create_dir_all(&ws).expect("ws");
        std::os::unix::fs::symlink(&outside, ws.join(".ovis")).expect("symlink");
        let img = PastedImage {
            data: vec![0x89, 0x50, 0x4E, 0x47],
            name: "pasted-test.png".to_string(),
        };
        let env = PasteEnv {
            ovis_paste_dir: None,
            home_dir: base.clone(),
            tmp_dir: base.clone(),
            current_dir: ws.clone(),
        };
        let err = store_pasted_image(ws.to_str(), &img, &env).expect_err("must reject symlink dir");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(!outside.join("pasted-test.png").exists());
        let _ = fs::remove_dir_all(&base);
    }
}
