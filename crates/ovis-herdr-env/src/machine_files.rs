//! Remote machine file listing, stat/read, byte-range serving, and image paste over `hc`.
//!
//! 1:1 port of Ovis `v0.5.16` `server/herdr-core/machine-files.ts` (including required
//! pure helpers from `directories.ts`, `file-view.ts`, `paste.ts`, `codex-images.ts`,
//! and `snapshot.ts`).

use std::cmp::Ordering;
use std::collections::BTreeMap;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use serde::{Deserialize, Serialize};

use crate::discovery::posix_dirname;
use crate::env_traits::{Clock, CommandRequest, CommandRunner, EnvMap};
use crate::error::{HcError, HcErrorKind, MachineFileRefusal};
use crate::js_blank::{is_js_blank, js_trim};

/// `hc`'s per-call byte limit (`terminal.put` data, `machine.exec` stdout), in decimal MB.
pub const HC_BYTES: usize = 8_000_000;

/// Maximum remote file size transferred at once (`HC_BYTES - 8192`).
pub const MACHINE_FILE_BYTES: usize = HC_BYTES - 8192;

/// Number of leading bytes sniffed to classify untyped files as text vs binary.
pub const SNIFF_BYTES: usize = 8192;

/// Remote command execution timeout passed to `machine.exec` (seconds).
pub const EXEC_SECONDS: u64 = 20;

/// RPC call timeout in milliseconds.
pub const CALL_MS: u64 = 30_000;

/// Maximum directory or file entries returned in a single listing.
pub const MAX_DIRECTORY_ENTRIES: usize = 500;

/// JSON envelope allowance added to base64-encoded image limit (1 MiB), shared with `ovis-pane-io-helpers`.
pub use ovis_pane_io_helpers::paste::{ENVELOPE_ALLOWANCE, encoded_bytes, image_type};

/// Content-Security-Policy and file-serving helpers shared with `ovis-file-view-edit`.
pub use ovis_file_view_edit::file_view::{FILE_POLICY, cross_site_file_read, mime_of};

/// POSIX `/bin/sh` probe script executed via `machine.exec` on remote machines.
pub const SCRIPT: &str = r#"unset CDPATH
op=$1 p=$2 base=$3
case $p in
  ""|"~") p=$HOME ;;
  "~/"*) p=$HOME/${p#"~/"} ;;
  /*) ;;
  *) [ -n "$base" ] || exit 3; p=$base/$p ;;
esac
if [ "$op" = list ]; then
  cd -- "$p" 2>/dev/null && [ -r . ] || exit 2
  printf '%s\000%s\000' "$HOME" "$PWD"
  if find . -maxdepth 0 -printf '' 2>/dev/null; then
    find -L . -mindepth 1 -maxdepth 1 -printf '%y %s %f\000' 2>/dev/null
  else
    sized=$4 hidden=$5
    set -- ./*
    [ "$hidden" = 1 ] && set -- "$@" ./.[!.]* ./..?*
    for f do
      [ -e "$f" ] || continue
      if [ -d "$f" ]; then printf 'd 0 %s\000' "${f#./}"
      elif [ "$sized" = 1 ] && [ -f "$f" ]; then s=$(wc -c < "$f" 2>/dev/null) || s=0; printf 'f %s %s\000' "$((s))" "${f#./}"
      fi
    done
  fi
  exit 0
fi
d=${p%/*} n=${p##*/}
[ -n "$n" ] && [ "$n" != . ] && [ "$n" != .. ] || exit 4
cd -- "${d:-/}" 2>/dev/null || exit 4
[ -f "./$n" ] && [ -r "./$n" ] || exit 4
s=$(wc -c < "./$n") || exit 4
s=$((s))
t=$(date -r "./$n" +%s 2>/dev/null || stat -c %Y -- "./$n" 2>/dev/null || stat -f %m -- "./$n" 2>/dev/null) || t=0
d=$PWD
printf '%s\000%s\000%s\000' "${d%/}/$n" "$s" "$t"
if [ "$op" = stat ]; then exec head -c 8192 < "./$n"; fi
[ "$s" -le "$4" ] || exit 5
exec head -c $(($4 + 1)) < "./$n""#;

/// Capability handshake response from `hc.hello()`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HcHello {
    pub version: String,
    pub methods: Vec<String>,
}

/// Parameters passed to `hc.call("machine.exec", ...)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineExecParams {
    pub argv: Vec<String>,
    pub env: EnvMap,
    pub timeout: u64,
}

/// Result returned by `hc.call("machine.exec", ...)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineExecResult {
    pub code: Option<i32>,
    pub timed_out: bool,
    pub truncated: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Parameters passed to `hc.call("terminal.put", ...)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalPutParams {
    pub terminal: String,
    pub name: String,
    pub data: String,
}

/// Result returned by `hc.call("terminal.put", ...)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalPutResult {
    pub path: String,
    pub bytes: usize,
}

