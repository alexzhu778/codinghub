//! Port of `ovis/server/codex-images.ts`.

use std::cell::RefCell;
use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::conversation_shared::{FileIdentity, open_bound, read_bound};
use crate::held_open::{Held, HeldFile, HeldKind, held_open_platform, open_held_directory};
use crate::protocol::ImagePart;

pub const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;
const BLOB_WINDOW: usize = 1024 * 1024;
const OMP_BLOB_TYPES_MAX: usize = 4096;

#[must_use]
fn is_raster_type(media_type: &str) -> bool {
    matches!(
        media_type,
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    )
}

#[must_use]
fn ext_media_type(path: &str) -> Option<&'static str> {
    let ext = Path::new(path).extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

/// Lenient base64 decoder matching Node.js / Bun `Buffer.from(input, "base64")`.
#[must_use]
fn decode_base64_lenient(input: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf = [0u8; 4];
    let mut count = 0usize;
    for b in input.bytes() {
        if b == b'=' {
            break;
        }
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => continue,
        };
        buf[count] = val;
        count += 1;
        if count == 4 {
            out.push((buf[0] << 2) | (buf[1] >> 4));
            out.push((buf[1] << 4) | (buf[2] >> 2));
            out.push((buf[2] << 6) | buf[3]);
            count = 0;
        }
    }
    if count >= 2 {
        out.push((buf[0] << 2) | (buf[1] >> 4));
    }
    if count >= 3 {
        out.push((buf[1] << 4) | (buf[2] >> 2));
    }
    out
}

/// Computes decoded byte length from a base64 string (matching `Math.floor(len * 3 / 4) - pad`).
#[must_use]
pub fn base64_size(data: &str) -> i64 {
    let pad = if data.ends_with("==") {
        2i64
    } else if data.ends_with('=') {
        1i64
    } else {
        0i64
    };
    ((data.len() as i64) * 3) / 4 - pad
}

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

#[must_use]
fn inline_type(
    declared: Option<&str>,
    length: usize,
    head: &str,
    tail: &str,
) -> Option<&'static str> {
    let declared = declared?;
    if !is_raster_type(declared) {
        return None;
    }
    let pad = if tail.ends_with("==") {
        2i64
    } else if tail.ends_with('=') {
        1i64
    } else {
        0i64
    };
    let decoded_len = ((length as i64) * 3) / 4 - pad;
    if decoded_len > MAX_IMAGE_BYTES as i64 {
        return None;
    }
    image_type(&decode_base64_lenient(head))
}

#[must_use]
pub fn inline_image_type(declared: Option<&str>, data: Option<&str>) -> Option<&'static str> {
    let data = data?;
    let head: String = data.chars().take(16).collect();
    let tail = last_two_chars(data);
    inline_type(declared, data.len(), &head, &tail)
}

fn last_two_chars(s: &str) -> String {
    let mut chars: Vec<char> = s.chars().rev().take(2).collect();
    chars.reverse();
    chars.into_iter().collect()
}

/// Incremental scanner for inline base64 image payloads.
#[derive(Debug, Clone, Default)]
pub struct InlinePictureScan {
    head: String,
    head_chars: usize,
    tail: String,
    length: usize,
}

impl InlinePictureScan {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, piece: &str) {
        if self.head_chars < 16 {
            let need = 16 - self.head_chars;
            for ch in piece.chars().take(need) {
                self.head.push(ch);
                self.head_chars += 1;
            }
        }
        let piece_tail = last_two_chars(piece);
        let combined = format!("{}{piece_tail}", self.tail);
        self.tail = last_two_chars(&combined);
        self.length += piece.len();
    }

    #[must_use]
    pub fn media_type(&self, declared: Option<&str>) -> Option<&'static str> {
        inline_type(declared, self.length, &self.head, &self.tail)
    }
}

/// Matches `^data:(image/(?:png|jpeg|gif|webp));base64,` and returns `(media_type, prefix_byte_len)`.
#[must_use]
fn parse_data_image_prefix(s: &str) -> Option<(&'static str, usize)> {
    const PREFIXES: &[(&str, &str)] = &[
        ("data:image/png;base64,", "image/png"),
        ("data:image/jpeg;base64,", "image/jpeg"),
        ("data:image/gif;base64,", "image/gif"),
        ("data:image/webp;base64,", "image/webp"),
    ];
    for &(prefix, media_type) in PREFIXES {
        if s.starts_with(prefix) {
            return Some((media_type, prefix.len()));
        }
    }
    None
}