/// Injectable RPC interface matching `Pick<HcConnection, "call" | "hello">`.
pub trait MachineHc {
    /// Queries supported RPC methods on the connected `hc` core.
    fn hello(&self) -> Result<HcHello, HcError>;

    /// Executes an argv command on the remote machine (`machine.exec`).
    fn machine_exec(
        &self,
        params: &MachineExecParams,
        call_timeout_ms: u64,
    ) -> Result<MachineExecResult, HcError>;

    /// Writes a file beside a remote terminal (`terminal.put`).
    fn terminal_put(
        &self,
        params: &TerminalPutParams,
        call_timeout_ms: u64,
    ) -> Result<TerminalPutResult, HcError>;
}

/// Local [`MachineHc`] implementation executing `machine.exec` through an injected [`CommandRunner`].
pub struct LocalCommandMachineHc<'a> {
    pub methods: Vec<String>,
    pub base_env: EnvMap,
    pub runner: &'a dyn CommandRunner,
    pub refuse_put: Option<HcError>,
}

impl<'a> LocalCommandMachineHc<'a> {
    /// Creates a local [`MachineHc`] that supports `machine.exec` and `terminal.put`.
    #[must_use]
    pub fn new(base_env: EnvMap, runner: &'a dyn CommandRunner) -> Self {
        Self {
            methods: vec!["machine.exec".to_owned(), "terminal.put".to_owned()],
            base_env,
            runner,
            refuse_put: None,
        }
    }
}

impl MachineHc for LocalCommandMachineHc<'_> {
    fn hello(&self) -> Result<HcHello, HcError> {
        Ok(HcHello {
            version: "0.1.18".to_owned(),
            methods: self.methods.clone(),
        })
    }

    fn machine_exec(
        &self,
        params: &MachineExecParams,
        call_timeout_ms: u64,
    ) -> Result<MachineExecResult, HcError> {
        let Some((program, args)) = params.argv.split_first() else {
            return Err(HcError::new(
                HcErrorKind::InvalidParams,
                "argv must not be empty",
            ));
        };
        let mut req = CommandRequest::new(program, args.to_vec());
        let mut env = self.base_env.clone();
        for (k, v) in &params.env {
            env.insert(k.clone(), v.clone());
        }
        req.env = Some(env);
        req.timeout_ms = Some(params.timeout.saturating_mul(1000).min(call_timeout_ms));
        req.max_stdout_bytes = Some(HC_BYTES);
        let out = self
            .runner
            .run(&req)
            .map_err(|err| HcError::new(HcErrorKind::SpawnFailed, err.to_string()))?;
        Ok(MachineExecResult {
            code: out.code,
            timed_out: out.timed_out,
            truncated: out.truncated,
            stdout: BASE64_STANDARD.encode(&out.stdout),
            stderr: BASE64_STANDARD.encode(&out.stderr),
        })
    }

    fn terminal_put(
        &self,
        params: &TerminalPutParams,
        _call_timeout_ms: u64,
    ) -> Result<TerminalPutResult, HcError> {
        if let Some(err) = &self.refuse_put {
            return Err(err.clone());
        }
        let decoded = decode_base64_lenient(&params.data)
            .map_err(|_| HcError::new(HcErrorKind::InvalidParams, "invalid base64 data"))?;
        Ok(TerminalPutResult {
            path: format!(
                "/home/lab/.local/state/herdr-core/files/{}/{}",
                params.terminal, params.name
            ),
            bytes: decoded.len(),
        })
    }
}

/// File entry in a [`DirectoryListing`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectoryFileEntry {
    pub name: String,
    pub size: u64,
}

/// Directory listing payload returned by `GET /api/workspace/directories`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectoryListing {
    pub path: String,
    pub parent: Option<String>,
    pub home: String,
    pub directories: Vec<String>,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files: Option<Vec<DirectoryFileEntry>>,
}

/// High-level file category and metadata (`FileKind`, `FileInfo`) shared with `ovis-file-reader`.
pub use ovis_file_reader::file_pool::{FileInfo, FileKind};

/// Result of parsing an HTTP `Range` header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ByteRange {
    Whole,
    Range(u64, u64),
    Unsatisfiable,
}

/// Validated pasted image bytes and generated unique filename.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PastedImage {
    pub data: Vec<u8>,
    pub name: String,
}

/// Minimal HTTP request representation for [`handle_machine_file_request`].
#[derive(Debug, Clone, Default)]
pub struct MachineHttpRequest {
    pub method: String,
    pub pathname: String,
    pub query: BTreeMap<String, String>,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

impl MachineHttpRequest {
    /// Looks up a header case-insensitively.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        let lower = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(k, _)| k.to_ascii_lowercase() == lower)
            .map(|(_, v)| v.as_str())
    }
}

/// Minimal HTTP response representation returned by [`handle_machine_file_request`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineHttpResponse {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

impl MachineHttpResponse {
    /// Builds a JSON response with `content-type: application/json; charset=utf-8`.
    #[must_use]
    pub fn json(status: u16, value: &serde_json::Value) -> Self {
        let mut headers = BTreeMap::new();
        headers.insert(
            "content-type".to_owned(),
            "application/json; charset=utf-8".to_owned(),
        );
        let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
        Self {
            status,
            headers,
            body,
        }
    }

    /// Builds an Ovis JSON error envelope `{ "error": { "code", "message" } }`.
    #[must_use]
    pub fn error(status: u16, code: &str, message: &str) -> Self {
        Self::json(
            status,
            &serde_json::json!({
                "error": {
                    "code": code,
                    "message": message,
                }
            }),
        )
    }

    /// Parses the response body as UTF-8 JSON.
    ///
    /// # Errors
    /// Returns [`serde_json::Error`] if the body is not valid JSON.
    pub fn json_body(&self) -> Result<serde_json::Value, serde_json::Error> {
        serde_json::from_slice(&self.body)
    }
}

/// Returns `true` when `address` refers to a terminal on another machine (`vps/t14`).
#[must_use]
pub fn on_other_machine(address: &str) -> bool {
    address.contains('/')
}

/// Maps an [`HcError`] to an HTTP [`MachineFileRefusal`] in Ovis's wire vocabulary.
#[must_use]
pub fn hc_refusal(
    error: &HcError,
    missing_code: &str,
    missing_message: &str,
) -> MachineFileRefusal {
    match &error.kind {
        HcErrorKind::NotFound => MachineFileRefusal::new(404, missing_code, missing_message),
        HcErrorKind::Finished => {
            MachineFileRefusal::new(409, "pane_finished", "that terminal has finished")
        }
        HcErrorKind::InvalidParams => {
            MachineFileRefusal::new(400, "invalid_request", error.message.clone())
        }
        HcErrorKind::UnknownMethod | HcErrorKind::NeedsUpdate => MachineFileRefusal::unsupported(
            "Update herdr-core on this PC and on that machine to reach its files from Ovis",
        ),
        HcErrorKind::SpawnFailed => {
            MachineFileRefusal::unsupported("That machine has no /bin/sh to read its files with")
        }
        HcErrorKind::Timeout => MachineFileRefusal::new(
            504,
            "machine_timeout",
            "that machine did not answer in time",
        ),
        HcErrorKind::MachineUnknown
        | HcErrorKind::Unavailable
        | HcErrorKind::Closed
        | HcErrorKind::BadHello
        | HcErrorKind::BadFrame => MachineFileRefusal::new(
            503,
            "machine_unavailable",
            "herdr-core cannot reach that machine right now",
        ),
        HcErrorKind::Other(_) => MachineFileRefusal::new(
            502,
            "machine_refused",
            format!("herdr-core refused: {}", error.message),
        ),
    }
}

/// Returns `true` when a path contains no NUL bytes and can be passed to `/bin/sh`.
#[must_use]
pub fn passable(path: &str) -> bool {
    !path.contains('\0')
}

/// Parses up to `max_fields` NUL-terminated segments from `out`, returning `(values, rest)`.
#[must_use]
pub fn split_nul_fields(out: &[u8], max_fields: Option<usize>) -> (Vec<Vec<u8>>, Vec<u8>) {
    let mut values = Vec::new();
    let mut start = 0_usize;
    while start < out.len() {
        if max_fields.is_some_and(|limit| values.len() >= limit) {
            break;
        }
        let Some(rel_end) = out[start..].iter().position(|&b| b == 0) else {
            break;
        };
        let end = start + rel_end;
        values.push(out[start..end].to_vec());
        start = end + 1;
    }
    (values, out[start..].to_vec())
}

/// Compares directory/file names using case-insensitive natural numeric order.
#[must_use]
pub fn compare_dir_names(left: &str, right: &str) -> Ordering {
    let mut li = left.chars().peekable();
    let mut ri = right.chars().peekable();
    loop {
        match (li.peek().copied(), ri.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(lc), Some(rc)) if lc.is_ascii_digit() && rc.is_ascii_digit() => {
                let mut lnum = String::new();
                while let Some(&c) = li.peek() {
                    if c.is_ascii_digit() {
                        lnum.push(c);
                        li.next();
                    } else {
                        break;
                    }
                }
                let mut rnum = String::new();
                while let Some(&c) = ri.peek() {
                    if c.is_ascii_digit() {
                        rnum.push(c);
                        ri.next();
                    } else {
                        break;
                    }
                }
                let ltrim = lnum.trim_start_matches('0');
                let rtrim = rnum.trim_start_matches('0');
                let ord = ltrim.len().cmp(&rtrim.len()).then_with(|| ltrim.cmp(rtrim));
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            (Some(lc), Some(rc)) => {
                li.next();
                ri.next();
                let ord = lc.to_ascii_lowercase().cmp(&rc.to_ascii_lowercase());
                if ord != Ordering::Equal {
                    return ord;
                }
            }
        }
    }
}