/// Matches `^data:(image/(?:png|jpeg|gif|webp));base64,([A-Za-z0-9+/]*={0,2})$`.
#[must_use]
fn parse_data_image(s: &str) -> Option<(&'static str, &str)> {
    let (media_type, prefix_len) = parse_data_image_prefix(s)?;
    let body = &s[prefix_len..];
    let bytes = body.as_bytes();
    let mut i = 0usize;
    while i < bytes.len()
        && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'+' || bytes[i] == b'/')
    {
        i += 1;
    }
    let padding = &bytes[i..];
    if padding.len() > 2 || !padding.iter().all(|&b| b == b'=') {
        return None;
    }
    Some((media_type, body))
}

/// Incremental scanner for `data:image/<type>;base64,<data>` URLs.
#[derive(Debug, Clone)]
pub struct DataUrlPictureScan {
    prefix: String,
    declared: Option<&'static str>,
    body: InlinePictureScan,
    padding: usize,
    valid: bool,
}

impl Default for DataUrlPictureScan {
    fn default() -> Self {
        Self::new()
    }
}

impl DataUrlPictureScan {
    #[must_use]
    pub fn new() -> Self {
        Self {
            prefix: String::new(),
            declared: None,
            body: InlinePictureScan::new(),
            padding: 0,
            valid: true,
        }
    }

    pub fn push(&mut self, piece: &str) {
        if !self.valid {
            return;
        }
        let owned_rest: String;
        let rest: &str = if self.declared.is_none() {
            let mut seen = String::with_capacity(self.prefix.len() + piece.len());
            seen.push_str(&self.prefix);
            seen.push_str(piece);
            if let Some((media_type, prefix_len)) = parse_data_image_prefix(&seen) {
                self.declared = Some(media_type);
                self.prefix.clear();
                owned_rest = seen[prefix_len..].to_string();
                &owned_rest
            } else {
                if seen.chars().count() >= 32 {
                    self.valid = false;
                } else {
                    self.prefix = seen;
                }
                return;
            }
        } else {
            piece
        };

        if self.padding > 0 {
            if !rest.bytes().all(|b| b == b'=') || self.padding + rest.len() > 2 {
                self.valid = false;
                return;
            }
            self.padding += rest.len();
        } else {
            let bytes = rest.as_bytes();
            let mut letters = 0usize;
            while letters < bytes.len()
                && (bytes[letters].is_ascii_alphanumeric()
                    || bytes[letters] == b'+'
                    || bytes[letters] == b'/')
            {
                letters += 1;
            }
            let padding = &bytes[letters..];
            if padding.len() > 2 || !padding.iter().all(|&b| b == b'=') {
                self.valid = false;
                return;
            }
            self.padding = padding.len();
        }
        self.body.push(rest);
    }

    #[must_use]
    pub fn media_type(&self) -> Option<&'static str> {
        if self.valid && self.declared.is_some() {
            self.body.media_type(self.declared)
        } else {
            None
        }
    }
}