/// Builds a sorted, bounded [`DirectoryListing`] matching `server/directories.ts`.
#[must_use]
pub fn directory_listing(
    target: &str,
    home: &str,
    mut directories: Vec<String>,
    mut files: Option<Vec<DirectoryFileEntry>>,
    cut: bool,
) -> DirectoryListing {
    directories.sort_by(|a, b| compare_dir_names(a, b));
    if let Some(ref mut fs_list) = files {
        fs_list.sort_by(|a, b| compare_dir_names(&a.name, &b.name));
    }
    let parent_str = posix_dirname(target);
    let parent = if parent_str == target {
        None
    } else {
        Some(parent_str)
    };
    let truncated = cut
        || directories.len() > MAX_DIRECTORY_ENTRIES
        || files
            .as_ref()
            .is_some_and(|f| f.len() > MAX_DIRECTORY_ENTRIES);
    directories.truncate(MAX_DIRECTORY_ENTRIES);
    if let Some(ref mut fs_list) = files {
        fs_list.truncate(MAX_DIRECTORY_ENTRIES);
    }
    DirectoryListing {
        path: target.to_owned(),
        parent,
        home: home.to_owned(),
        directories,
        truncated,
        files,
    }
}

/// Classifies a file's [`FileKind`] from its MIME type and optional leading bytes.
///
/// Delegates to [`ovis_file_view_edit::file_view::kind_from`].
#[must_use]
pub fn kind_from(mime: &str, head: Option<&[u8]>) -> FileKind {
    ovis_file_view_edit::file_view::kind_from(mime, || head.map(<[u8]>::to_vec))
}

/// Parses an HTTP `Range` header according to RFC 9110 section 14 (`file-view.ts`).
///
/// Delegates to [`ovis_file_view_edit::file_view::byte_range`].
#[must_use]
pub fn byte_range(header: Option<&str>, if_range: bool, size: u64) -> ByteRange {
    match ovis_file_view_edit::file_view::byte_range(header, if_range, size) {
        ovis_file_view_edit::file_view::ByteRange::Whole => ByteRange::Whole,
        ovis_file_view_edit::file_view::ByteRange::Range { start, end } => {
            ByteRange::Range(start, end)
        }
        ovis_file_view_edit::file_view::ByteRange::Unsatisfiable => ByteRange::Unsatisfiable,
    }
}

/// Builds response headers and content type for a file response (`fileHeaders`).
///
/// Delegates to [`ovis_file_view_edit::file_view::file_headers`].
#[must_use]
pub fn file_headers(info: &FileInfo, download: bool) -> (BTreeMap<String, String>, String) {
    let built = ovis_file_view_edit::file_view::file_headers(info, download, None);
    (built.headers.into_iter().collect(), built.content_type)
}

fn raster_extension(content_type: &str) -> Option<&'static str> {
    match content_type {
        "image/png" => Some("png"),
        "image/jpeg" => Some("jpg"),
        "image/gif" => Some("gif"),
        "image/webp" => Some("webp"),
        _ => None,
    }
}

fn stored_name(name: Option<&str>) -> (String, String) {
    let raw = name.unwrap_or("");
    let mut replaced = String::with_capacity(raw.len());
    let mut prev_bad = false;
    for ch in raw.chars() {
        let ok = ch.is_alphanumeric() || ch == '.' || ch == '_' || ch == '-';
        if ok {
            replaced.push(ch);
            prev_bad = false;
        } else if !prev_bad {
            replaced.push('_');
            prev_bad = true;
        }
    }
    let trimmed = replaced.trim_start_matches(['.', '_']);
    let clean: String = if trimmed.chars().count() > 80 {
        let skip = trimmed.chars().count() - 80;
        trimmed.chars().skip(skip).collect()
    } else {
        trimmed.to_owned()
    };
    let (base_raw, ext_raw) = match clean.rfind('.') {
        Some(dot) if dot > 0 => (&clean[..dot], clean[dot + 1..].to_ascii_lowercase()),
        _ => (clean.as_str(), String::new()),
    };
    let base = if base_raw.is_empty() {
        "file".to_owned()
    } else {
        base_raw.to_owned()
    };
    let ext = if (1..=10).contains(&ext_raw.len())
        && ext_raw
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    {
        ext_raw
    } else {
        "bin".to_owned()
    };
    (base, ext)
}

/// Validates and names a pasted image or file (`pastedImage` in `server/paste.ts`).
///
/// # Errors
/// Returns [`MachineFileRefusal`] with `413 image_too_large`, `400 empty_image`, or `400 invalid_image`.
pub fn pasted_image(
    content_type: &str,
    data_base64: &str,
    name: Option<&str>,
    max_bytes: usize,
    now_ms: u64,
    random_hex8: &str,
) -> Result<PastedImage, MachineFileRefusal> {
    let raster_claim = raster_extension(content_type).is_some();
    let named = if raster_claim {
        None
    } else {
        Some(stored_name(name))
    };
    if data_base64.len() > encoded_bytes(max_bytes) {
        return Err(MachineFileRefusal::new(
            413,
            "image_too_large",
            format!("file exceeds {max_bytes} bytes"),
        ));
    }
    let data = decode_base64_lenient(data_base64)
        .map_err(|_| MachineFileRefusal::new(400, "invalid_image", "invalid base64 payload"))?;
    if data.is_empty() {
        return Err(MachineFileRefusal::new(400, "empty_image", "file is empty"));
    }
    if data.len() > max_bytes {
        return Err(MachineFileRefusal::new(
            413,
            "image_too_large",
            format!("file exceeds {max_bytes} bytes"),
        ));
    }
    let detected = if raster_claim {
        image_type(&data)
    } else {
        None
    };
    let img_ext = detected.and_then(raster_extension);
    if raster_claim && img_ext.is_none() {
        return Err(MachineFileRefusal::new(
            400,
            "invalid_image",
            "file does not contain a supported raster image",
        ));
    }

    let stamp = format_paste_stamp(now_ms);
    let unique = format!("{stamp}-{random_hex8}");
    let filename = match named {
        None => format!("paste-{unique}.{}", img_ext.unwrap_or("png")),
        Some((base, ext)) => format!("{base}-{unique}.{ext}"),
    };
    Ok(PastedImage {
        data,
        name: filename,
    })
}

fn offered(hc: &dyn MachineHc, method: &str) -> Result<(), MachineFileRefusal> {
    let hello = hc
        .hello()
        .map_err(|err| hc_refusal(&err, "not_found", "no readable file at that path"))?;
    if !hello.methods.iter().any(|m| m == method) {
        return Err(MachineFileRefusal::unsupported(
            "Update herdr-core on this PC to reach that machine's files from Ovis",
        ));
    }
    Ok(())
}

struct ScriptOutput {
    code: Option<i32>,
    values: Vec<Vec<u8>>,
    rest: Vec<u8>,
    cut: bool,
}

fn run_script(
    hc: &dyn MachineHc,
    op: &str,
    path: &str,
    base: Option<&str>,
    extra: &[String],
    max_fields: Option<usize>,
) -> Result<ScriptOutput, MachineFileRefusal> {
    offered(hc, "machine.exec")?;
    let mut argv = vec![
        "/bin/sh".to_owned(),
        "-c".to_owned(),
        SCRIPT.to_owned(),
        "ovis-files".to_owned(),
        op.to_owned(),
        path.to_owned(),
        base.unwrap_or("").to_owned(),
    ];
    argv.extend(extra.iter().cloned());
    let mut env = EnvMap::new();
    env.insert("LC_ALL".to_owned(), "C".to_owned());
    let params = MachineExecParams {
        argv,
        env,
        timeout: EXEC_SECONDS,
    };
    let ran = hc
        .machine_exec(&params, CALL_MS)
        .map_err(|err| hc_refusal(&err, "not_found", "no readable file at that path"))?;
    if ran.timed_out {
        return Err(MachineFileRefusal::new(
            504,
            "machine_timeout",
            "that machine did not answer in time",
        ));
    }
    let out = decode_base64_lenient(&ran.stdout).map_err(|_| {
        MachineFileRefusal::new(
            502,
            "machine_refused",
            "herdr-core returned invalid base64 output",
        )
    })?;
    let (values, rest) = split_nul_fields(&out, max_fields);
    Ok(ScriptOutput {
        code: ran.code,
        values,
        rest,
        cut: ran.truncated,
    })
}