fn is_lower_hex_64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Extracts the 64-hex-digit digest from `blob:sha256:<digest>` when `declared` is a raster type.
#[must_use]
pub fn omp_blob_digest(declared: Option<&str>, data: Option<&str>) -> Option<String> {
    let declared = declared?;
    let data = data?;
    if !is_raster_type(declared) {
        return None;
    }
    let digest = data.strip_prefix("blob:sha256:")?;
    if is_lower_hex_64(digest) {
        Some(digest.to_string())
    } else {
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobAnchor {
    pub path: PathBuf,
    pub identity: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedImage {
    pub media_type: String,
    pub bytes: Vec<u8>,
}

#[must_use]
fn blob_store_identity(blobs: &Path) -> Option<String> {
    let meta = fs::symlink_metadata(blobs).ok()?;
    if meta.is_dir() {
        Some(format!("{}:{}", meta.dev(), meta.ino()))
    } else {
        None
    }
}

#[must_use]
pub fn omp_blob_anchor(blobs: Option<&Path>) -> Option<BlobAnchor> {
    let blobs = blobs?;
    let identity = blob_store_identity(blobs)?;
    Some(BlobAnchor {
        path: blobs.to_path_buf(),
        identity,
    })
}

thread_local! {
    static BLOB_PLATFORM_OVERRIDE: RefCell<Option<String>> = const { RefCell::new(None) };
    static OMP_BLOB_TYPES: RefCell<IndexMap<String, (String, Option<&'static str>)>> =
        RefCell::new(IndexMap::new());
}

pub fn blob_platform_for_tests(platform: Option<&str>) {
    BLOB_PLATFORM_OVERRIDE.with(|cell| {
        *cell.borrow_mut() = platform.map(ToString::to_string);
    });
}

fn current_blob_platform() -> String {
    BLOB_PLATFORM_OVERRIDE.with(|cell| cell.borrow().clone().unwrap_or_else(|| "linux".to_string()))
}

#[cfg(target_os = "linux")]
fn open_blob(blobs: &Path, digest: &str, checked: &str) -> Option<HeldFile> {
    if !held_open_platform(&current_blob_platform()) {
        return None;
    }
    let store = open_held_directory(blobs).ok()?;
    let stat = store.stat().ok()?;
    if stat.identity != checked {
        return None;
    }
    if !store.is_at(blobs) {
        return None;
    }
    store.open(digest, HeldKind::File).ok()
}

fn sha256_hex_digest(digest: &[u8]) -> String {
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[cfg(target_os = "linux")]
fn read_omp_blob(
    blobs: &Path,
    digest: &str,
    keep: bool,
    anchor: Option<&str>,
) -> Option<(&'static str, Option<Vec<u8>>)> {
    let store = match anchor {
        Some(a) => a.to_string(),
        None => blob_store_identity(blobs)?,
    };
    let blob = open_blob(blobs, digest, &store)?;
    let stat = blob.stat().ok()?;
    let size = usize::try_from(stat.size).ok()?;
    if !stat.file || size == 0 || size > MAX_IMAGE_BYTES {
        return None;
    }
    let mut bytes = if keep { vec![0u8; size] } else { Vec::new() };
    let mut window = if keep {
        Vec::new()
    } else {
        vec![0u8; size.min(BLOB_WINDOW)]
    };
    let mut hasher = Sha256::new();
    let mut detected_type: Option<&'static str> = None;
    let mut at = 0usize;
    while at < size {
        let to_read = BLOB_WINDOW.min(size - at);
        let got = if keep {
            blob.read_at(&mut bytes[at..at + to_read], at as u64).ok()?
        } else {
            blob.read_at(&mut window[..to_read], at as u64).ok()?
        };
        if got == 0 {
            return None;
        }
        let piece = if keep {
            &bytes[at..at + got]
        } else {
            &window[..got]
        };
        if at == 0 {
            detected_type = image_type(piece);
        }
        hasher.update(piece);
        at += got;
    }
    let actual_digest = sha256_hex_digest(&hasher.finalize());
    if actual_digest != digest || blob_store_identity(blobs).as_deref() != Some(store.as_str()) {
        return None;
    }
    let media_type = detected_type?;
    Some((media_type, if keep { Some(bytes) } else { None }))
}

#[cfg(target_os = "linux")]
#[must_use]
pub fn omp_blob_picture(
    blobs: &Path,
    declared: Option<&str>,
    data: Option<&str>,
    anchor: Option<&str>,
) -> Option<ResolvedImage> {
    let digest = omp_blob_digest(declared, data)?;
    let (media_type, bytes) = read_omp_blob(blobs, &digest, true, anchor)?;
    Some(ResolvedImage {
        media_type: media_type.to_string(),
        bytes: bytes?,
    })
}

#[cfg(target_os = "linux")]
#[must_use]
pub fn omp_blob_image_type(
    blobs: &Path,
    declared: Option<&str>,
    data: Option<&str>,
) -> Option<&'static str> {
    let digest = omp_blob_digest(declared, data)?;
    let store = blob_store_identity(blobs)?;
    let stat = fs::symlink_metadata(blobs.join(&digest)).ok()?;
    let mtime_ms = stat.mtime() * 1000 + stat.mtime_nsec() / 1_000_000;
    let file_sig = format!(
        "{store}:{}:{}:{}:{mtime_ms}:{}",
        stat.dev(),
        stat.ino(),
        stat.len(),
        stat.mode()
    );
    let key = format!("{}\0{digest}", blobs.to_string_lossy());
    let cached = OMP_BLOB_TYPES.with(|cell| {
        cell.borrow()
            .get(&key)
            .filter(|(sig, _)| *sig == file_sig)
            .map(|(_, ty)| *ty)
    });
    if let Some(ty) = cached {
        return ty;
    }
    let media_type = read_omp_blob(blobs, &digest, false, None).map(|(ty, _)| ty);
    OMP_BLOB_TYPES.with(|cell| {
        let mut map = cell.borrow_mut();
        map.shift_remove(&key);
        map.insert(key, (file_sig, media_type));
        if map.len() > OMP_BLOB_TYPES_MAX {
            map.shift_remove_index(0);
        }
    });
    media_type
}

pub fn forget_omp_blob_types() {
    OMP_BLOB_TYPES.with(|cell| cell.borrow_mut().clear());
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputPicture {
    #[serde(rename = "mediaType")]
    pub media_type: String,
    pub data: String,
}

#[must_use]
pub fn codex_output_picture(value: &Value) -> Option<OutputPicture> {
    let obj = value.as_object()?;
    if obj.get("type")?.as_str()? != "input_image" {
        return None;
    }
    let image_url = obj.get("image_url")?.as_str()?;
    let (declared, data) = parse_data_image(image_url)?;
    let media_type = inline_image_type(Some(declared), Some(data))?;
    Some(OutputPicture {
        media_type: media_type.to_string(),
        data: data.to_string(),
    })
}

#[must_use]
pub fn codex_output_pictures(output: &Value) -> Vec<OutputPicture> {
    match output.as_array() {
        Some(arr) => arr.iter().filter_map(codex_output_picture).collect(),
        None => Vec::new(),
    }
}

/// Parses `^codex-tool:([A-Za-z0-9_.\-]{1,128}):(\d{1,3})$`.
#[must_use]
pub fn parse_codex_tool_image_ref(s: &str) -> Option<(&str, usize)> {
    let rest = s.strip_prefix("codex-tool:")?;
    let (call_id, idx_str) = rest.split_once(':')?;
    if call_id.is_empty()
        || call_id.len() > 128
        || !call_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    {
        return None;
    }
    if idx_str.is_empty() || idx_str.len() > 3 || !idx_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let index = idx_str.parse::<usize>().ok()?;
    Some((call_id, index))
}

/// Matches `^codex-[a-f0-9]{64}$`.
#[must_use]
pub fn is_codex_image_ref(s: &str) -> bool {
    s.strip_prefix("codex-").is_some_and(is_lower_hex_64)
}

fn has_uri_scheme(s: &str) -> bool {
    let bytes = s.as_bytes();
    let Some(&first) = bytes.first() else {
        return false;
    };
    if !first.is_ascii_alphabetic() {
        return false;
    }
    for &b in &bytes[1..] {
        if b == b':' {
            return true;
        }
        if !(b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-')) {
            return false;
        }
    }
    false
}

fn is_js_falsy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => true,
        Some(Value::Bool(b)) => !*b,
        Some(Value::Number(n)) => n.as_f64().is_none_or(|f| f == 0.0 || f.is_nan()),
        Some(Value::String(s)) => s.is_empty(),
        Some(Value::Array(_) | Value::Object(_)) => false,
    }
}

fn image_values(entry: &Value) -> Vec<String> {
    let Some(obj) = entry.as_object() else {
        return Vec::new();
    };
    let Some(payload) = obj.get("payload").and_then(Value::as_object) else {
        return Vec::new();
    };
    let entry_type = obj.get("type").and_then(Value::as_str);
    let payload_type = payload.get("type").and_then(Value::as_str);

    if entry_type == Some("event_msg") && payload_type == Some("user_message") {
        let kind = payload.get("kind");
        let kind_ok = is_js_falsy(kind) || kind.and_then(Value::as_str) == Some("plain");
        if kind_ok {
            let mut out = Vec::new();
            for field in ["local_images", "images"] {
                if let Some(arr) = payload.get(field).and_then(Value::as_array) {
                    for item in arr {
                        if let Some(s) = item.as_str() {
                            out.push(s.to_string());
                        }
                    }
                }
            }
            return out;
        }
    }

    if entry_type != Some("response_item")
        || payload_type != Some("message")
        || payload.get("role").and_then(Value::as_str) != Some("user")
    {
        return Vec::new();
    }
    let Some(content) = payload.get("content").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in content {
        let Some(part) = item.as_object() else {
            continue;
        };
        let path = match part.get("type").and_then(Value::as_str) {
            Some("input_image") => part.get("image_url").and_then(Value::as_str),
            Some("local_image") => part.get("path").and_then(Value::as_str),
            _ => None,
        };
        if let Some(p) = path {
            out.push(p.to_string());
        }
    }
    out
}

fn image_part(value: &str) -> Option<ImagePart> {
    if value.is_empty() || value.contains('\0') || value.len() > (MAX_IMAGE_BYTES * 4) / 3 + 128 {
        return None;
    }
    let inline = parse_data_image(value);
    if inline.is_none() && has_uri_scheme(value) {
        return None;
    }
    let media_type = inline.map(|(ty, _)| ty).or_else(|| ext_media_type(value))?;
    let hex = sha256_hex_digest(&Sha256::digest(value.as_bytes()));
    Some(ImagePart::new(media_type, format!("codex-{hex}")))
}

/// Extracts deduplicated hash-referenced image parts from a native Codex user record.
#[must_use]
pub fn codex_image_parts(entry: &Value) -> Vec<ImagePart> {
    let mut seen = HashSet::new();
    let mut parts = Vec::new();
    for value in image_values(entry) {
        if seen.insert(value.clone())
            && let Some(part) = image_part(&value)
        {
            parts.push(part);
        }
    }
    parts
}

#[derive(Debug, Clone)]
pub struct TranscriptSegment {
    pub path: PathBuf,
    pub end: u64,
    pub identity: Option<FileIdentity>,
}

fn read_local_image_bytes(
    value: &str,
    cwd: &Path,
    max_chunk_size: Option<usize>,
    fail_after_first_read: bool,
) -> Option<Vec<u8>> {
    if let Some((_, data)) = parse_data_image(value) {
        let bytes = decode_base64_lenient(data);
        return (bytes.len() <= MAX_IMAGE_BYTES).then_some(bytes);
    }
    let target = if Path::new(value).is_absolute() {
        PathBuf::from(value)
    } else {
        cwd.join(value)
    };
    let meta = fs::metadata(&target).ok()?;
    if !meta.is_file() {
        return None;
    }
    let identity = FileIdentity::from_metadata(&meta);
    let file = read_bound(&[(target.clone(), identity)], || open_bound(&target)).ok()?;
    let fmeta = file.metadata().ok()?;
    let size = usize::try_from(fmeta.len()).ok()?;
    if !fmeta.is_file() || size > MAX_IMAGE_BYTES {
        return None;
    }
    let mut bytes = vec![0u8; size];
    let mut got = 0usize;
    let mut reads = 0usize;
    while got < bytes.len() {
        if fail_after_first_read && reads > 0 {
            return None;
        }
        let remaining = bytes.len() - got;
        let to_read = max_chunk_size.map_or(remaining, |limit| remaining.min(limit));
        let more = file
            .read_at(&mut bytes[got..got + to_read], got as u64)
            .ok()?;
        reads += 1;
        if more == 0 {
            return None;
        }
        got += more;
    }
    Some(bytes)
}

/// Scans the bound history segments (up to `segment.end` bytes each) for `ref_id` and returns its
/// verified raster bytes.
#[must_use]
pub fn codex_transcript_image(
    segments: &[TranscriptSegment],
    ref_id: &str,
    cwd: &Path,
) -> Option<ResolvedImage> {
    codex_transcript_image_with_options(segments, ref_id, cwd, None, false)
}

/// Same as `codex_transcript_image`, with optional chunking/early-EOF controls for testing short reads.
#[must_use]
pub fn codex_transcript_image_with_options(
    segments: &[TranscriptSegment],
    ref_id: &str,
    cwd: &Path,
    max_chunk_size: Option<usize>,
    fail_after_first_read: bool,
) -> Option<ResolvedImage> {
    if !is_codex_image_ref(ref_id) {
        return None;
    }
    let identities: Vec<Option<FileIdentity>> = segments
        .iter()
        .map(|seg| {
            seg.identity.or_else(|| {
                fs::metadata(&seg.path)
                    .ok()
                    .map(|m| FileIdentity::from_metadata(&m))
            })
        })
        .collect();

    for (at, segment) in segments.iter().enumerate() {
        if segment.end == 0 {
            continue;
        }
        let identity = identities[at]?;
        let file = read_bound(&[(segment.path.clone(), identity)], || {
            open_bound(&segment.path)
        })
        .ok()?;
        let mut buf = Vec::new();
        file.take(segment.end).read_to_end(&mut buf).ok()?;
        let text = String::from_utf8_lossy(&buf);
        for line in text.split('\n') {
            let line = line.strip_suffix('\r').unwrap_or(line);
            let Ok(entry) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            for value in image_values(&entry) {
                if image_part(&value).is_none_or(|p| p.ref_id != ref_id) {
                    continue;
                }
                let bytes =
                    read_local_image_bytes(&value, cwd, max_chunk_size, fail_after_first_read)?;
                let media_type = image_type(&bytes)?;
                return Some(ResolvedImage {
                    media_type: media_type.to_string(),
                    bytes,
                });
            }
        }
    }
    None
}