/// Lists a directory on a remote machine (`GET /api/workspace/directories`).
///
/// # Errors
/// Returns [`MachineFileRefusal`] when the path is invalid or the remote command fails.
pub fn list_folder(
    hc: &dyn MachineHc,
    path: &str,
    hidden: bool,
    with_files: bool,
    base: Option<&str>,
) -> Result<DirectoryListing, MachineFileRefusal> {
    if !passable(path) {
        return Err(MachineFileRefusal::new(
            400,
            "invalid_cwd",
            "path must be a directory this user can read",
        ));
    }
    let extra = vec![
        if with_files { "1" } else { "0" }.to_owned(),
        if hidden { "1" } else { "0" }.to_owned(),
    ];
    let ran = run_script(hc, "list", js_trim(path), base, &extra, None)?;
    if ran.code == Some(2) || ran.code == Some(3) {
        return Err(MachineFileRefusal::new(
            400,
            "invalid_cwd",
            "path must be a directory this user can read",
        ));
    }
    if ran.code != Some(0) || ran.values.len() < 2 {
        return Err(MachineFileRefusal::new(
            502,
            "machine_refused",
            "that machine did not list the folder",
        ));
    }
    let home = String::from_utf8_lossy(&ran.values[0]).into_owned();
    let target = String::from_utf8_lossy(&ran.values[1]).into_owned();
    let mut directories = Vec::new();
    let mut files = Vec::new();
    for raw_entry in &ran.values[2..] {
        let entry = String::from_utf8_lossy(raw_entry);
        let mut parts = entry.splitn(3, ' ');
        let kind = parts.next().unwrap_or("");
        let size_str = parts.next().unwrap_or("");
        let named = parts.next().unwrap_or("");
        if named.is_empty() || (!hidden && named.starts_with('.')) {
            continue;
        }
        if kind == "d" {
            directories.push(named.to_owned());
        } else if kind == "f" {
            let size = size_str.parse::<u64>().unwrap_or(0);
            files.push(DirectoryFileEntry {
                name: named.to_owned(),
                size,
            });
        }
    }
    Ok(directory_listing(
        &target,
        &home,
        directories,
        if with_files { Some(files) } else { None },
        ran.cut,
    ))
}

/// Stats or reads a file on a remote machine (`stat` or `read`).
///
/// # Errors
/// Returns [`MachineFileRefusal`] when the file is too large (`413`), changed mid-read (`409`),
/// or the remote command fails.
pub fn machine_file(
    hc: &dyn MachineHc,
    op: &str,
    path: &str,
    base: Option<&str>,
) -> Result<Option<(FileInfo, Vec<u8>)>, MachineFileRefusal> {
    let asked = js_trim(path);
    if asked.is_empty()
        || !passable(asked)
        || (base.is_none() && !asked.starts_with('/') && asked != "~" && !asked.starts_with("~/"))
    {
        return Ok(None);
    }
    let too_large = || {
        MachineFileRefusal::new(
            413,
            "file_too_large",
            format!(
                "that machine's file is larger than the {MACHINE_FILE_BYTES} bytes herdr-core carries at once"
            ),
        )
    };
    let ran = run_script(
        hc,
        op,
        asked,
        base,
        &[MACHINE_FILE_BYTES.to_string()],
        Some(3),
    )?;
    if ran.code == Some(3) || ran.code == Some(4) {
        return Ok(None);
    }
    if ran.code == Some(5) || ran.cut {
        return Err(too_large());
    }
    if ran.code != Some(0) || ran.values.len() < 3 {
        return Err(MachineFileRefusal::new(
            502,
            "machine_refused",
            "that machine did not read the file",
        ));
    }
    let named = String::from_utf8_lossy(&ran.values[0]).into_owned();
    let size_str = String::from_utf8_lossy(&ran.values[1]);
    let modified_str = String::from_utf8_lossy(&ran.values[2]);
    let size = js_trim(&size_str).parse::<u64>().unwrap_or(0);
    if op == "read" && ran.rest.len() as u64 != size {
        if ran.rest.len() > MACHINE_FILE_BYTES {
            return Err(too_large());
        }
        return Err(MachineFileRefusal::new(
            409,
            "file_changed",
            "the file changed while it was read; open it again",
        ));
    }
    let mime = mime_of(&named);
    let seconds = js_trim(&modified_str).parse::<i64>().unwrap_or(0);
    let sniff_len = ran.rest.len().min(SNIFF_BYTES);
    let kind = kind_from(&mime, Some(&ran.rest[..sniff_len]));
    let info = FileInfo {
        name: posix_basename(&named),
        path: named,
        size,
        modified: format_iso_utc_ms(seconds.saturating_mul(1000)),
        mime,
        kind,
    };
    Ok(Some((info, ran.rest)))
}

fn send_file(
    request: &MachineHttpRequest,
    info: &FileInfo,
    bytes: Option<&[u8]>,
    download: bool,
) -> MachineHttpResponse {
    if bytes.is_none() && info.size > MACHINE_FILE_BYTES as u64 {
        return MachineHttpResponse::error(
            413,
            "file_too_large",
            &format!(
                "that machine's file is larger than the {MACHINE_FILE_BYTES} bytes herdr-core carries at once"
            ),
        );
    }
    let (mut headers, content_type) = file_headers(info, download);
    headers.insert("content-type".to_owned(), content_type);
    headers.insert("accept-ranges".to_owned(), "bytes".to_owned());

    let range = match bytes {
        Some(_) => byte_range(
            request.header("range"),
            request.header("if-range").is_some(),
            info.size,
        ),
        None => ByteRange::Whole,
    };

    match range {
        ByteRange::Unsatisfiable => {
            headers.insert("content-range".to_owned(), format!("bytes */{}", info.size));
            MachineHttpResponse {
                status: 416,
                headers,
                body: Vec::new(),
            }
        }
        ByteRange::Whole => {
            headers.insert("content-length".to_owned(), info.size.to_string());
            let body = match bytes {
                Some(b) => b.to_vec(),
                None => Vec::new(),
            };
            MachineHttpResponse {
                status: 200,
                headers,
                body,
            }
        }
        ByteRange::Range(start, end) => {
            let len = end - start + 1;
            headers.insert("content-length".to_owned(), len.to_string());
            headers.insert(
                "content-range".to_owned(),
                format!("bytes {start}-{end}/{}", info.size),
            );
            let body = match bytes {
                Some(b) => {
                    let s = usize::try_from(start).unwrap_or(b.len());
                    let e = usize::try_from(end).unwrap_or(b.len().saturating_sub(1));
                    if s <= e && e < b.len() {
                        b[s..=e].to_vec()
                    } else {
                        Vec::new()
                    }
                }
                None => Vec::new(),
            };
            MachineHttpResponse {
                status: 206,
                headers,
                body,
            }
        }
    }
}

fn paste_image_handler(
    request: &MachineHttpRequest,
    hc: &dyn MachineHc,
    clock: &dyn Clock,
    random_hex8: &dyn Fn() -> String,
) -> Result<MachineHttpResponse, MachineFileRefusal> {
    let most = encoded_bytes(HC_BYTES) + ENVELOPE_ALLOWANCE;
    if let Some(cl) = request
        .header("content-length")
        .and_then(|v| js_trim(v).parse::<usize>().ok())
        && cl > most
    {
        return Err(MachineFileRefusal::new(
            413,
            "image_too_large",
            format!("file exceeds {HC_BYTES} bytes"),
        ));
    }
    if request.body.len() > most {
        return Err(MachineFileRefusal::new(
            413,
            "image_too_large",
            format!("file exceeds {HC_BYTES} bytes"),
        ));
    }
    let payload: serde_json::Value = match serde_json::from_slice(&request.body) {
        Ok(v) => v,
        Err(_) => {
            return Ok(MachineHttpResponse::error(
                400,
                "invalid_json",
                "request body must be JSON",
            ));
        }
    };
    let Some(obj) = payload.as_object() else {
        return Ok(MachineHttpResponse::error(
            400,
            "invalid_body",
            "request body must be a JSON object",
        ));
    };
    let Some(pane_id) = obj.get("pane_id").and_then(serde_json::Value::as_str) else {
        return Ok(MachineHttpResponse::error(
            400,
            "missing_pane_id",
            "pane_id is required",
        ));
    };
    if is_js_blank(pane_id) {
        return Ok(MachineHttpResponse::error(
            400,
            "missing_pane_id",
            "pane_id is required",
        ));
    }
    let content_type = match obj.get("content_type") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(s)) => Some(s.as_str()),
        Some(_) => {
            return Ok(MachineHttpResponse::error(
                400,
                "invalid_image",
                "content_type, data_base64 and name must be strings",
            ));
        }
    };
    let data_base64 = match obj.get("data_base64") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(s)) => Some(s.as_str()),
        Some(_) => {
            return Ok(MachineHttpResponse::error(
                400,
                "invalid_image",
                "content_type, data_base64 and name must be strings",
            ));
        }
    };
    let name = match obj.get("name") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(s)) => Some(s.as_str()),
        Some(_) => {
            return Ok(MachineHttpResponse::error(
                400,
                "invalid_image",
                "content_type, data_base64 and name must be strings",
            ));
        }
    };

    let image = pasted_image(
        content_type.unwrap_or(""),
        data_base64.unwrap_or(""),
        name,
        HC_BYTES,
        clock.now_ms(),
        &random_hex8(),
    )?;
    let missing_msg = format!("pane {pane_id} not found");
    if on_other_machine(pane_id) {
        return Err(MachineFileRefusal::new(404, "pane_not_found", missing_msg));
    }
    offered(hc, "terminal.put")?;
    let put = hc
        .terminal_put(
            &TerminalPutParams {
                terminal: pane_id.to_owned(),
                name: image.name,
                data: BASE64_STANDARD.encode(&image.data),
            },
            CALL_MS,
        )
        .map_err(|err| hc_refusal(&err, "pane_not_found", &missing_msg))?;
    Ok(MachineHttpResponse::json(
        200,
        &serde_json::json!({ "ok": true, "path": put.path }),
    ))
}

/// Dispatches remote machine file routes (`/api/workspace/directories`, `/api/fs/stat`,
/// `/api/fs/file`, `/api/pane/image`); returns `None` for all other routes.
pub fn handle_machine_file_request(
    request: &MachineHttpRequest,
    hc: &dyn MachineHc,
    pane_cwd: &dyn Fn(&str) -> Option<String>,
    clock: &dyn Clock,
    random_hex8: &dyn Fn() -> String,
) -> Option<MachineHttpResponse> {
    let folder_of = || -> (Option<String>, bool) {
        let pane_id = request.query.get("pane_id").map(String::as_str);
        let base = pane_id.filter(|id| !id.is_empty()).and_then(pane_cwd);
        let unread = pane_id.is_some_and(|id| !id.is_empty()) && base.is_none();
        (base, unread)
    };

    let result: Result<Option<MachineHttpResponse>, MachineFileRefusal> = (|| {
        if request.pathname == "/api/workspace/directories" && request.method == "GET" {
            let (base, unread) = folder_of();
            let path = request.query.get("path").map_or("", String::as_str);
            let trimmed = js_trim(path);
            if unread
                && !trimmed.is_empty()
                && !trimmed.starts_with('/')
                && !trimmed.starts_with('~')
            {
                return Ok(Some(MachineHttpResponse::error(
                    400,
                    "invalid_cwd",
                    "the pane a relative path belongs to is gone",
                )));
            }
            let hidden = request.query.get("hidden").map(String::as_str) == Some("1");
            let with_files = request.query.get("files").map(String::as_str) == Some("1");
            let listed = list_folder(hc, path, hidden, with_files, base.as_deref())?;
            let val = serde_json::to_value(&listed).unwrap_or_else(|_| serde_json::json!({}));
            return Ok(Some(MachineHttpResponse::json(200, &val)));
        }

        if request.pathname == "/api/fs/stat" || request.pathname == "/api/fs/file" {
            if request.method != "GET" && request.method != "HEAD" {
                return Ok(Some(MachineHttpResponse::error(
                    400,
                    "method_not_allowed",
                    "use GET",
                )));
            }
            if cross_site_file_read(
                request.header("sec-fetch-site"),
                request.header("sec-fetch-mode"),
            ) {
                return Ok(Some(MachineHttpResponse::error(
                    403,
                    "cross_site",
                    "A file is read from this app or opened in a tab, not loaded by another page",
                )));
            }
            let (base, unread) = folder_of();
            let path = request.query.get("path").map_or("", String::as_str);
            let read = request.pathname == "/api/fs/file" && request.method == "GET";
            let found = machine_file(
                hc,
                if read { "read" } else { "stat" },
                path,
                base.as_deref(),
            )?;
            let trimmed = js_trim(path);
            let Some((info, bytes)) = found else {
                if unread && !trimmed.starts_with('/') && !trimmed.starts_with('~') {
                    return Ok(Some(MachineHttpResponse::error(
                        404,
                        "pane_unknown",
                        "the pane a relative path belongs to could not be read",
                    )));
                }
                return Ok(Some(MachineHttpResponse::error(
                    404,
                    "not_found",
                    "no readable file at that path",
                )));
            };
            if request.pathname == "/api/fs/stat" {
                let val = serde_json::to_value(&info).unwrap_or_else(|_| serde_json::json!({}));
                return Ok(Some(MachineHttpResponse::json(200, &val)));
            }
            let download = request.query.get("download").map(String::as_str) == Some("1");
            return Ok(Some(send_file(
                request,
                &info,
                if read { Some(bytes.as_slice()) } else { None },
                download,
            )));
        }

        if request.pathname == "/api/pane/image" {
            if request.method != "POST" {
                return Ok(Some(MachineHttpResponse::error(
                    400,
                    "method_not_allowed",
                    "use POST",
                )));
            }
            return Ok(Some(paste_image_handler(request, hc, clock, random_hex8)?));
        }

        Ok(None)
    })();

    match result {
        Ok(resp) => resp,
        Err(refusal) => Some(MachineHttpResponse::error(
            refusal.status,
            &refusal.code,
            &refusal.message,
        )),
    }
}

fn posix_basename(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    match trimmed.rsplit_once('/') {
        Some((_, base)) => base.to_owned(),
        None => trimmed.to_owned(),
    }
}

fn decode_base64_lenient(input: &str) -> Result<Vec<u8>, base64::DecodeError> {
    let cleaned: String = input.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    BASE64_STANDARD.decode(cleaned)
}

/// Converts Unix epoch milliseconds to ISO-8601 UTC (`YYYY-MM-DDTHH:MM:SS.mmmZ`).
pub(crate) fn format_iso_utc_ms(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let hour = tod / 3600;
    let min = (tod % 3600) / 60;
    let sec = tod % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}.{millis:03}Z")
}

/// Converts Unix epoch milliseconds to `YYYYMMDD-HHMMSS` for pasted image filenames.
fn format_paste_stamp(ms: u64) -> String {
    let secs = i64::try_from(ms / 1000).unwrap_or(0);
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let hour = tod / 3600;
    let min = (tod % 3600) / 60;
    let sec = tod % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}{month:02}{day:02}-{hour:02}{min:02}{sec:02}")
}

/// Howard Hinnant's civil-from-days algorithm (exact Gregorian calendar conversion).
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}
