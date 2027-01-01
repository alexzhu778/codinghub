//! Pure-Rust port of `scripts/engines.mjs --resume-runtime`
//! (`resolveResumeRuntimeConfig` and every helper it calls).
//!
//! The JavaScript original is the single source of truth: field names in
//! [`ResumeRuntimeResult`] match its JSON one-for-one (`ok`, `engine`,
//! `model`, `effort`, `extraArgs`, `preserveConfigYml`, `ompConfigPath`,
//! `reason`).  All probing is read-only — screen text / fg argv are supplied
//! by the caller (agent-panel captures them before stopping the old
//! process), session transcripts and settings files are only read, and the
//! opencode `opencode.db` is read read-only via `rusqlite` through
//! [`crate::sqlite_ro::open_sqlite_readonly`].
//!
//! Engine lookup deliberately mirrors JS `getEngineSpec(engine)`: an exact
//! `engines.json` key match only (no case folding, no alias resolution);
//! unknown engines degrade to `{ ok: true, model: null, effort: null,
//! extraArgs: [], preserveConfigYml: false, ompConfigPath: null,
//! reason: "runtime_model_not_found" }`.

use crate::spec::load_raw_engines_json;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// `{ model, effort }` pair returned by the extraction primitives.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SessionRuntimeConfig {
    pub model: Option<String>,
    pub effort: Option<String>,
}

/// Result of `--resume-runtime`; serializes exactly like the JS JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ResumeRuntimeResult {
    pub ok: bool,
    pub engine: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// Reserved for callers that want to tag provenance. The JS CLI never
    /// emits a `source` field, so this is skipped when `None` (the normal
    /// case) to keep the serialized form field-for-field identical.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default)]
    pub extra_args: Vec<String>,
    #[serde(default)]
    pub preserve_config_yml: bool,
    #[serde(default)]
    pub omp_config_path: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
}

/// Read-only probe context: the Rust analogue of the JS `opts`/`ctx`
/// objects.  Mirrors agent-panel's `PanelResumeRuntimeProbe`
/// (`fg_pid`, `term_pid`, `fg_argv`, `screen_text`, `config_dir`, `home`)
/// plus the remaining JS options (`session_id`, `cwd`, `proc_root`,
/// `jsonl_path`, `explicit_model`, `explicit_effort`, `opencode_db_path`,
/// `read_settings`, `env`).
///
/// `env` mirrors JS `ctx.env`: when `Some`, it is authoritative for
/// `ctxEnvValue` (a missing key yields `None` instead of falling back to
/// `/proc/<fgPid>/environ` or the process environment).  Panel/CLI callers
/// leave it `None` for exact JS CLI semantics; tests use `Some(empty)` to
/// isolate from host pollution.
#[derive(Debug, Clone, Default)]
pub struct ResumeRuntimeProbe {
    pub fg_pid: Option<u32>,
    pub term_pid: Option<u32>,
    pub fg_argv: Vec<String>,
    /// Joined-string form of fg argv (JS `fgArgv` string shape). Used only
    /// when `fg_argv` is empty and no live `/proc/<fgPid>/cmdline` exists.
    pub fg_argv_text: Option<String>,
    pub screen_text: Option<String>,
    pub config_dir: Option<PathBuf>,
    pub home: Option<PathBuf>,
    pub proc_root: Option<PathBuf>,
    pub env: Option<BTreeMap<String, String>>,
    pub session_id: Option<String>,
    pub cwd: Option<PathBuf>,
    pub jsonl_path: Option<PathBuf>,
    pub explicit_model: Option<String>,
    pub explicit_effort: Option<String>,
    pub opencode_db_path: Option<PathBuf>,
    /// JS `ctx.readSettings === true` (legacy fgArgv-only mode otherwise).
    pub read_settings: bool,
    pub engines_json_override: Option<PathBuf>,
    pub data_dir: Option<PathBuf>,
}

// ===== engine catalog (engines.json) =====

#[derive(Debug, Clone)]
struct EngineCatalog {
    engines: Map<String, Value>,
    load_failed: bool,
}

fn load_catalog(probe: &ResumeRuntimeProbe) -> EngineCatalog {
    match load_raw_engines_json(
        probe.engines_json_override.as_deref(),
        probe.data_dir.as_deref(),
        probe.home.as_deref(),
    ) {
        Ok((value, _)) => {
            let engines = value
                .get("engines")
                .and_then(Value::as_object)
                .cloned()
                .or_else(|| value.as_object().cloned())
                .unwrap_or_default();
            EngineCatalog {
                engines,
                load_failed: false,
            }
        }
        Err(_) => EngineCatalog {
            engines: Map::new(),
            load_failed: true,
        },
    }
}

fn load_catalog_default() -> EngineCatalog {
    load_catalog(&ResumeRuntimeProbe::default())
}

impl EngineCatalog {
    /// JS `getEngineSpec`: exact key lookup only.
    fn spec(&self, engine: &str) -> Option<&Value> {
        if engine.is_empty() {
            // JS: loadEngines().engines[''] is undefined, same result.
            return self.engines.get(engine);
        }
        self.engines.get(engine)
    }
    fn rotate_spec<'a>(&'a self, engine: &str) -> Option<&'a Value> {
        self.spec(engine).and_then(|s| s.get("rotate"))
    }
    fn validate_effort(&self, engine: &str, effort: Option<&str>) -> Option<String> {
        let raw = effort.map(js_trim).unwrap_or("").to_lowercase();
        if raw.is_empty() {
            return None;
        }
        let allowed = self
            .rotate_spec(engine)
            .and_then(|r| r.get("allowedEfforts"))
            .and_then(Value::as_array)?;
        if allowed.is_empty() {
            return None;
        }
        let hit = allowed.iter().any(|item| {
            item.as_str()
                .map(|s| js_trim(s).to_lowercase() == raw)
                .unwrap_or(false)
        });
        hit.then_some(raw)
    }
}

/// JS `validateEngineEffort` (exact engine key; case-insensitive value).
pub fn validate_engine_effort(engine: &str, effort: Option<&str>) -> Option<String> {
    load_catalog_default().validate_effort(engine, effort)
}

// ===== small JS-semantics helpers =====

fn is_js_ws(c: char) -> bool {
    c.is_whitespace() || c == '\u{FEFF}'
}

fn js_trim(s: &str) -> &str {
    s.trim_matches(is_js_ws)
}

fn trimmed_non_empty(s: &str) -> Option<String> {
    let t = js_trim(s);
    (!t.is_empty()).then(|| t.to_string())
}

fn contains_js_ws(s: &str) -> bool {
    s.chars().any(is_js_ws)
}

/// `firstNonEmpty(...values)` — first string with non-whitespace content,
/// returned trimmed.
fn first_non_empty(values: Vec<Option<String>>) -> Option<String> {
    for s in values.into_iter().flatten() {
        if let Some(t) = trimmed_non_empty(&s) {
            return Some(t);
        }
    }
    None
}

fn value_as_trimmed_string(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str).and_then(trimmed_non_empty)
}

fn obj_str_trimmed(obj: &Value, key: &str) -> Option<String> {
    value_as_trimmed_string(obj.get(key))
}

/// JS `String(value)` for the scalar shapes engines.json uses for flags.
fn js_string_of_value(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(_) => String::new(),
    }
}

fn spec_flag(spec: &Value, key: &str) -> String {
    js_trim(&js_string_of_value(spec.get(key))).to_string()
}

// ===== path helpers (POSIX `path.join`/`basename`/`dirname` semantics) =====

fn js_join(parts: &[&str]) -> String {
    let mut is_abs = false;
    let mut stack: Vec<String> = Vec::new();
    for part in parts {
        if part.starts_with('/') && stack.is_empty() && !is_abs {
            is_abs = true;
        }
        for comp in part.split('/') {
            match comp {
                "" | "." => {}
                ".." => {
                    if let Some(last) = stack.last() {
                        if last != ".." {
                            stack.pop();
                            continue;
                        }
                    }
                    if !is_abs {
                        stack.push("..".to_string());
                    }
                }
                other => stack.push(other.to_string()),
            }
        }
    }
    let joined = stack.join("/");
    if is_abs {
        format!("/{joined}")
    } else if joined.is_empty() {
        ".".to_string()
    } else {
        joined
    }
}

fn path_basename_str(p: &str) -> String {
    let trimmed = p.trim_end_matches('/');
    if trimmed.is_empty() {
        return if p.starts_with('/') {
            "/".to_string()
        } else {
            String::new()
        };
    }
    match trimmed.rfind('/') {
        Some(idx) => trimmed[idx + 1..].to_string(),
        None => trimmed.to_string(),
    }
}

fn path_dirname_str(p: &str) -> String {
    let trimmed = p.trim_end_matches('/');
    if trimmed.is_empty() {
        return if p.starts_with('/') { "/".to_string() } else { ".".to_string() };
    }
    match trimmed.rfind('/') {
        None => ".".to_string(),
        Some(0) => "/".to_string(),
        Some(idx) => trimmed[..idx].to_string(),
    }
}

fn path_exists(p: &str) -> bool {
    Path::new(p).exists()
}

fn path_is_file(p: &str) -> bool {
    Path::new(p).is_file()
}

fn realpath_str(p: &str) -> Option<String> {
    std::fs::canonicalize(p)
        .ok()
        .map(|c| c.to_string_lossy().into_owned())
}

fn absolutize_str(p: &str) -> String {
    if Path::new(p).is_absolute() {
        return js_join(&[p]);
    }
    match std::env::current_dir() {
        Ok(cwd) => js_join(&[&cwd.to_string_lossy(), p]),
        Err(_) => js_join(&[p]),
    }
}

fn is_path_under(p: &str, root: &str) -> bool {
    let a = absolutize_str(p);
    let b = absolutize_str(root);
    if a == b {
        return true;
    }
    let prefix = if b.ends_with('/') { b.clone() } else { format!("{b}/") };
    a.starts_with(&prefix)
}

// ===== homedir / passwd / tilde =====

fn current_uid() -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Ok(meta) = std::fs::metadata("/proc/self") {
            return Some(meta.uid());
        }
    }
    std::env::var("UID").ok().and_then(|s| js_trim(&s).parse().ok())
}

fn passwd_home() -> Option<String> {
    static CACHE: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    CACHE
        .get_or_init(|| {
            let uid = current_uid()?;
            let text = std::fs::read_to_string("/etc/passwd").ok()?;
            for line in text.lines() {
                let fields: Vec<&str> = line.split(':').collect();
                if fields.len() >= 6
                    && fields[2].parse::<u32>().ok() == Some(uid) {
                        let home = fields[5];
                        if !home.is_empty() {
                            return Some(home.to_string());
                        }
                    }
            }
            None
        })
        .clone()
}

/// Node `os.homedir()` on POSIX: `$HOME` when set (even empty), else passwd.
fn homedir_js() -> String {
    static CACHE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    CACHE
        .get_or_init(|| {
            if let Ok(v) = std::env::var("HOME") {
                return v;
            }
            passwd_home().unwrap_or_default()
        })
        .clone()
}

/// Node `os.userInfo().homedir`: passwd entry, ignoring `$HOME`.
fn real_host_home() -> Option<String> {
    passwd_home()
}

fn expand_tilde(s: &str) -> String {
    expand_tilde_with(&homedir_js(), s)
}

fn expand_tilde_with(home: &str, s: &str) -> String {
    if s == "~" {
        home.to_string()
    } else if let Some(rest) = s.strip_prefix("~/") {
        js_join(&[home, rest])
    } else {
        s.to_string()
    }
}

fn is_under_real_host_home(p: &str) -> bool {
    if p.is_empty() {
        return false;
    }
    match real_host_home() {
        Some(real) => is_path_under(p, &real),
        None => false,
    }
}

fn dedupe_paths(list: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for p in list {
        if p.is_empty() || !seen.insert(p.clone()) {
            continue;
        }
        out.push(p);
    }
    out
}

// ===== /proc readers =====

fn proc_root_str(probe: &ResumeRuntimeProbe) -> String {
    match probe.proc_root.as_deref() {
        Some(p) if !p.as_os_str().is_empty() => p.to_string_lossy().into_owned(),
        _ => "/proc".to_string(),
    }
}

fn read_proc_env_var(pid: Option<u32>, name: &str, proc_root: &str) -> Option<String> {
    let pid = pid?;
    if pid == 0 || name.is_empty() {
        return None;
    }
    let raw = std::fs::read(Path::new(proc_root).join(pid.to_string()).join("environ")).ok()?;
    let text = String::from_utf8_lossy(&raw);
    let prefix = format!("{name}=");
    for part in text.split('\0') {
        if let Some(rest) = part.strip_prefix(&prefix) {
            let val = js_trim(rest);
            return (!val.is_empty()).then(|| val.to_string());
        }
    }
    None
}

fn is_pid_alive(pid: Option<u32>, proc_root: &str) -> bool {
    let Some(pid) = pid else { return false };
    if pid == 0 {
        return false;
    }
    let pdir = Path::new(proc_root).join(pid.to_string());
    match std::fs::read_to_string(pdir.join("stat")) {
        Ok(stat) => {
            let Some(rp) = stat.rfind(')') else {
                return false;
            };
            let ch = stat[rp + 2..].chars().next();
            matches!(ch, Some(c) if c != 'Z' && c != 'X' && c != 'x')
        }
        Err(e) => {
            if matches!(e.kind(), std::io::ErrorKind::NotFound) {
                false
            } else {
                pdir.exists()
            }
        }
    }
}

fn read_proc_cmdline_tokens(pid: Option<u32>, proc_root: &str) -> Vec<String> {
    let Some(pid) = pid else { return Vec::new() };
    if pid == 0 {
        return Vec::new();
    }
    match std::fs::read_to_string(
        Path::new(proc_root).join(pid.to_string()).join("cmdline"),
    ) {
        Ok(text) => text.split('\0').filter(|s| !s.is_empty()).map(str::to_string).collect(),
        Err(_) => Vec::new(),
    }
}

struct ProcStatInfo {
    comm: String,
    ppid: Option<u32>,
}

fn read_proc_stat_info(pid: u32, proc_root: &str) -> Option<ProcStatInfo> {
    let stat = std::fs::read_to_string(Path::new(proc_root).join(pid.to_string()).join("stat"))
        .ok()?;
    let lp = stat.find('(')?;
    let rp = stat.rfind(')')?;
    if rp < lp {
        return None;
    }
    let comm = stat[lp + 1..rp].to_string();
    let rest = stat[rp + 2..].trim_start();
    let mut fields = rest.split_whitespace();
    let _state = fields.next().unwrap_or("");
    let ppid = fields
        .next()
        .and_then(|f| f.parse::<u32>().ok())
        .filter(|p| *p > 0);
    Some(ProcStatInfo { comm, ppid })
}

/// JS `tokenizeArgv` for string input (single/double quotes + backslash).
pub fn tokenize_argv(fg_argv: &str) -> Vec<String> {
    let s = js_trim(fg_argv);
    if s.is_empty() {
        return Vec::new();
    }
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut esc = false;
    let mut has = false;
    for ch in s.chars() {
        if esc {
            cur.push(ch);
            esc = false;
            has = true;
            continue;
        }
        match quote {
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                } else {
                    cur.push(ch);
                }
                continue;
            }
            Some('"') => {
                if ch == '"' {
                    quote = None;
                } else if ch == '\\' {
                    esc = true;
                } else {
                    cur.push(ch);
                }
                continue;
            }
            _ => {}
        }
        if ch == '\'' || ch == '"' {
            quote = Some(ch);
            has = true;
            continue;
        }
        if ch == '\\' {
            esc = true;
            has = true;
            continue;
        }
        if is_js_ws(ch) {
            if !cur.is_empty() || has {
                out.push(std::mem::take(&mut cur));
                has = false;
            }
            continue;
        }
        cur.push(ch);
        has = true;
    }
    if !cur.is_empty() || has {
        out.push(cur);
    }
    out
}

/// JS `stripAnsi` from hc.mjs: ANSI_RE removal + `\r` removal.
fn strip_ansi(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c != '\u{1B}' {
            out.push(c);
            i += 1;
            continue;
        }
        // ESC sequence?
        let Some(&next) = chars.get(i + 1) else {
            out.push(c);
            i += 1;
            continue;
        };
        let code = next as u32;
        if ('@'..='Z').contains(&next) || ('\\'..='_').contains(&next) {
            i += 2;
            continue;
        }
        if next == '[' {
            // CSI: \[[0-?]*[ -/]*[@-~]
            let mut j = i + 2;
            while j < chars.len() && ('0'..='?').contains(&chars[j]) {
                j += 1;
            }
            while j < chars.len() && (' '..='/').contains(&chars[j]) {
                j += 1;
            }
            if j < chars.len() && ('@'..='~').contains(&chars[j]) {
                i = j + 1;
                continue;
            }
            // incomplete CSI: no regex match, keep ESC literally.
            out.push(c);
            i += 1;
            continue;
        }
        if next == ']' {
            // OSC: \][^\x07\x1B]*(?:\x07|\x1B\\)
            let mut j = i + 2;
            let mut consumed: Option<usize> = None;
            while j < chars.len() {
                if chars[j] == '\u{7}' {
                    consumed = Some(j + 1);
                    break;
                }
                if chars[j] == '\u{1B}' {
                    if chars.get(j + 1) == Some(&'\\') {
                        consumed = Some(j + 2);
                    }
                    break;
                }
                j += 1;
            }
            match consumed {
                Some(end) => {
                    i = end;
                    continue;
                }
                None => {
                    out.push(c);
                    i += 1;
                    continue;
                }
            }
        }
        let _ = code;
        out.push(c);
        i += 1;
    }
    out.chars().filter(|c| *c != '\r').collect()
}

// ===== ordered JSON (settings `--settings <json>` manipulation) =====
//
// serde_json's default Map is a BTreeMap (keys sorted), but JS
// JSON.parse + JSON.stringify preserve insertion order.  `--settings`
// round-trips in stripModelEffortArgs must therefore use an order-
// preserving representation.  This small parser covers the JSON grammar
// JS accepts; numbers keep their raw token text.

#[derive(Debug, Clone, PartialEq)]
enum OrderedJson {
    Null,
    Bool(bool),
    Number(String),
    String(String),
    Array(Vec<OrderedJson>),
    Object(Vec<(String, OrderedJson)>),
}

struct OrderedParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> OrderedParser<'a> {
    fn new(s: &'a str) -> Self {
        Self { bytes: s.as_bytes(), pos: 0 }
    }
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }
    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }
    fn parse_value(&mut self) -> Option<OrderedJson> {
        self.skip_ws();
        match self.peek()? {
            b'{' => self.parse_object(),
            b'[' => self.parse_array(),
            b'"' => self.parse_string().map(OrderedJson::String),
            b't' => self.parse_lit("true").map(|_| OrderedJson::Bool(true)),
            b'f' => self.parse_lit("false").map(|_| OrderedJson::Bool(false)),
            b'n' => self.parse_lit("null").map(|_| OrderedJson::Null),
            b'-' | b'0'..=b'9' => self.parse_number(),
            _ => None,
        }
    }
    fn parse_lit(&mut self, lit: &str) -> Option<()> {
        if self.bytes[self.pos..].starts_with(lit.as_bytes()) {
            self.pos += lit.len();
            Some(())
        } else {
            None
        }
    }
    fn parse_number(&mut self) -> Option<OrderedJson> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        // int part
        match self.peek()? {
            b'0' => self.pos += 1,
            b'1'..=b'9' => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return None,
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return None;
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return None;
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        Some(OrderedJson::Number(
            String::from_utf8_lossy(&self.bytes[start..self.pos]).into_owned(),
        ))
    }
    fn parse_hex4(&mut self) -> Option<u32> {
        if self.pos + 4 > self.bytes.len() {
            return None;
        }
        let s = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4]).ok()?;
        let v = u32::from_str_radix(s, 16).ok()?;
        self.pos += 4;
        Some(v)
    }
    fn push_code_unit(out: &mut String, unit: u32) {
        // JS strings are UTF-16; lone surrogates re-encode as U+FFFD in
        // Rust lossy terms is lossy, so instead emit the raw escape text
        // via char::from_u32 fallback — settings values are ordinary text
        // in practice and surrogate pairs are combined by the caller.
        match char::from_u32(unit) {
            Some(c) => out.push(c),
            None => out.push('\u{FFFD}'),
        }
    }
    fn parse_string(&mut self) -> Option<String> {
        if self.peek() != Some(b'"') {
            return None;
        }
        self.pos += 1;
        let mut out = String::new();
        loop {
            let b = self.peek()?;
            self.pos += 1;
            match b {
                b'"' => return Some(out),
                b'\\' => {
                    let e = self.peek()?;
                    self.pos += 1;
                    match e {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{C}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let u = self.parse_hex4()?;
                            if (0xD800..0xDC00).contains(&u) {
                                // high surrogate: try pair
                                if self.bytes[self.pos..].starts_with(b"\\u") {
                                    let save = self.pos;
                                    self.pos += 2;
                                    let u2 = self.parse_hex4()?;
                                    if (0xDC00..0xE000).contains(&u2) {
                                        let c = 0x10000 + ((u - 0xD800) << 10) + (u2 - 0xDC00);
                                        Self::push_code_unit(&mut out, c);
                                    } else {
                                        self.pos = save;
                                        Self::push_code_unit(&mut out, u);
                                    }
                                } else {
                                    Self::push_code_unit(&mut out, u);
                                }
                            } else {
                                Self::push_code_unit(&mut out, u);
                            }
                        }
                        _ => return None,
                    }
                }
                0x00..=0x1F => return None,
                _ => {
                    // copy one UTF-8 char starting at b
                    let start = self.pos - 1;
                    let rest = std::str::from_utf8(&self.bytes[start..]).ok()?;
                    let ch = rest.chars().next()?;
                    out.push(ch);
                    self.pos = start + ch.len_utf8();
                }
            }
        }
    }
    fn parse_array(&mut self) -> Option<OrderedJson> {
        self.pos += 1; // '['
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Some(OrderedJson::Array(items));
        }
        loop {
            items.push(self.parse_value()?);
            self.skip_ws();
            match self.peek()? {
                b',' => {
                    self.pos += 1;
                }
                b']' => {
                    self.pos += 1;
                    return Some(OrderedJson::Array(items));
                }
                _ => return None,
            }
        }
    }
    fn parse_object(&mut self) -> Option<OrderedJson> {
        self.pos += 1; // '{'
        let mut entries: Vec<(String, OrderedJson)> = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Some(OrderedJson::Object(entries));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return None;
            }
            self.pos += 1;
            let value = self.parse_value()?;
            // JS object semantics: duplicate key keeps first position,
            // last value wins.
            if let Some(slot) = entries.iter_mut().find(|(k, _)| *k == key) {
                slot.1 = value;
            } else {
                entries.push((key, value));
            }
            self.skip_ws();
            match self.peek()? {
                b',' => {
                    self.pos += 1;
                }
                b'}' => {
                    self.pos += 1;
                    return Some(OrderedJson::Object(entries));
                }
                _ => return None,
            }
        }
    }
    fn parse_top(&mut self) -> Option<OrderedJson> {
        let v = self.parse_value()?;
        self.skip_ws();
        if self.pos != self.bytes.len() {
            return None;
        }
        Some(v)
    }
}

fn parse_ordered_json(text: &str) -> Option<OrderedJson> {
    OrderedParser::new(text).parse_top()
}

fn write_json_string(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{C}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn stringify_ordered(v: &OrderedJson) -> String {
    let mut out = String::new();
    write_ordered(v, &mut out);
    out
}

fn write_ordered(v: &OrderedJson, out: &mut String) {
    match v {
        OrderedJson::Null => out.push_str("null"),
        OrderedJson::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        OrderedJson::Number(n) => out.push_str(n),
        OrderedJson::String(s) => write_json_string(s, out),
        OrderedJson::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_ordered(item, out);
            }
            out.push(']');
        }
        OrderedJson::Object(entries) => {
            out.push('{');
            for (i, (k, val)) in entries.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_json_string(k, out);
                out.push(':');
                write_ordered(val, out);
            }
            out.push('}');
        }
    }
}

fn ordered_object_get<'a>(v: &'a OrderedJson, key: &str) -> Option<&'a OrderedJson> {
    match v {
        OrderedJson::Object(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, val)| val),
        _ => None,
    }
}

#[derive(Debug, PartialEq)]
enum SettingsStrip {
    Untouched,
    RemoveAll,
    Replaced(String),
}

/// JS `settingsJsonWithoutKey(raw, key)`.
fn settings_json_without_key(raw: Option<&str>, key: &str) -> SettingsStrip {
    let Some(raw) = raw else {
        return SettingsStrip::Untouched;
    };
    if js_trim(raw).is_empty() {
        return SettingsStrip::Untouched;
    }
    let Some(OrderedJson::Object(entries)) = parse_ordered_json(raw) else {
        return SettingsStrip::Untouched;
    };
    let mut rest: Vec<(String, OrderedJson)> = entries;
    let mut touched = false;
    if let Some(idx) = rest.iter().position(|(k, _)| k == key) {
        rest.remove(idx);
        touched = true;
    }
    if key == "effortLevel" {
        if let Some(env_idx) = rest.iter().position(|(k, _)| k == "env") {
            let is_obj = matches!(rest[env_idx].1, OrderedJson::Object(_));
            if is_obj {
                let mut env_entries = match rest[env_idx].1.clone() {
                    OrderedJson::Object(e) => e,
                    _ => unreachable!(),
                };
                if let Some(eidx) = env_entries.iter().position(|(k, _)| k == "CLAUDE_CODE_EFFORT_LEVEL") {
                    env_entries.remove(eidx);
                    touched = true;
                    if env_entries.is_empty() {
                        rest.remove(env_idx);
                    } else {
                        rest[env_idx].1 = OrderedJson::Object(env_entries);
                    }
                }
            }
        }
    }
    if !touched {
        return SettingsStrip::Untouched;
    }
    if rest.is_empty() {
        SettingsStrip::RemoveAll
    } else {
        SettingsStrip::Replaced(stringify_ordered(&OrderedJson::Object(rest)))
    }
}

/// JS `agySettingsJsonModel`.
fn agy_settings_json_model(raw: Option<&str>) -> Option<String> {
    let raw = raw?;
    if js_trim(raw).is_empty() {
        return None;
    }
    let parsed = parse_ordered_json(raw)?;
    match ordered_object_get(&parsed, "model") {
        Some(OrderedJson::String(s)) if !js_trim(s).is_empty() => Some(s.clone()),
        _ => None,
    }
}

// ===== text file readers (read-only) =====

fn read_text_file_safe(path: &str) -> Option<String> {
    if path.is_empty() {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

fn read_json_object_safe(path: &str) -> Option<Value> {
    let text = read_text_file_safe(path)?;
    let parsed: Value = serde_json::from_str(&text).ok()?;
    match parsed {
        Value::Object(_) => Some(parsed),
        _ => None,
    }
}

fn read_file_tail_lines_utf8(path: &str, max_bytes: u64) -> Vec<String> {
    let Ok(mut file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let Ok(size) = file.metadata().map(|m| m.len()) else {
        return Vec::new();
    };
    if size == 0 {
        return Vec::new();
    }
    let start = size.saturating_sub(max_bytes);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut buf = Vec::new();
    if file.read_to_end(&mut buf).is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<String> = text.split('\n').map(str::to_string).collect();
    if start > 0 && !lines.is_empty() {
        lines.remove(0);
    }
    lines
}

fn read_file_head_utf8(path: &str, max_bytes: usize) -> String {
    let Ok(mut file) = std::fs::File::open(path) else {
        return String::new();
    };
    let mut buf = vec![0u8; max_bytes];
    match file.read(&mut buf) {
        Ok(n) => String::from_utf8_lossy(&buf[..n]).into_owned(),
        Err(_) => String::new(),
    }
}

fn stat_size_or_null(p: &str) -> Option<u64> {
    std::fs::metadata(p).ok().map(|m| m.len())
}

fn stat_mtime(p: &str) -> Option<std::time::SystemTime> {
    std::fs::metadata(p).ok().and_then(|m| m.modified().ok())
}

// ===== TOML/YAML scalar parsers =====

fn strip_inline_comment(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut quote: Option<char> = None;
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if let Some(q) = quote {
            if ch == '\\' && q == '"' {
                i += 2;
                continue;
            }
            if ch == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if ch == '"' || ch == '\'' {
            quote = Some(ch);
            i += 1;
            continue;
        }
        if ch == '#' && (i == 0 || is_js_ws(chars[i - 1])) {
            return chars[..i].iter().collect();
        }
        i += 1;
    }
    line.to_string()
}

fn parse_scalar_token(raw: &str) -> Option<String> {
    let s = js_trim(raw);
    if s.is_empty() {
        return None;
    }
    let chars: Vec<char> = s.chars().collect();
    if chars.len() >= 2 && chars[0] == '"' && chars[chars.len() - 1] == '"' {
        if let Ok(parsed) = serde_json::from_str::<String>(s) {
            return Some(parsed);
        }
        return Some(chars[1..chars.len() - 1].iter().collect());
    }
    if chars.len() >= 2 && chars[0] == '\'' && chars[chars.len() - 1] == '\'' {
        return Some(chars[1..chars.len() - 1].iter().collect());
    }
    Some(s.to_string())
}

fn split_cr_lines(text: &str) -> Vec<String> {
    text.split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l).to_string())
        .collect()
}

fn parse_top_level_toml_scalar(text: &str, key: &str) -> Option<String> {
    for raw_line in split_cr_lines(text) {
        let stripped = strip_inline_comment(&raw_line);
        let line_owned = stripped;
        let line = js_trim(&line_owned);
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            break;
        }
        let Some(eqpos) = line.find('=') else {
            continue;
        };
        if js_trim(&line[..eqpos]) != key {
            continue;
        }
        return parse_scalar_token(js_trim(&line[eqpos + 1..]));
    }
    None
}

const EFFORT_NAMES: &[&str] = &[
    "off", "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra", "persistent",
    "auto",
];

fn split_model_effort_value(value: &str) -> (Option<String>, Option<String>) {
    let s = js_trim(value);
    if s.is_empty() {
        return (None, None);
    }
    // /^(.+):([A-Za-z][A-Za-z0-9_-]*)$/ — suffix cannot contain ':',
    // so the separator must be the last ':'.
    if let Some(colon) = s.rfind(':') {
        if colon > 0 {
            let suffix = &s[colon + 1..];
            let mut chars = suffix.chars();
            let valid = matches!(chars.next(), Some(c) if c.is_ascii_alphabetic())
                && suffix
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
            if valid && EFFORT_NAMES.contains(&suffix.to_lowercase().as_str()) {
                return (
                    trimmed_non_empty(&s[..colon]),
                    Some(suffix.to_lowercase()),
                );
            }
        }
    }
    (Some(s.to_string()), None)
}

struct OmpConfigParsed {
    default_model: Option<String>,
    thinking_levels: BTreeMap<String, String>,
}

/// JS `parseOmpConfigText`.
fn parse_omp_config_text(text: &str) -> OmpConfigParsed {
    let mut result = OmpConfigParsed {
        default_model: None,
        thinking_levels: BTreeMap::new(),
    };
    let mut section: Option<String> = None;
    for raw_line in split_cr_lines(text) {
        let line = strip_inline_comment(&raw_line);
        if js_trim(&line).is_empty() {
            continue;
        }
        // top-level key: /^([A-Za-z0-9_.-]+)\s*:\s*(.*)$/ on untrimmed line
        let top_key: Option<(String, String)> = {
            let bytes: Vec<char> = line.chars().collect();
            let mut idx = 0;
            while idx < bytes.len()
                && (bytes[idx].is_ascii_alphanumeric() || matches!(bytes[idx], '_' | '.' | '-'))
            {
                idx += 1;
            }
            if idx > 0 {
                let mut j = idx;
                while j < bytes.len() && is_js_ws(bytes[j]) {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == ':' {
                    j += 1;
                    while j < bytes.len() && is_js_ws(bytes[j]) {
                        j += 1;
                    }
                    let key: String = bytes[..idx].iter().collect();
                    let rest: String = bytes[j..].iter().collect();
                    Some((key, rest))
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some((key, rest)) = top_key {
            section = Some(key.clone());
            if key == "modelRoles" {
                if let Some(v) = parse_scalar_token(&rest) {
                    if let Some(t) = trimmed_non_empty(&v) {
                        result.default_model = Some(t);
                    }
                }
            }
            continue;
        }
        // indented: /^\s+("<...>"|'<...>'|[^:]+?)\s*:\s*(.+?)\s*$/
        let Some(first) = line.chars().next() else { continue };
        if !is_js_ws(first) {
            continue;
        }
        let after_indent = line.trim_start_matches(is_js_ws);
        let (key_token, value_token): (String, String) =
            if let Some(after_q) = after_indent.strip_prefix('"') {
                match after_q.find('"') {
                    Some(rel) => {
                        let key_end = 1 + rel + 1; // include closing quote
                        let rest = &after_indent[key_end..];
                        let rest_t = rest.trim_start_matches(is_js_ws);
                        if let Some(v) = rest_t.strip_prefix(':') {
                            (after_indent[..key_end].to_string(), v.to_string())
                        } else {
                            continue;
                        }
                    }
                    None => continue,
                }
            } else if let Some(after_q) = after_indent.strip_prefix('\'') {
                match after_q.find('\'') {
                    Some(rel) => {
                        let key_end = 1 + rel + 1;
                        let rest = &after_indent[key_end..];
                        let rest_t = rest.trim_start_matches(is_js_ws);
                        if let Some(v) = rest_t.strip_prefix(':') {
                            (after_indent[..key_end].to_string(), v.to_string())
                        } else {
                            continue;
                        }
                    }
                    None => continue,
                }
        } else {
            match after_indent.find(':') {
                Some(cpos) => (
                    after_indent[..cpos].to_string(),
                    after_indent[cpos + 1..].to_string(),
                ),
                None => continue,
            }
        };
        let Some(key) = parse_scalar_token(&key_token) else { continue };
        let Some(value) = parse_scalar_token(&value_token) else { continue };
        let key_t = js_trim(&key);
        let value_t = js_trim(&value);
        if key_t.is_empty() || value_t.is_empty() {
            continue;
        }
        match section.as_deref() {
            Some("modelRoles") if key_t == "default" => {
                result.default_model = Some(value_t.to_string());
            }
            Some("modelThinkingLevels") => {
                result.thinking_levels.insert(key_t.to_string(), value_t.to_string());
            }
            _ => {}
        }
    }
    result
}

// ===== ctx helpers =====

fn probe_opt_str(p: &Option<PathBuf>) -> Option<String> {
    p.as_ref().map(|x| x.to_string_lossy().into_owned())
}

fn ctx_env_value(ctx: &ResumeRuntimeProbe, name: &str) -> Option<String> {
    if let Some(env) = &ctx.env {
        return env.get(name).and_then(|v| trimmed_non_empty(v));
    }
    let proc_root = proc_root_str(ctx);
    if let Some(v) = read_proc_env_var(ctx.fg_pid, name, &proc_root) {
        return Some(v);
    }
    std::env::var(name).ok().and_then(|v| trimmed_non_empty(&v))
}

fn ctx_home_dir(ctx: &ResumeRuntimeProbe) -> String {
    if let Some(home) = ctx.home.as_ref() {
        let s = home.to_string_lossy();
        if let Some(t) = trimmed_non_empty(&s) {
            return expand_tilde(&t);
        }
    }
    if let Some(env_home) = ctx_env_value(ctx, "HOME") {
        return expand_tilde(&env_home);
    }
    expand_tilde("~")
}

fn resolve_engine_config_file(
    ctx: &ResumeRuntimeProbe,
    env_names: &[&str],
    default_rel: &str,
    file_name: &str,
) -> String {
    if let Some(cfg) = ctx.config_dir.as_ref() {
        let s = cfg.to_string_lossy();
        if let Some(t) = trimmed_non_empty(&s) {
            let explicit = expand_tilde(&t);
            return if path_basename_str(&explicit) == file_name {
                explicit
            } else {
                js_join(&[&explicit, file_name])
            };
        }
    }
    for name in env_names {
        if let Some(v) = ctx_env_value(ctx, name) {
            let dir = expand_tilde(&v);
            return if path_basename_str(&dir) == file_name {
                dir
            } else {
                js_join(&[&dir, file_name])
            };
        }
    }
    let home = ctx_home_dir(ctx);
    if !default_rel.is_empty() {
        js_join(&[&home, default_rel, file_name])
    } else {
        js_join(&[&home, file_name])
    }
}

fn opencode_config_file_path(ctx: &ResumeRuntimeProbe) -> String {
    if let Some(cfg) = ctx.config_dir.as_ref() {
        let s = cfg.to_string_lossy();
        if let Some(t) = trimmed_non_empty(&s) {
            let d = expand_tilde(&t);
            return if path_basename_str(&d) == "opencode.json" {
                d
            } else {
                js_join(&[&d, "opencode.json"])
            };
        }
    }
    if let Some(config_home) = ctx_env_value(ctx, "XDG_CONFIG_HOME") {
        js_join(&[&expand_tilde(&config_home), "opencode", "opencode.json"])
    } else {
        js_join(&[&ctx_home_dir(ctx), ".config", "opencode", "opencode.json"])
    }
}

/// JS `engineSettingsFilePath`. `catalog` unused except for signature parity
/// with the JS dispatch (paths here are engine-name based, as in JS).
fn engine_settings_file_path(engine: &str, ctx: &ResumeRuntimeProbe) -> Option<String> {
    match engine {
        "claude" => Some(resolve_engine_config_file(
            ctx,
            &["CLAUDE_CONFIG_DIR"],
            ".claude",
            "settings.json",
        )),
        "codex" => Some(resolve_engine_config_file(
            ctx,
            &["CODEX_HOME"],
            ".codex",
            "config.toml",
        )),
        "agy" => Some(resolve_engine_config_file(
            ctx,
            &[],
            ".gemini/antigravity-cli",
            "settings.json",
        )),
        "pi" => Some(resolve_engine_config_file(
            ctx,
            &["PI_CODING_AGENT_DIR"],
            ".pi/agent",
            "settings.json",
        )),
        "omp" => Some(resolve_engine_config_file(
            ctx,
            &["PI_CODING_AGENT_DIR"],
            ".omp/agent",
            "config.yml",
        )),
        "kimi" => Some(resolve_engine_config_file(
            ctx,
            &["KIMI_CODE_HOME"],
            ".kimi-code",
            "config.toml",
        )),
        "opencode" => {
            if let Some(db) = ctx.opencode_db_path.as_ref() {
                let s = db.to_string_lossy();
                if let Some(t) = trimmed_non_empty(&s) {
                    return Some(expand_tilde(&t));
                }
            }
            let has_session = ctx
                .session_id
                .as_deref()
                .map(|s| !s.is_empty())
                .unwrap_or(false);
            if has_session {
                if let Some(data_home) = ctx_env_value(ctx, "XDG_DATA_HOME") {
                    return Some(js_join(&[
                        &expand_tilde(&data_home),
                        "opencode",
                        "opencode.db",
                    ]));
                }
                return Some(js_join(&[
                    &ctx_home_dir(ctx),
                    ".local",
                    "share",
                    "opencode",
                    "opencode.db",
                ]));
            }
            Some(opencode_config_file_path(ctx))
        }
        _ => None,
    }
}

fn is_legacy_fg_argv_only(ctx: &ResumeRuntimeProbe, toks_len: usize) -> bool {
    if toks_len == 0 {
        return false;
    }
    ctx.home.is_none()
        && ctx.config_dir.is_none()
        && ctx.fg_pid.is_none()
        && ctx.env.is_none()
        && ctx.session_id.is_none()
        && !ctx.read_settings
}

fn legacy_should_skip_settings(
    legacy_only: bool,
    file_path: Option<&str>,
) -> bool {
    if !legacy_only {
        return false;
    }
    match file_path {
        Some(p) => is_under_real_host_home(p),
        None => false,
    }
}

/// JS `sessionRuntimeFgTokens`.
fn session_runtime_fg_tokens(ctx: &ResumeRuntimeProbe, proc_root: &str) -> Vec<String> {
    if !ctx.fg_argv.is_empty() {
        return ctx
            .fg_argv
            .iter()
            .filter(|s| !s.is_empty())
            .cloned()
            .collect();
    }
    if let Some(pid) = ctx.fg_pid {
        if is_pid_alive(Some(pid), proc_root) {
            let toks = read_proc_cmdline_tokens(Some(pid), proc_root);
            if !toks.is_empty() {
                return toks;
            }
        }
    }
    match &ctx.fg_argv_text {
        Some(text) => tokenize_argv(text),
        None => Vec::new(),
    }
}

/// Raw fg tokens as the caller passed them (no /proc override), used by
/// codex session-pid collection (`extractRemoteSocketUri(fgArgv)`).
fn raw_fg_tokens(ctx: &ResumeRuntimeProbe) -> Vec<String> {
    if !ctx.fg_argv.is_empty() {
        return ctx
            .fg_argv
            .iter()
            .filter(|s| !s.is_empty())
            .cloned()
            .collect();
    }
    match &ctx.fg_argv_text {
        Some(text) => tokenize_argv(text),
        None => Vec::new(),
    }
}

// ===== settings runtimes =====

#[derive(Default, Clone)]
struct SettingsRuntime {
    model: Option<String>,
    effort: Option<String>,
    effort_hint: Option<String>,
    effort_by_base: Option<Value>,
    file: Option<String>,
}

fn claude_settings_runtime(ctx: &ResumeRuntimeProbe) -> SettingsRuntime {
    let file = engine_settings_file_path("claude", ctx);
    let mut out = SettingsRuntime { file, ..Default::default() };
    let Some(file) = out.file.clone() else { return out };
    let Some(settings) = read_json_object_safe(&file) else {
        return out;
    };
    out.model = obj_str_trimmed(&settings, "model");
    let model_settings = settings.get("modelSettings").filter(|v| v.is_object());
    if let Some(ms) = model_settings {
        let raw_model_key = settings
            .get("model")
            .and_then(Value::as_str)
            .map(str::to_string);
        for key in [out.model.clone(), raw_model_key] {
            let Some(key) = key else { continue };
            if js_trim(&key).is_empty() {
                continue;
            }
            let entry = ms
                .get(&key)
                .filter(|v| !v.is_null())
                .or_else(|| ms.get(js_trim(&key)));
            if let Some(eff) = entry.and_then(|e| value_as_trimmed_string(e.get("effortLevel"))) {
                out.effort = Some(eff);
                break;
            }
        }
        // JS loops [model, settings.model] with exact-key first then
        // trimmed-key per iteration; the loop above already tries exact
        // then trimmed for the trimmed `model` value.  settings.model raw
        // (untrimmed) is covered because obj_str_trimmed trims it and the
        // fallback lookup uses the trimmed form.
    }
    if out.effort.is_none() {
        out.effort = obj_str_trimmed(&settings, "effortLevel");
    }
    out
}

fn codex_settings_runtime(ctx: &ResumeRuntimeProbe) -> SettingsRuntime {
    let file = engine_settings_file_path("codex", ctx);
    let mut out = SettingsRuntime { file, ..Default::default() };
    let Some(file) = out.file.clone() else { return out };
    let Some(text) = read_text_file_safe(&file) else {
        return out;
    };
    out.model = parse_top_level_toml_scalar(&text, "model");
    out.effort = parse_top_level_toml_scalar(&text, "model_reasoning_effort");
    out
}

fn agy_settings_runtime(
    catalog: &EngineCatalog,
    ctx: &ResumeRuntimeProbe,
) -> SettingsRuntime {
    let file = engine_settings_file_path("agy", ctx);
    let mut out = SettingsRuntime { file, ..Default::default() };
    let Some(file) = out.file.clone() else { return out };
    let Some(settings) = read_json_object_safe(&file) else {
        return out;
    };
    if let Some(raw_model) = settings.get("model").and_then(Value::as_str) {
        if !js_trim(raw_model).is_empty() {
            if let Some(parsed) = agy_reverse_display_model(catalog, raw_model) {
                out.model = Some(parsed.0);
                out.effort_hint = parsed.1;
            }
        }
    }
    out.effort = obj_str_trimmed(&settings, "effort");
    if let Some(v) = settings.get("effortByBase") {
        if v.is_object() || v.is_array() {
            out.effort_by_base = Some(v.clone());
        }
    }
    out
}

fn pi_settings_runtime(ctx: &ResumeRuntimeProbe) -> SettingsRuntime {
    let file = engine_settings_file_path("pi", ctx);
    let mut out = SettingsRuntime { file, ..Default::default() };
    let Some(file) = out.file.clone() else { return out };
    let Some(settings) = read_json_object_safe(&file) else {
        return out;
    };
    let raw_model = obj_str_trimmed(&settings, "defaultModel");
    let provider = obj_str_trimmed(&settings, "defaultProvider");
    out.model = match (&raw_model, &provider) {
        (Some(m), Some(p)) if !m.contains('/') => Some(format!("{p}/{m}")),
        (Some(m), _) => Some(m.clone()),
        _ => None,
    };
    if let Some(levels) = settings.get("modelThinkingLevels").filter(|v| v.is_object()) {
        for key in [out.model.clone(), raw_model.clone()] {
            let Some(key) = key else { continue };
            if js_trim(&key).is_empty() {
                continue;
            }
            let val = levels
                .get(&key)
                .filter(|v| !v.is_null())
                .or_else(|| levels.get(js_trim(&key)))
                .and_then(Value::as_str)
                .and_then(trimmed_non_empty);
            if let Some(v) = val {
                out.effort = Some(v);
                break;
            }
        }
    }
    if out.effort.is_none() {
        out.effort = obj_str_trimmed(&settings, "defaultThinkingLevel");
    }
    out
}

fn omp_settings_runtime(ctx: &ResumeRuntimeProbe) -> SettingsRuntime {
    let file = engine_settings_file_path("omp", ctx);
    let mut out = SettingsRuntime { file, ..Default::default() };
    let Some(file) = out.file.clone() else { return out };
    if let Some(text) = read_text_file_safe(&file) {
        let parsed = parse_omp_config_text(&text);
        if let Some(dm) = parsed.default_model {
            let (model, effort) = split_model_effort_value(&dm);
            out.model = model;
            out.effort = effort;
        }
        if let Some(model) = out.model.clone() {
            if out.effort.is_none() {
                if let Some(per) = parsed.thinking_levels.get(&model) {
                    if let Some(t) = trimmed_non_empty(per) {
                        out.effort = Some(t);
                    }
                }
            }
        }
    }
    if out.effort.is_none() {
        let settings_path = js_join(&[&path_dirname_str(&file), "settings.json"]);
        if let Some(settings) = read_json_object_safe(&settings_path) {
            out.effort = obj_str_trimmed(&settings, "defaultThinkingLevel");
        }
    }
    out
}

fn kimi_settings_runtime(ctx: &ResumeRuntimeProbe) -> SettingsRuntime {
    let file = engine_settings_file_path("kimi", ctx);
    let mut out = SettingsRuntime { file, ..Default::default() };
    let Some(file) = out.file.clone() else { return out };
    let Some(text) = read_text_file_safe(&file) else {
        return out;
    };
    out.model = parse_top_level_toml_scalar(&text, "default_model")
        .or_else(|| parse_top_level_toml_scalar(&text, "model"));
    out.effort = parse_top_level_toml_scalar(&text, "effort")
        .or_else(|| parse_top_level_toml_scalar(&text, "default_effort"));
    out
}

fn parse_opencode_model_value(raw: Option<&Value>) -> (Option<String>, Option<String>) {
    let mut value: Value = raw.cloned().unwrap_or(Value::Null);
    if let Value::String(s) = &value {
        let t = js_trim(s).to_string();
        if t.is_empty() {
            return (None, None);
        }
        if t.starts_with('{') || t.starts_with('[') {
            match serde_json::from_str::<Value>(&t) {
                Ok(parsed) => value = parsed,
                Err(_) => return (None, None),
            }
        } else {
            let mut model_str = t.clone();
            let mut hash_effort: Option<String> = None;
            if let Some(hash) = t.find('#') {
                if hash > 0 {
                    hash_effort = Some(t[hash + 1..].to_string());
                    model_str = t[..hash].to_string();
                }
            }
            let (model, split_effort) = split_model_effort_value(&model_str);
            let effort = split_effort.or_else(|| {
                hash_effort.and_then(|h| {
                    let lower = js_trim(&h).to_lowercase();
                    (!lower.is_empty()).then_some(lower)
                })
            });
            return (model, effort);
        }
    }
    if let Value::Object(map) = &value {
        let pick = |keys: &[&str]| -> Option<Value> {
            for k in keys {
                if let Some(v) = map.get(*k) {
                    if !v.is_null() {
                        return Some(v.clone());
                    }
                }
            }
            None
        };
        let provider = pick(&["providerID", "providerId", "provider"]);
        let id = pick(&["id", "modelID", "modelId", "model"]);
        let variant = pick(&["variant", "effort", "thinkingLevel"]);
        let effort = variant
            .as_ref()
            .and_then(Value::as_str)
            .and_then(trimmed_non_empty);
        let provider_t = provider.as_ref().and_then(Value::as_str).and_then(trimmed_non_empty);
        let id_t = id.as_ref().and_then(Value::as_str).and_then(trimmed_non_empty);
        if let (Some(p), Some(i)) = (provider_t.clone(), id_t.clone()) {
            return (Some(format!("{p}/{i}")), effort);
        }
        if let Some(i) = id_t {
            return (Some(i), effort);
        }
    }
    (None, None)
}

fn opencode_config_runtime(ctx: &ResumeRuntimeProbe) -> SettingsRuntime {
    let file = opencode_config_file_path(ctx);
    let mut out = SettingsRuntime {
        file: Some(file.clone()),
        ..Default::default()
    };
    if let Some(settings) = read_json_object_safe(&file) {
        let (model, effort) = parse_opencode_model_value(settings.get("model"));
        out.model = model;
        out.effort = effort;
    }
    out
}

fn read_settings_runtime(
    catalog: &EngineCatalog,
    engine: &str,
    ctx: &ResumeRuntimeProbe,
) -> SettingsRuntime {
    match engine {
        "claude" => claude_settings_runtime(ctx),
        "codex" => codex_settings_runtime(ctx),
        "agy" => agy_settings_runtime(catalog, ctx),
        "pi" => pi_settings_runtime(ctx),
        "omp" => omp_settings_runtime(ctx),
        "kimi" => kimi_settings_runtime(ctx),
        "opencode" => {
            let from_db = opencode_session_runtime(ctx);
            let from_config = opencode_config_runtime(ctx);
            SettingsRuntime {
                model: from_db.model.or(from_config.model),
                effort: from_db.effort.or(from_config.effort),
                file: engine_settings_file_path("opencode", ctx),
                ..Default::default()
            }
        }
        _ => SettingsRuntime::default(),
    }
}

// ===== agy model display helpers =====

fn agy_model_slug_valid(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    s.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
}

const AGY_EFFORT_SUFFIXES: &[&str] = &["low", "medium", "high", "xhigh", "max"];

fn agy_split_model_effort(value: &str) -> Option<(String, String)> {
    let s = js_trim(value);
    if s.is_empty() || contains_js_ws(s) {
        return None;
    }
    for suffix in AGY_EFFORT_SUFFIXES {
        let needle = format!("-{suffix}");
        if let Some(base) = s.strip_suffix(&needle) {
            if base.is_empty() || !agy_model_slug_valid(base) {
                return None;
            }
            return Some((base.to_string(), suffix.to_string()));
        }
    }
    None
}

pub fn is_agy_orchestrator_model(model: &str) -> bool {
    let m = js_trim(model).to_lowercase();
    m.starts_with("gemini-pro-orchestrator") || m.starts_with("orchestrator (") || m.starts_with("orchestrator(") || m == "orchestrator"
}

fn agy_display_entries(catalog: &EngineCatalog) -> Vec<(String, String)> {
    let map = catalog
        .rotate_spec("agy")
        .and_then(|r| r.get("modelDisplayNames"))
        .and_then(Value::as_object);
    match map {
        Some(m) => m
            .iter()
            .filter_map(|(k, v)| {
                v.as_str()
                    .and_then(|s| trimmed_non_empty(s).map(|t| (k.clone(), t)))
            })
            .collect(),
        None => Vec::new(),
    }
}

fn agy_display_entries_with_aliases(catalog: &EngineCatalog) -> Vec<(String, String)> {
    let mut out = agy_display_entries(catalog);
    let aliases: Vec<_> = out.iter().filter_map(|(k, v)| { let a = format!("Gemini {}", v.strip_prefix("Gemini 4 ")?); (!out.iter().any(|(_, d)| d.eq_ignore_ascii_case(&a))).then_some((k.clone(), a)) }).collect();
    out.extend(aliases);
    out
}
fn agy_orchestrator_slug_for_display(catalog: &EngineCatalog, display: &str) -> Option<String> {
    let needle = format!("orchestrator ({})", display.split_whitespace().last()?.to_lowercase());
    agy_display_entries(catalog).into_iter().find(|(k, v)| is_agy_orchestrator_model(k) && v.to_lowercase() == needle).map(|(k, _)| k)
}

fn agy_effort_label_entries(catalog: &EngineCatalog) -> Vec<(String, String)> {
    let map = catalog
        .rotate_spec("agy")
        .and_then(|r| r.get("effortDisplayLabels"))
        .and_then(Value::as_object);
    match map {
        Some(m) => m
            .iter()
            .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
            .collect(),
        None => Vec::new(),
    }
}

fn agy_effort_label(catalog: &EngineCatalog, effort: &str) -> Option<String> {
    let key = js_trim(effort).to_lowercase();
    if key.is_empty() {
        return None;
    }
    for (k, v) in agy_effort_label_entries(catalog) {
        if js_trim(&k).to_lowercase() == key {
            if let Some(t) = trimmed_non_empty(&v) {
                return Some(t);
            }
        }
    }
    None
}

fn agy_model_display_prefix(catalog: &EngineCatalog, base: &str) -> Option<String> {
    let key = js_trim(base).to_lowercase();
    if key.is_empty() {
        return None;
    }
    for (k, v) in agy_display_entries(catalog) {
        if js_trim(&k).to_lowercase() == key {
            return Some(v);
        }
    }
    None
}

fn agy_is_known_display_prefix(catalog: &EngineCatalog, prefix: &str) -> bool {
    let needle = js_trim(prefix).to_lowercase();
    if needle.is_empty() {
        return false;
    }
    agy_display_entries_with_aliases(catalog)
        .iter()
        .any(|(_, v)| v.to_lowercase() == needle)
}

/// Find `\(([^()]*)\)\s*$` at the end of `s` (already trimmed):
/// returns (paren_start_byte, capture) when the final ')' closes a
/// paren group whose capture contains no parentheses.
fn trailing_paren_group(s: &str) -> Option<(usize, String)> {
    let t = js_trim(s);
    if !t.ends_with(')') {
        return None;
    }
    let open = t.rfind('(')?;
    let capture = &t[open + 1..t.len() - 1];
    if capture.contains('(') || capture.contains(')') {
        return None;
    }
    Some((open, capture.to_string()))
}

/// JS `agyReverseDisplayModel` → (base, effort)
fn agy_reverse_display_model(
    catalog: &EngineCatalog,
    raw: &str,
) -> Option<(String, Option<String>)> {
    let s = js_trim(raw).to_string();
    if s.is_empty() {
        return None;
    }
    let entries = agy_display_entries_with_aliases(catalog);
    let exact = |text: &str| -> Option<String> {
        let needle = text.to_lowercase();
        entries
            .iter()
            .find(|(_, v)| v.to_lowercase() == needle)
            .map(|(k, _)| k.clone())
    };
    if let Some(exact_slug) = exact(&s) {
        if let Some((base, eff)) = agy_split_model_effort(&exact_slug) {
            return Some((base, Some(eff)));
        }
        return Some((exact_slug, None));
    }
    let mut effort: Option<String> = None;
    let mut base = s.clone();
    if let Some((open, capture)) = trailing_paren_group(&s) {
        let hint = js_trim(&capture).to_lowercase();
        if !hint.is_empty() && EFFORT_NAMES.contains(&hint.as_str()) {
            effort = Some(hint);
        }
        base = js_trim(&s[..open]).to_string();
    }
    if base.is_empty() {
        return None;
    }
    if let Some(mapped) = exact(&base) {
        if let Some((b, e)) = agy_split_model_effort(&mapped) {
            return Some((b, effort.or(Some(e))));
        }
        return Some((mapped, effort));
    }
    // slug = base.toLowerCase().replace(/\s+/g, '-')
    let mut slug = String::with_capacity(base.len());
    let mut in_ws = false;
    for ch in base.to_lowercase().chars() {
        if is_js_ws(ch) {
            if !in_ws {
                slug.push('-');
                in_ws = true;
            }
        } else {
            slug.push(ch);
            in_ws = false;
        }
    }
    if !agy_model_slug_valid(&slug) {
        return None;
    }
    if let Some((b, e)) = agy_split_model_effort(&slug) {
        return Some((b, Some(e)));
    }
    Some((slug, effort))
}

// ===== model/effort flags =====

#[derive(Debug, Clone)]
struct PrefixRule {
    switch: String,
    prefix: String,
}

fn model_effort_flags(
    catalog: &EngineCatalog,
    engine: &str,
) -> (Vec<String>, Vec<PrefixRule>) {
    let mut value_flags: Vec<String> = Vec::new();
    let mut prefix_rules: Vec<PrefixRule> = Vec::new();
    let Some(spec) = catalog.spec(engine) else {
        return (value_flags, prefix_rules);
    };
    let mut add = |flag_str: &str| {
        let parts: Vec<&str> = flag_str.split_whitespace().filter(|s| !s.is_empty()).collect();
        if parts.is_empty() {
            return;
        }
        if parts.len() == 1 {
            value_flags.push(parts[0].to_string());
        } else {
            prefix_rules.push(PrefixRule {
                switch: parts[0].to_string(),
                prefix: parts[1..].join(" "),
            });
        }
    };
    // JS add(spec.modelFlag) / add(spec.effortFlag) tolerate null.
    let mf = js_string_of_value(spec.get("modelFlag"));
    let ef = js_string_of_value(spec.get("effortFlag"));
    add(&mf);
    add(&ef);
    if engine == "codex" {
        if !value_flags.iter().any(|f| f == "-m") {
            value_flags.push("-m".to_string());
        }
        if !prefix_rules.iter().any(|r| r.switch == "--config") {
            prefix_rules.push(PrefixRule {
                switch: "--config".to_string(),
                prefix: "model_reasoning_effort=".to_string(),
            });
        }
    }
    (value_flags, prefix_rules)
}

fn extract_flag_values(tokens: &[String], flags: &[String]) -> Vec<String> {
    let mut found = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let tok = &tokens[i];
        let hit = flags.iter().find(|f| {
            tok.as_str() == f.as_str() || tok.starts_with(&format!("{f}="))
        });
        if let Some(f) = hit {
            let eq_prefix = format!("{f}=");
            if let Some(rest) = tok.strip_prefix(&eq_prefix) {
                found.push(rest.to_string());
            } else if i + 1 < tokens.len() && !tokens[i + 1].starts_with('-') {
                found.push(tokens[i + 1].clone());
                i += 1;
            }
        }
        i += 1;
    }
    found
}

// ===== fg argv runtime =====

fn spec_flag_truthy(spec: &Value, key: &str) -> bool {
    // JS truthiness of the raw engines.json value
    match spec.get(key) {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(true),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

fn fg_argv_runtime(
    catalog: &EngineCatalog,
    engine: &str,
    toks: &[String],
) -> SessionRuntimeConfig {
    let mut out = SessionRuntimeConfig::default();
    let Some(spec) = catalog.spec(engine) else {
        return out;
    };
    let spec = spec.clone();
    let (value_flags, prefix_rules) = model_effort_flags(catalog, engine);
    let model_flag_raw = spec.get("modelFlag").cloned();
    let model_flag_str = js_string_of_value(model_flag_raw.as_ref());
    let model_flag_trimmed = js_trim(&model_flag_str).to_string();
    let has_model_flag = spec_flag_truthy(&spec, "modelFlag");
    let model_flags: Vec<String> = value_flags
        .iter()
        .filter(|f| has_model_flag && (**f == model_flag_trimmed || engine == "codex"))
        .cloned()
        .collect();
    let effort_switches: Vec<String> = prefix_rules.iter().map(|r| r.switch.clone()).collect();
    let effort_flag_raw = spec.get("effortFlag").cloned();
    let effort_flag_str = js_string_of_value(effort_flag_raw.as_ref());
    let has_effort_flag = spec_flag_truthy(&spec, "effortFlag");
    let effort_value_flags: Vec<String> = if has_effort_flag && effort_switches.is_empty() {
        vec![js_trim(&effort_flag_str).to_string()]
    } else {
        Vec::new()
    };
    out.model = extract_flag_values(toks, &model_flags).into_iter().next();
    out.effort = extract_flag_values(toks, &effort_value_flags).into_iter().next();
    if out.effort.is_none() {
        for i in 0..toks.len() {
            if toks[i] != "-c" && toks[i] != "--config" {
                continue;
            }
            let Some(nxt) = toks.get(i + 1) else { continue };
            if let Some(rule) = prefix_rules.iter().find(|r| nxt.starts_with(&r.prefix)) {
                out.effort = Some(nxt[rule.prefix.len()..].to_string());
                break;
            }
        }
    }
    if engine == "agy" && out.model.is_none() {
        for i in 0..toks.len() {
            let tok = &toks[i];
            let raw: Option<&str> = if tok == "--settings" {
                toks.get(i + 1).map(String::as_str)
            } else if let Some(rest) = tok.strip_prefix("--settings=") {
                Some(rest)
            } else {
                None
            };
            if let Some(model) = agy_settings_json_model(raw) {
                out.model = Some(model);
                break;
            }
        }
    }
    if engine == "claude" && out.effort.is_none() {
        for i in 0..toks.len() {
            let tok = &toks[i];
            let raw: Option<&str> = if tok == "--settings" {
                toks.get(i + 1).map(String::as_str)
            } else if let Some(rest) = tok.strip_prefix("--settings=") {
                Some(rest)
            } else {
                None
            };
            let Some(raw) = raw else { continue };
            let Some(parsed) = parse_ordered_json(raw) else { continue };
            if !matches!(parsed, OrderedJson::Object(_)) {
                continue;
            }
            let env_eff = ordered_object_get(&parsed, "env")
                .and_then(|env| ordered_object_get(env, "CLAUDE_CODE_EFFORT_LEVEL"))
                .and_then(|v| match v {
                    OrderedJson::String(s) => trimmed_non_empty(s),
                    _ => None,
                });
            let top_eff = ordered_object_get(&parsed, "effortLevel").and_then(|v| match v {
                OrderedJson::String(s) => trimmed_non_empty(s),
                _ => None,
            });
            if env_eff.is_some() || top_eff.is_some() {
                out.effort = env_eff.or(top_eff);
                break;
            }
        }
    }
    out
}

// ===== transcript runtime =====

fn transcript_str(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str).and_then(trimmed_non_empty)
}

fn field_str(obj: &Value, key: &str) -> Option<String> {
    transcript_str(obj.get(key))
}

fn sub_obj_str(obj: &Value, path: &[&str]) -> Option<String> {
    let mut cur: &Value = obj;
    for key in path {
        cur = cur.get(*key)?;
    }
    transcript_str(Some(cur))
}

fn model_from_transcript_line(engine: &str, obj: &Value) -> Option<String> {
    if !obj.is_object() {
        return None;
    }
    if engine == "claude" {
        return sub_obj_str(obj, &["message", "model"])
            .or_else(|| field_str(obj, "requestedModel"))
            .or_else(|| sub_obj_str(obj, &["message", "requestedModel"]))
            .or_else(|| field_str(obj, "model"));
    }
    if engine == "codex" {
        return sub_obj_str(obj, &["payload", "model"])
            .or_else(|| sub_obj_str(obj, &["payload", "collaboration_mode", "settings", "model"]))
            .or_else(|| field_str(obj, "model"));
    }
    field_str(obj, "model")
        .or_else(|| sub_obj_str(obj, &["message", "model"]))
        .or_else(|| field_str(obj, "modelId"))
        .or_else(|| field_str(obj, "model_id"))
        .or_else(|| sub_obj_str(obj, &["usage", "record", "model"]))
}

fn effort_from_transcript_line(engine: &str, obj: &Value) -> Option<String> {
    if engine == "claude" {
        if !obj.is_object() {
            return None;
        }
        return sub_obj_str(obj, &["message", "effort"])
            .or_else(|| sub_obj_str(obj, &["message", "perTurnEffort"]))
            .or_else(|| field_str(obj, "effort"))
            .or_else(|| field_str(obj, "perTurnEffort"));
    }
    if engine == "codex" {
        let payload = obj.get("payload");
        let payload_is_object = payload.map(|p| p.is_object()).unwrap_or(false);
        if !payload_is_object {
            return field_str(obj, "effort")
                .or_else(|| field_str(obj, "model_reasoning_effort"))
                .or_else(|| field_str(obj, "reasoning_effort"));
        }
        let p = payload.unwrap();
        return field_str(p, "effort")
            .or_else(|| field_str(p, "model_reasoning_effort"))
            .or_else(|| field_str(p, "reasoning_effort"))
            .or_else(|| sub_obj_str(p, &["collaboration_mode", "settings", "reasoning_effort"]));
    }
    if !obj.is_object() {
        return None;
    }
    field_str(obj, "effort")
        .or_else(|| field_str(obj, "thinkingLevel"))
        .or_else(|| if engine == "agy" { None } else { field_str(obj, "thinking") })
        .or_else(|| sub_obj_str(obj, &["message", "effort"]))
        .or_else(|| sub_obj_str(obj, &["message", "thinkingLevel"]))
}

fn agy_annotation_plan_execute(ctx: &ResumeRuntimeProbe, jsonl_path: Option<&str>) -> bool {
    let base_dir = jsonl_path.and_then(|p| {
        Path::new(p).ancestors().find(|a| a.file_name().and_then(|n| n.to_str()) == Some("brain")).and_then(Path::parent).map(Path::to_path_buf)
    }).or_else(|| { let h = ctx_home_dir(ctx); (!h.is_empty()).then(|| PathBuf::from(h).join(".gemini/antigravity-cli")) });
    let sid = ctx.session_id.as_deref().and_then(trimmed_non_empty).or_else(|| {
        jsonl_path.and_then(|p| Path::new(p).ancestors().nth(3).and_then(|a| a.file_name()).and_then(|n| n.to_str()).map(str::to_string))
    });
    let (Some(dir), Some(sid)) = (base_dir, sid) else { return false };
    let Ok(txt) = std::fs::read_to_string(dir.join("annotations").join(format!("{sid}.pbtxt"))) else { return false };
    txt.split("plan_execute:").nth(1).is_some_and(|rest| rest.trim_start().starts_with("true"))
}

fn agy_orchestrator_for_planner(planner: Option<&str>, settings_model: Option<&str>) -> String {
    if let Some(p) = planner.map(str::to_lowercase) {
        if p.contains("carbon") { return "gemini-pro-orchestrator".to_string(); }
        if p.contains("argon") { return "gemini-pro-orchestrator-argon".to_string(); }
        if p.contains("neon") { return "gemini-pro-orchestrator-neon".to_string(); }
    }
    settings_model.filter(|m| is_agy_orchestrator_model(m)).unwrap_or("gemini-pro-orchestrator-neon").to_string()
}

fn agy_annotation_and_transcript_runtime(
    catalog: &EngineCatalog, ctx: &ResumeRuntimeProbe, jsonl_path: Option<&str>, settings_model: Option<&str>,
) -> (Option<String>, Option<String>) {
    let plan_execute = agy_annotation_plan_execute(ctx, jsonl_path);
    let (mut latest_switch, mut sw_idx, mut latest_planner, mut pl_idx) = (None::<String>, usize::MAX, None::<String>, usize::MAX);
    let (mut latest_model, mut latest_effort) = (None::<String>, None::<String>);
    if let Some(path) = jsonl_path.filter(|p| !p.is_empty()) {
        for (idx, line) in read_file_tail_lines_utf8(path, 262_144).iter().rev().take(400).enumerate() {
            let Ok(obj) = serde_json::from_str::<Value>(js_trim(line)) else { continue };
            if latest_switch.is_none() {
                if let Some(c) = obj.get("content").and_then(Value::as_str) {
                    if let Some(pos) = c.rfind("Model Selection` from ") {
                        if let Some(to_pos) = c[pos..].find(" to ") {
                            let picked = c[pos + to_pos + 4..].split(['.', '\n', '<']).next().map(str::trim).unwrap_or("");
                            if !picked.is_empty() && !picked.eq_ignore_ascii_case("none") { latest_switch = Some(picked.to_string()); sw_idx = idx; }
                        }
                    }
                }
            }
            if latest_planner.is_none() && obj.get("tool_calls").and_then(Value::as_array).is_some_and(|a| a.iter().any(|tc| tc.get("name").and_then(Value::as_str) == Some("exit_plan_mode"))) {
                latest_planner = model_from_transcript_line("agy", &obj); pl_idx = idx;
            }
            if latest_model.is_none() { latest_model = model_from_transcript_line("agy", &obj); }
            if latest_effort.is_none() { latest_effort = effort_from_transcript_line("agy", &obj); }
        }
    }
    if sw_idx < pl_idx {
        if let Some((b, e)) = latest_switch.as_deref().and_then(|sw| agy_reverse_display_model(catalog, sw)) {
            return if is_agy_orchestrator_model(&b) { (Some(b), None) } else { (Some(b), catalog.validate_effort("agy", e.as_deref())) };
        }
    }
    if plan_execute || latest_planner.is_some() {
        return (Some(agy_orchestrator_for_planner(latest_planner.as_deref().or(latest_model.as_deref()), settings_model)), None);
    }
    let (mut m, mut e) = (latest_model, catalog.validate_effort("agy", latest_effort.as_deref()));
    if let Some((b, eh)) = m.as_deref().and_then(|tm| agy_reverse_display_model(catalog, tm)) { m = Some(b); e = e.or_else(|| catalog.validate_effort("agy", eh.as_deref())); }
    (m, e)
}

fn transcript_runtime(engine: &str, jsonl_path: Option<&str>) -> SessionRuntimeConfig {
    let mut out = SessionRuntimeConfig::default();
    let Some(path) = jsonl_path else { return out };
    if path.is_empty() {
        return out;
    }
    let lines = read_file_tail_lines_utf8(path, 262_144);
    let scan_cap = lines.len().min(400);
    for k in 1..=scan_cap {
        let line = &lines[lines.len() - k];
        let t = js_trim(line);
        if t.is_empty() {
            continue;
        }
        let Ok(obj) = serde_json::from_str::<Value>(t) else {
            continue;
        };
        if out.model.is_none() {
            out.model = model_from_transcript_line(engine, &obj);
        }
        if out.effort.is_none() {
            out.effort = effort_from_transcript_line(engine, &obj);
        }
        if out.model.is_some() && out.effort.is_some() {
            break;
        }
    }
    out
}

// ===== screen model/effort extraction =====

pub fn normalize_model_compare_key(model: &str) -> String {
    // JS: model.trim().toLowerCase().replace(/\s+/g, '-')
    let lower = js_trim(model).to_lowercase();
    let mut out = String::with_capacity(lower.len());
    let mut in_ws = false;
    for ch in lower.chars() {
        if is_js_ws(ch) {
            if !in_ws {
                out.push('-');
                in_ws = true;
            }
        } else {
            out.push(ch);
            in_ws = false;
        }
    }
    out
}

/// JS `normalizeScreenModelId`: bracket groups → space, ws runs → '-',
/// strip disallowed chars, collapse '-', trim '-./' edges, lowercase.
pub fn normalize_screen_model_id(raw: Option<&str>) -> Option<String> {
    let s_owned;
    let s: &str = match raw {
        Some(r) => {
            s_owned = js_trim(r).to_string();
            &s_owned
        }
        None => return None,
    };
    if s.is_empty() {
        return None;
    }
    // step 1: /[（(][^()（）]*[)）]/g → ' '
    let chars: Vec<char> = s.chars().collect();
    let mut step1 = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '(' || c == '（' {
            // find first char in ()（） after i
            let mut j = i + 1;
            let mut matched: Option<usize> = None;
            while j < chars.len() {
                let cj = chars[j];
                if matches!(cj, '(' | ')' | '（' | '）') {
                    if cj == ')' || cj == '）' {
                        matched = Some(j);
                    }
                    break;
                }
                j += 1;
            }
            if let Some(end) = matched {
                step1.push(' ');
                i = end + 1;
                continue;
            }
        }
        step1.push(c);
        i += 1;
    }
    // step 2: \s+ → '-'
    let mut step2 = String::new();
    let mut in_ws = false;
    for ch in step1.chars() {
        if is_js_ws(ch) {
            if !in_ws {
                step2.push('-');
                in_ws = true;
            }
        } else {
            step2.push(ch);
            in_ws = false;
        }
    }
    // step 3: remove [^A-Za-z0-9._/-]
    let step3: String = step2
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '-'))
        .collect();
    // step 4: /-+/g → '-'
    let mut step4 = String::new();
    let mut prev_dash = false;
    for ch in step3.chars() {
        if ch == '-' {
            if prev_dash {
                continue;
            }
            prev_dash = true;
        } else {
            prev_dash = false;
        }
        step4.push(ch);
    }
    // step 5: trim [-./] edges
    let trimmed = step4.trim_matches(|c| matches!(c, '-' | '.' | '/'));
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_lowercase())
    }
}

fn preceded_ok(chars: &[char], start: usize) -> bool {
    start == 0 || is_js_ws(chars[start - 1]) || chars[start - 1] == '|'
}

fn match_ascii_ci(chars: &[char], mut pos: usize, lit: &str) -> Option<usize> {
    for lc in lit.chars() {
        let c = *chars.get(pos)?;
        if !c.eq_ignore_ascii_case(&lc) {
            return None;
        }
        pos += 1;
    }
    Some(pos)
}

fn skip_ws_chars(chars: &[char], mut pos: usize) -> usize {
    while pos < chars.len() && is_js_ws(chars[pos]) {
        pos += 1;
    }
    pos
}

fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Last `(?:^|[\s|])model\s*[:：]\s*([A-Za-z0-9][A-Za-z0-9._/-]*)` capture.
fn last_labelled_model(text: &str) -> Option<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut last: Option<String> = None;
    let mut i = 0;
    while i < chars.len() {
        if preceded_ok(&chars, i) {
            if let Some(mut pos) = match_ascii_ci(&chars, i, "model") {
                pos = skip_ws_chars(&chars, pos);
                if pos < chars.len() && (chars[pos] == ':' || chars[pos] == '：') {
                    pos += 1;
                    pos = skip_ws_chars(&chars, pos);
                    if pos < chars.len() && chars[pos].is_ascii_alphanumeric() {
                        let start = pos;
                        while pos < chars.len()
                            && (chars[pos].is_ascii_alphanumeric()
                                || matches!(chars[pos], '.' | '_' | '/' | '-'))
                        {
                            pos += 1;
                        }
                        let cap: String = chars[start..pos].iter().collect();
                        if !js_trim(&cap).is_empty() {
                            last = Some(cap);
                        }
                        i = pos;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }
    last
}

/// Last labelled effort capture:
/// `(?:reasoning[\s_-]*effort|effort|thinking|thought)\s*[:：]\s*([A-Za-z]+)`.
fn last_labelled_effort(text: &str) -> Option<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut last: Option<String> = None;
    let mut i = 0;
    while i < chars.len() {
        if preceded_ok(&chars, i) {
            // try alternatives in JS order
            let mut kw_end: Option<usize> = None;
            if let Some(p) = match_ascii_ci(&chars, i, "reasoning") {
                let mut q = p;
                while q < chars.len()
                    && (is_js_ws(chars[q]) || chars[q] == '_' || chars[q] == '-')
                {
                    q += 1;
                }
                if let Some(r) = match_ascii_ci(&chars, q, "effort") {
                    kw_end = Some(r);
                }
            }
            if kw_end.is_none() {
                kw_end = match_ascii_ci(&chars, i, "effort");
            }
            if kw_end.is_none() {
                kw_end = match_ascii_ci(&chars, i, "thinking");
            }
            if kw_end.is_none() {
                kw_end = match_ascii_ci(&chars, i, "thought");
            }
            if let Some(mut pos) = kw_end {
                pos = skip_ws_chars(&chars, pos);
                if pos < chars.len() && (chars[pos] == ':' || chars[pos] == '：') {
                    pos += 1;
                    pos = skip_ws_chars(&chars, pos);
                    if pos < chars.len() && chars[pos].is_ascii_alphabetic() {
                        let start = pos;
                        while pos < chars.len() && chars[pos].is_ascii_alphabetic() {
                            pos += 1;
                        }
                        let cap: String = chars[start..pos].iter().collect();
                        if !js_trim(&cap).is_empty() {
                            last = Some(cap);
                        }
                        i = pos;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }
    last
}

const SCREEN_EFFORT_WORDS: &[&str] = &[
    "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra", "persistent",
];

/// Try SCREEN_EFFORT_WORDS in order at `pos` with `\b` after the word.
fn match_effort_word(chars: &[char], pos: usize) -> Option<(usize, String)> {
    for word in SCREEN_EFFORT_WORDS {
        if let Some(end) = match_ascii_ci(chars, pos, word) {
            let boundary_ok = end >= chars.len() || !is_word_char(chars[end]);
            if boundary_ok {
                return Some((end, chars[pos..end].iter().collect()));
            }
        }
    }
    None
}

/// Codex model token `((?:gpt|codex|o\d)[A-Za-z0-9._-]*)` at `pos`.
fn match_codex_model_token(chars: &[char], pos: usize) -> Option<usize> {
    let mut end: Option<usize> = None;
    if let Some(e) = match_ascii_ci(chars, pos, "gpt") {
        end = Some(e);
    } else if let Some(e) = match_ascii_ci(chars, pos, "codex") {
        end = Some(e);
    } else if pos < chars.len()
        && chars[pos].eq_ignore_ascii_case(&'o')
        && matches!(chars.get(pos + 1), Some(d) if d.is_ascii_digit())
    {
        end = Some(pos + 2);
    }
    let mut e = end?;
    while e < chars.len()
        && (chars[e].is_ascii_alphanumeric() || matches!(chars[e], '.' | '_' | '-'))
    {
        e += 1;
    }
    Some(e)
}

/// `(?:^|[\s|])(Opus|Sonnet|Haiku)\s+\d+(?:\.\d+)?\s+with\s+(low|medium|high|max)\s+effort\b`
fn last_claude_banner_effort(text: &str) -> Option<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut last: Option<String> = None;
    let mut i = 0;
    while i < chars.len() {
        if preceded_ok(&chars, i) {
            let mut pos: Option<usize> = None;
            for name in ["opus", "sonnet", "haiku"] {
                if let Some(e) = match_ascii_ci(&chars, i, name) {
                    pos = Some(e);
                    break;
                }
            }
            if let Some(mut p) = pos {
                let mut ok = true;
                // \s+ digits
                let save = p;
                p = skip_ws_chars(&chars, p);
                if p == save {
                    ok = false;
                }
                let dstart = p;
                while p < chars.len() && chars[p].is_ascii_digit() {
                    p += 1;
                }
                if p == dstart {
                    ok = false;
                }
                if ok && p < chars.len() && chars[p] == '.' {
                    let mut q = p + 1;
                    let ds = q;
                    while q < chars.len() && chars[q].is_ascii_digit() {
                        q += 1;
                    }
                    if q > ds {
                        p = q;
                    }
                }
                if ok {
                    let s2 = p;
                    p = skip_ws_chars(&chars, p);
                    if p == s2 {
                        ok = false;
                    }
                }
                if ok {
                    match match_ascii_ci(&chars, p, "with") {
                        Some(e) => p = e,
                        None => ok = false,
                    }
                }
                if ok {
                    let s3 = p;
                    p = skip_ws_chars(&chars, p);
                    if p == s3 {
                        ok = false;
                    }
                }
                let mut eff: Option<String> = None;
                if ok {
                    for w in ["low", "medium", "high", "max"] {
                        if let Some(e) = match_ascii_ci(&chars, p, w) {
                            eff = Some(chars[p..e].iter().collect());
                            p = e;
                            break;
                        }
                    }
                    if eff.is_none() {
                        ok = false;
                    }
                }
                if ok {
                    let s4 = p;
                    p = skip_ws_chars(&chars, p);
                    if p == s4 {
                        ok = false;
                    }
                }
                if ok {
                    if let Some(e) = match_ascii_ci(&chars, p, "effort") {
                        let boundary_ok =
                            e >= chars.len() || !is_word_char(chars[e]);
                        if boundary_ok {
                            last = eff;
                            i = e;
                            continue;
                        }
                    }
                }
            }
        }
        i += 1;
    }
    last
}

fn is_decor_char(c: char) -> bool {
    is_js_ws(c) || ('\u{2500}'..='\u{259F}').contains(&c) || c == '|'
}

fn has_screen_decoration(line: &str) -> bool {
    line.chars()
        .any(|c| ('\u{2500}'..='\u{259F}').contains(&c) || c == '|')
}

/// JS `extractAgyScreenModelEffort` inner hit search.
fn extract_agy_screen_model_effort_detail(
    catalog: &EngineCatalog,
    text: &str,
) -> (SessionRuntimeConfig, bool) {
    let mut out = SessionRuntimeConfig::default();
    let mut entries = agy_display_entries_with_aliases(catalog);
    if entries.is_empty() { return (out, false); }
    // stable sort by display length desc (JS sort is stable)
    entries.sort_by(|a, b| b.1.chars().count().cmp(&a.1.chars().count()));
    let lines: Vec<&str> = text.split('\n').collect();
    if lines.is_empty() { return (out, false); }
    let non_empty: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, l)| !js_trim(l).is_empty())
        .map(|(i, _)| i)
        .collect();
    if non_empty.is_empty() { return (out, false); }
    let mut candidate_set: Vec<usize> = Vec::new();
    for idx in non_empty.iter().take(4).chain(non_empty.iter().rev().take(4).rev()) {
        if !candidate_set.contains(idx) {
            candidate_set.push(*idx);
        }
    }
    // JS Set iteration order: first-4 then last-4 insertion order. The
    // chain above (take4 + last4 in ascending order) matches when the
    // slices are disjoint; when overlapping, first-4 insertions win the
    // same positions as JS.  Sort for determinism equivalent to JS when
    // disjoint (first indices < last indices).
    candidate_set.sort_unstable();
    let bottom_set: HashSet<usize> = non_empty.iter().rev().take(4).copied().collect();

    let (mut hit, mut unmapped_orch): (Option<(usize, String, Option<String>)>, bool) = (None, false);

    for &idx in &candidate_set {
        let line = lines[idx];
        let line_chars: Vec<char> = line.chars().collect();
        let has_decoration = has_screen_decoration(line);
        for (_, prefix) in &entries {
            // find first occurrence of prefix whose tail matches
            // (?:[ \t]*\(([^()]+)\))? decor*$
            let Some(found) = find_agy_header_match(&line_chars, prefix) else {
                continue;
            };
            let (match_start_char, effort_raw) = found;
            let before: String = line_chars[..match_start_char].iter().collect();
            if !js_trim(&before).is_empty() && !has_decoration && !(bottom_set.contains(&idx) && js_trim(&before) == "? for shortcuts") {
                continue;
            }
            let combined = if effort_raw.is_empty() {
                prefix.clone()
            } else {
                format!("{prefix} ({effort_raw})")
            };
            let Some(parsed) = agy_reverse_display_model(catalog, &combined) else {
                continue;
            };
            if parsed.0.is_empty() || (!effort_raw.is_empty() && parsed.1.is_none()) { continue; }
            if hit.as_ref().map(|h| idx >= h.0).unwrap_or(true) {
                hit = Some((idx, parsed.0, parsed.1));
                unmapped_orch = false;
            }
        }
        if !bottom_set.contains(&idx) {
            continue;
        }
        if let Some((is_orch, model, effort_raw)) = match_agy_footer(&line_chars, &entries) {
            if is_orch {
                if (effort_raw.is_empty() || catalog.validate_effort("agy", Some(&effort_raw)).is_some())
                    && hit.as_ref().map(|h| idx >= h.0).unwrap_or(true)
                {
                    match agy_orchestrator_slug_for_display(catalog, &model) {
                        Some(slug) => { hit = Some((idx, slug, None)); unmapped_orch = false; }
                        None => { hit = None; unmapped_orch = true; }
                    }
                }
                continue;
            }
            let combined = if effort_raw.is_empty() {
                model.clone()
            } else {
                format!("{model} ({effort_raw})")
            };
            let Some(parsed) = agy_reverse_display_model(catalog, &combined) else {
                continue;
            };
            if parsed.0.is_empty() {
                continue;
            }
            let parsed_effort = catalog.validate_effort("agy", parsed.1.as_deref());
            if !effort_raw.is_empty() && parsed_effort.is_none() {
                continue;
            }
            let replace = hit.as_ref().map(|h| idx >= h.0).unwrap_or(true);
            if replace {
                hit = Some((idx, parsed.0, parsed_effort));
                unmapped_orch = false;
            }
        }
    }
    if let Some((_, model, effort)) = hit {
        out.effort = (!is_agy_orchestrator_model(&model)).then(|| catalog.validate_effort("agy", effort.as_deref())).flatten();
        out.model = Some(model);
    }
    (out, unmapped_orch)
}

/// Returns (match_start_char_idx, effort_raw) for the first header match
/// of `prefix` in the line, mimicking the JS regex exec result.
fn find_agy_header_match(
    line_chars: &[char],
    prefix: &str,
) -> Option<(usize, String)> {
    let prefix_chars: Vec<char> = prefix.chars().collect();
    if prefix_chars.is_empty() || prefix_chars.len() > line_chars.len() {
        return None;
    }
    let mut start = 0;
    while start + prefix_chars.len() <= line_chars.len() {
        if line_chars[start..start + prefix_chars.len()] == prefix_chars[..] {
            // tail check
            if let Some(effort_raw) = match_agy_header_tail(line_chars, start + prefix_chars.len()) {
                // match_start = start of decor run immediately before prefix
                let mut ms = start;
                while ms > 0 && is_decor_char(line_chars[ms - 1]) {
                    ms -= 1;
                }
                return Some((ms, effort_raw));
            }
        }
        start += 1;
    }
    None
}

fn match_agy_header_tail(chars: &[char], pos: usize) -> Option<String> {
    // Remainder must be: decor*  OR  [ \t]* '(' [^()]+ ')' decor*
    // Try paren form first when remainder (after [ \t]*) starts with '('.
    let mut p = pos;
    while p < chars.len() && (chars[p] == ' ' || chars[p] == '\t') {
        p += 1;
    }
    if p < chars.len() && chars[p] == '(' {
        // capture [^()]+ then ')' then decor*
        let mut q = p + 1;
        let cap_start = q;
        while q < chars.len() && chars[q] != '(' && chars[q] != ')' {
            q += 1;
        }
        if q > cap_start && q < chars.len() && chars[q] == ')' {
            let rest_ok = chars[q + 1..].iter().all(|c| is_decor_char(*c));
            if rest_ok {
                let cap: String = chars[cap_start..q].iter().collect();
                return Some(js_trim(&cap).to_string());
            }
        }
        return None;
    }
    if chars[pos..].iter().all(|c| is_decor_char(*c)) {
        Some(String::new())
    } else {
        None
    }
}

/// Footer: `(?:^|decor)(mode)\s*·\s*(DISPLAY)(?:\s*·\s*(effort))?(?:\s*·\s*(task|/tasks))*\s*$`
/// Returns (display_prefix, effort_raw).
fn match_agy_footer(
    chars: &[char],
    entries: &[(String, String)],
) -> Option<(bool, String, String)> {
    // Iterate mode-token start positions left to right.
    let mut mode_start = 0;
    while mode_start < chars.len() {
        // mode token [A-Za-z0-9_-]+
        if !(chars[mode_start].is_ascii_alphanumeric() || matches!(chars[mode_start], '_' | '-'))
        {
            mode_start += 1;
            continue;
        }
        let boundary_ok = mode_start == 0 || is_decor_char(chars[mode_start - 1]);
        if !boundary_ok {
            mode_start += 1;
            continue;
        }
        let mut mode_end = mode_start;
        while mode_end < chars.len()
            && (chars[mode_end].is_ascii_alphanumeric()
                || matches!(chars[mode_end], '_' | '-'))
        {
            mode_end += 1;
        }
        // \s* '·' \s*
        let mut p = mode_end;
        while p < chars.len() && is_js_ws(chars[p]) {
            p += 1;
        }
        if p < chars.len() && chars[p] == '\u{00B7}' {
            p += 1;
            while p < chars.len() && is_js_ws(chars[p]) {
                p += 1;
            }
            let orch = ['O','r','c','h','e','s','t','r','a','t','o','r'];
            let is_orch = p + 12 <= chars.len() && chars[p..p + 12] == orch
                && match_sep_dot(chars, p + 12).map(|q| { p = q; }).is_some();
            // DISPLAY alternation in entries order (length desc)
            for (_, display) in entries {
                let dchars: Vec<char> = display.chars().collect();
                if p + dchars.len() <= chars.len()
                    && chars[p..p + dchars.len()] == dchars[..]
                {
                    let after = p + dchars.len();
                    if let Some(effort_raw) = match_agy_footer_tail(chars, after) {
                        return Some((is_orch, display.clone(), effort_raw));
                    }
                }
            }
        }
        mode_start = mode_end.max(mode_start + 1);
    }
    None
}

fn match_sep_dot(chars: &[char], pos: usize) -> Option<usize> {
    let mut p = pos;
    while p < chars.len() && is_js_ws(chars[p]) {
        p += 1;
    }
    if p < chars.len() && chars[p] == '\u{00B7}' {
        p += 1;
        while p < chars.len() && is_js_ws(chars[p]) {
            p += 1;
        }
        Some(p)
    } else {
        None
    }
}

fn match_task_segment(chars: &[char], pos: usize) -> Option<usize> {
    // (?:\d+\s*task(?:\(s\)|s)?|\/tasks) — footerRe has no /i flag,
    // so "task" / "/tasks" / "(s)" are case-sensitive literals.
    let literal_at = |from: usize, lit: &str| -> Option<usize> {
        let lc: Vec<char> = lit.chars().collect();
        if from + lc.len() <= chars.len() && chars[from..from + lc.len()] == lc[..] {
            Some(from + lc.len())
        } else {
            None
        }
    };
    if let Some(e) = literal_at(pos, "/tasks").or_else(|| literal_at(pos, "/agents")) {
        return Some(e);
    }
    let mut p = pos;
    let ds = p;
    while p < chars.len() && chars[p].is_ascii_digit() {
        p += 1;
    }
    if p == ds {
        return None;
    }
    while p < chars.len() && is_js_ws(chars[p]) {
        p += 1;
    }
    let after_task = literal_at(p, "subagent").or_else(|| literal_at(p, "task"))?;
    if let Some(e) = literal_at(after_task, "(s)") {
        return Some(e);
    }
    if let Some(e) = literal_at(after_task, "s") {
        return Some(e);
    }
    Some(after_task)
}

fn match_agy_footer_tail(chars: &[char], pos: usize) -> Option<String> {
    // Optional effort group (greedy), then task segments (greedy), then \s*$.
    // Returns effort_raw ("" when absent).
    fn finish(chars: &[char], mut p: usize) -> Option<()> {
        // consume task segments greedily with backtracking via recursion
        if let Some(after_sep) = match_sep_dot(chars, p) {
            if let Some(end) = match_task_segment(chars, after_sep) {
                if finish(chars, end).is_some() {
                    return Some(());
                }
            }
        }
        let mut q = p;
        while q < chars.len() && is_js_ws(chars[q]) {
            q += 1;
        }
        if q == chars.len() {
            Some(())
        } else {
            let _ = &mut p;
            None
        }
    }
    // try with effort
    if let Some(after_sep) = match_sep_dot(chars, pos) {
        let start = after_sep;
        let mut end = start;
        while end < chars.len()
            && (chars[end].is_ascii_alphanumeric() || matches!(chars[end], '_' | '-'))
        {
            end += 1;
        }
        if end > start && finish(chars, end).is_some() {
            return Some(chars[start..end].iter().collect());
        }
    }
    if finish(chars, pos).is_some() {
        return Some(String::new());
    }
    None
}

/// JS `extractCodexScreenModelEffort`.
fn extract_codex_screen_model_effort(
    catalog: &EngineCatalog,
    screen_text: &str,
) -> SessionRuntimeConfig {
    let mut out = SessionRuntimeConfig::default();
    if js_trim(screen_text).is_empty() {
        return out;
    }
    let text = strip_ansi(screen_text);
    let chars: Vec<char> = text.chars().collect();
    let labelled_model = last_labelled_model(&text);
    // status + paren scans (last match each for group1/group2)
    let mut status_model: Option<String> = None;
    let mut status_effort: Option<String> = None;
    let mut paren_model: Option<String> = None;
    let mut paren_effort: Option<String> = None;
    let mut i = 0;
    while i < chars.len() {
        if preceded_ok(&chars, i) {
            if let Some(tok_end) = match_codex_model_token(&chars, i) {
                // status: token \s+ effort\b
                let save = tok_end;
                let p = skip_ws_chars(&chars, tok_end);
                if p > save {
                    if let Some((eend, ecap)) = match_effort_word(&chars, p) {
                        status_model = Some(chars[i..tok_end].iter().collect());
                        status_effort = Some(ecap);
                        i = eend;
                        continue;
                    }
                }
                // paren: token \s* [（(] \s* effort \s* [)）]
                let mut q = skip_ws_chars(&chars, tok_end);
                if q < chars.len() && (chars[q] == '(' || chars[q] == '（') {
                    q += 1;
                    q = skip_ws_chars(&chars, q);
                    if let Some((eend, ecap)) = match_effort_word(&chars, q) {
                        let mut r = skip_ws_chars(&chars, eend);
                        if r < chars.len() && (chars[r] == ')' || chars[r] == '）') {
                            paren_model = Some(chars[i..tok_end].iter().collect());
                            paren_effort = Some(ecap);
                            i = r + 1;
                            let _ = &mut r;
                            continue;
                        }
                    }
                }
            }
        }
        i += 1;
    }
    let labelled_effort = last_labelled_effort(&text);
    let model_raw = labelled_model.or(status_model).or(paren_model);
    out.model = normalize_screen_model_id(model_raw.as_deref());
    let effort_raw = labelled_effort.or(status_effort).or(paren_effort);
    out.effort = catalog.validate_effort("codex", effort_raw.as_deref());
    out
}

/// JS `extractScreenModelEffort`.
pub fn extract_screen_model_effort(
    engine: &str,
    screen_text: &str,
) -> SessionRuntimeConfig {
    let catalog = load_catalog_default();
    extract_screen_model_effort_with(&catalog, engine, screen_text)
}

fn extract_screen_model_effort_with(
    catalog: &EngineCatalog,
    engine: &str,
    screen_text: &str,
) -> SessionRuntimeConfig {
    let mut out = SessionRuntimeConfig::default();
    if js_trim(screen_text).is_empty() {
        return out;
    }
    if engine == "codex" {
        return extract_codex_screen_model_effort(catalog, screen_text);
    }
    let text = strip_ansi(screen_text);
    if engine == "agy" {
        let (agy, unmapped_orch) = extract_agy_screen_model_effort_detail(catalog, &text);
        if unmapped_orch {
            return out;
        }
        if agy.model.is_some() {
            return agy;
        }
    }
    out.model = normalize_screen_model_id(last_labelled_model(&text).as_deref());
    out.effort = catalog.validate_effort(engine, last_labelled_effort(&text).as_deref());
    if engine == "claude" && out.effort.is_none() {
        let banner = last_claude_banner_effort(&text);
        out.effort = catalog.validate_effort(engine, banner.as_deref());
    }
    out
}

// ===== build / strip / apply =====

struct AgyBuilt {
    display: String,
}

fn agy_build_model_value(
    catalog: &EngineCatalog,
    model: Option<&str>,
    effort: Option<&str>,
) -> Option<AgyBuilt> {
    let raw = model.map(js_trim).unwrap_or("").to_string();
    if raw.is_empty() {
        return None;
    }
    let base: String;
    let mut effort_hint: Option<String> = None;
    let mut display_prefix: Option<String> = None;
    let paren_match = trailing_paren_group(&raw)
        .filter(|(open, capture)| *open > 0 && !capture.is_empty());
    if agy_is_known_display_prefix(catalog, &raw) {
        let reversed = agy_reverse_display_model(catalog, &raw)?;
        base = reversed.0;
        effort_hint = reversed.1;
    } else if let Some((open, _capture)) = paren_match {
        let prefix = js_trim(&raw[..open]).to_string();
        if prefix.is_empty() || !agy_is_known_display_prefix(catalog, &prefix) {
            return None;
        }
        let reversed = agy_reverse_display_model(catalog, &raw)?;
        display_prefix = Some(prefix);
        base = reversed.0;
        effort_hint = reversed.1;
    } else if contains_js_ws(&raw) {
        return None;
    } else {
        match agy_split_model_effort(&raw) {
            Some((b, e)) => {
                base = b;
                effort_hint = Some(e);
            }
            None => {
                base = raw.clone();
            }
        }
    }
    if base.is_empty() {
        return None;
    }
    if is_agy_orchestrator_model(&base) {
        let display = agy_model_display_prefix(catalog, &base).unwrap_or_else(|| base.clone());
        return Some(AgyBuilt { display });
    }
    let explicit = match effort {
        Some(e) => {
            let t = js_trim(e);
            if !t.is_empty() && !contains_js_ws(t) {
                catalog.validate_effort("agy", Some(t))
            } else {
                None
            }
        }
        None => None,
    };
    let eff = explicit.or_else(|| {
        effort_hint.and_then(|h| catalog.validate_effort("agy", Some(&h)))
    });
    let prefix = display_prefix.or_else(|| agy_model_display_prefix(catalog, &base));
    let Some(eff) = eff else {
        let display = prefix.unwrap_or_else(|| base.clone());
        return Some(AgyBuilt { display });
    };
    let label = agy_effort_label(catalog, &eff);
    match (prefix, label) {
        (Some(p), Some(l)) => Some(AgyBuilt { display: format!("{p} ({l})") }),
        _ => Some(AgyBuilt { display: base.clone() }),
    }
}

fn build_model_effort_args_with(
    catalog: &EngineCatalog,
    engine: &str,
    model: Option<&str>,
    effort: Option<&str>,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let Some(spec) = catalog.spec(engine) else {
        return out;
    };
    let spec = spec.clone();
    if let Some(rotate) = catalog.rotate_spec(engine) {
        if rotate.get("supportsCliModelFlag") == Some(&Value::Bool(false)) {
            return out;
        }
    }
    let mf = spec_flag(&spec, "modelFlag");
    let ef_raw = match spec.get("effortFlag") {
        None | Some(Value::Null) => String::new(),
        Some(_) => spec_flag(&spec, "effortFlag"),
    };
    if engine == "agy" {
        if mf.is_empty() {
            return out;
        }
        let Some(built) = agy_build_model_value(catalog, model, effort) else {
            return out;
        };
        out.push("--settings".to_string());
        let mut json = String::from("{\"model\":");
        write_json_string(&built.display, &mut json);
        json.push('}');
        out.push(json);
        return out;
    }
    let m = match model {
        Some(model) => {
            let t = js_trim(model);
            if !t.is_empty() && !contains_js_ws(t) {
                t.to_string()
            } else {
                String::new()
            }
        }
        None => String::new(),
    };
    let eff: Option<String> = match effort {
        Some(e) => {
            let t = js_trim(e);
            if !t.is_empty() && !contains_js_ws(t) {
                catalog.validate_effort(engine, Some(t))
            } else {
                None
            }
        }
        None => None,
    };
    if !mf.is_empty() && !m.is_empty() {
        out.push(mf);
        out.push(m);
    }
    if engine == "claude" {
        if let Some(eff) = &eff {
            let mut json = String::from("{\"env\":{\"CLAUDE_CODE_EFFORT_LEVEL\":");
            write_json_string(eff, &mut json);
            json.push_str("},\"effortLevel\":");
            write_json_string(eff, &mut json);
            json.push('}');
            out.push("--settings".to_string());
            out.push(json);
            return out;
        }
    }
    if !ef_raw.is_empty() {
        if let Some(eff) = &eff {
            let parts: Vec<&str> = ef_raw.split_whitespace().collect();
            if parts.is_empty() {
                return out;
            }
            let prefix = parts[1..].join(" ");
            if !prefix.is_empty() {
                out.push(parts[0].to_string());
                out.push(format!("{prefix}{eff}"));
            } else {
                out.push(ef_raw.clone());
                out.push(eff.clone());
            }
        }
    }
    out
}

/// JS `buildModelEffortArgs(engine, { model, effort })`.
pub fn build_model_effort_args(
    engine: &str,
    model: Option<&str>,
    effort: Option<&str>,
) -> Vec<String> {
    build_model_effort_args_with(
        &load_catalog_default(),
        engine,
        model,
        effort,
    )
}

fn strip_model_effort_args_with(
    catalog: &EngineCatalog,
    engine: &str,
    tokens: &[String],
) -> Vec<String> {
    let toks: Vec<String> = tokens.to_vec();
    let (value_flags, prefix_rules) = model_effort_flags(catalog, engine);
    if value_flags.is_empty() && prefix_rules.is_empty() {
        return toks;
    }
    let agy_settings = engine == "agy";
    let claude_settings = engine == "claude";
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < toks.len() {
        let tok = toks[i].clone();
        if value_flags.contains(&tok) {
            i += 2;
            continue;
        }
        if value_flags.iter().any(|f| tok.starts_with(&format!("{f}="))) {
            i += 1;
            continue;
        }
        if agy_settings || claude_settings {
            let strip_key = if agy_settings { "model" } else { "effortLevel" };
            if tok == "--settings" {
                let next = toks.get(i + 1).map(String::as_str);
                match settings_json_without_key(next, strip_key) {
                    SettingsStrip::RemoveAll => {
                        i += 2;
                        continue;
                    }
                    SettingsStrip::Replaced(s) => {
                        out.push(tok);
                        out.push(s);
                        i += 2;
                        continue;
                    }
                    SettingsStrip::Untouched => {
                        out.push(tok);
                        i += 1;
                        continue;
                    }
                }
            }
            if let Some(rest) = tok.strip_prefix("--settings=") {
                match settings_json_without_key(Some(rest), strip_key) {
                    SettingsStrip::RemoveAll => {
                        i += 1;
                        continue;
                    }
                    SettingsStrip::Replaced(s) => {
                        out.push(format!("--settings={s}"));
                        i += 1;
                        continue;
                    }
                    SettingsStrip::Untouched => {
                        out.push(tok);
                        i += 1;
                        continue;
                    }
                }
            }
        }
        if let Some(rule) = prefix_rules.iter().find(|r| tok == r.switch) {
            if let Some(nxt) = toks.get(i + 1) {
                if nxt.starts_with(&rule.prefix) {
                    i += 2;
                    continue;
                }
            }
        }
        out.push(tok);
        i += 1;
    }
    out
}

/// JS `stripModelEffortArgs(engine, tokens)`.
pub fn strip_model_effort_args(engine: &str, tokens: &[String]) -> Vec<String> {
    strip_model_effort_args_with(&load_catalog_default(), engine, tokens)
}

/// JS `applyResumeRuntimeToTokens(engine, tokens, runtime)`.
pub fn apply_resume_runtime_to_tokens(
    engine: &str,
    tokens: &[String],
    runtime: &ResumeRuntimeResult,
) -> Vec<String> {
    let base: Vec<String> = tokens.to_vec();
    let extra: Vec<String> = runtime
        .extra_args
        .iter()
        .filter(|a| !a.is_empty())
        .cloned()
        .collect();
    if extra.is_empty() {
        return base;
    }
    let mut out = strip_model_effort_args(engine, &base);
    out.extend(extra);
    out
}

// ===== extractSessionRuntimeConfig =====

fn read_cached_agy_screen_runtime(catalog: &EngineCatalog, ctx: &ResumeRuntimeProbe) -> SessionRuntimeConfig {
    let (Some(sid), Some(cwd)) = (ctx.session_id.as_deref().and_then(trimmed_non_empty), ctx.cwd.as_deref()) else { return SessionRuntimeConfig::default(); };
    for dir in cwd.ancestors().take(6) {
        let Some(obj) = read_json_object_safe(&dir.join("work/runtime/seat-runtime.json").to_string_lossy()) else { continue };
        let Some(members) = obj.get("members").and_then(Value::as_object) else { break };
        for entry in members.values().filter(|e| obj_str_trimmed(e, "nativeId").as_deref() == Some(sid.as_str())) {
            let Some(raw) = obj_str_trimmed(entry, "screenModel").or_else(|| obj_str_trimmed(entry, "model")) else { continue };
            let parsed = agy_reverse_display_model(catalog, &raw);
            let model = parsed.as_ref().map(|p| p.0.clone()).unwrap_or(raw);
            let effort_raw = obj_str_trimmed(entry, "screenEffort").or_else(|| obj_str_trimmed(entry, "effort")).or_else(|| parsed.as_ref().and_then(|p| p.1.clone()));
            let effort = (!is_agy_orchestrator_model(&model)).then(|| catalog.validate_effort("agy", effort_raw.as_deref())).flatten();
            return SessionRuntimeConfig { model: Some(model), effort };
        }
        break;
    }
    SessionRuntimeConfig::default()
}

fn read_cached_seat_runtime(catalog: &EngineCatalog, engine: &str, ctx: &ResumeRuntimeProbe) -> SessionRuntimeConfig {
    let (Some(sid), Some(cwd)) = (ctx.session_id.as_deref().and_then(trimmed_non_empty), ctx.cwd.as_deref()) else { return SessionRuntimeConfig::default(); };
    for dir in cwd.ancestors().take(6) {
        let Some(obj) = read_json_object_safe(&dir.join("work/runtime/seat-runtime.json").to_string_lossy()) else { continue };
        let Some(members) = obj.get("members").and_then(Value::as_object) else { break };
        for entry in members.values().filter(|e| obj_str_trimmed(e, "nativeId").as_deref() == Some(sid.as_str())) {
            let Some(model) = obj_str_trimmed(entry, "model").or_else(|| obj_str_trimmed(entry, "screenModel")) else { continue };
            let effort = obj_str_trimmed(entry, "effort").or_else(|| obj_str_trimmed(entry, "screenEffort"));
            return SessionRuntimeConfig { model: Some(model), effort: catalog.validate_effort(engine, effort.as_deref()) };
        }
        break;
    }
    SessionRuntimeConfig::default()
}

fn extract_session_runtime_config_with(
    catalog: &EngineCatalog,
    engine: &str,
    ctx: &ResumeRuntimeProbe,
) -> SessionRuntimeConfig {
    let mut out = SessionRuntimeConfig::default();
    if catalog.spec(engine).is_none() {
        return out;
    }
    let proc_root = proc_root_str(ctx);
    let toks = session_runtime_fg_tokens(ctx, &proc_root);
    let legacy_only = is_legacy_fg_argv_only(ctx, toks.len());
    let explicit_model = ctx
        .explicit_model
        .as_deref()
        .and_then(trimmed_non_empty);
    let explicit_effort = ctx
        .explicit_effort
        .as_deref()
        .and_then(trimmed_non_empty);
    let screen = match ctx.screen_text.as_deref() {
        Some(text) if !js_trim(text).is_empty() => {
            extract_screen_model_effort_with(catalog, engine, text)
        }
        _ => SessionRuntimeConfig::default(),
    };
    let has_screen = screen.model.is_some() || screen.effort.is_some();
    let jsonl_path_str = probe_opt_str(&ctx.jsonl_path);

    if engine == "agy" {
        if explicit_model.is_none() && ctx.screen_text.as_deref().is_some_and(|t| extract_agy_screen_model_effort_detail(catalog, &strip_ansi(t)).1) {
            return out;
        }
        let cached = read_cached_agy_screen_runtime(catalog, ctx);
        let fg = fg_argv_runtime(catalog, "agy", &toks);
        let (mut fg_model, mut fg_effort) = (None, catalog.validate_effort("agy", fg.effort.as_deref()));
        if let Some((b, e)) = fg.model.as_deref().and_then(trimmed_non_empty).and_then(|fm| agy_reverse_display_model(catalog, &fm)) {
            fg_model = Some(b);
            fg_effort = fg_effort.or_else(|| catalog.validate_effort("agy", e.as_deref()));
        }
        let settings_file = engine_settings_file_path("agy", ctx);
        let settings = if legacy_should_skip_settings(legacy_only, settings_file.as_deref()) {
            SettingsRuntime::default()
        } else {
            agy_settings_runtime(catalog, ctx)
        };
        let (transcript_model, transcript_effort) = agy_annotation_and_transcript_runtime(
            catalog,
            ctx,
            jsonl_path_str.as_deref(),
            settings.model.as_deref(),
        );
        let mut model = explicit_model.clone().or(screen.model.clone()).or(cached.model.clone()).or(transcript_model.clone()).or(settings.model.clone()).or(fg_model.clone());
        let mut suffix_effort: Option<String> = None;
        if let Some((b, e)) = model.as_deref().and_then(agy_split_model_effort) {
            model = Some(b);
            suffix_effort = Some(e);
        }
        if model.as_deref().is_some_and(is_agy_orchestrator_model) {
            return SessionRuntimeConfig { model, effort: None };
        }
        let same = |src: &Option<String>| src.is_none() || *src == model;
        let by_base = model.as_deref().and_then(|m| settings.effort_by_base.as_ref()?.as_object()?.get(m)?.as_str()).and_then(trimmed_non_empty);
        let effort = first_non_empty(vec![
            explicit_effort, same(&screen.model).then_some(screen.effort).flatten(), same(&cached.model).then_some(cached.effort).flatten(),
            same(&transcript_model).then_some(transcript_effort).flatten(),
            suffix_effort, by_base, same(&settings.model).then_some(settings.effort_hint).flatten(), settings.effort,
            same(&fg_model).then_some(fg_effort).flatten(),
        ]);
        out.model = model;
        out.effort = catalog.validate_effort("agy", effort.as_deref());
        return out;
    }

    let cached = read_cached_seat_runtime(catalog, engine, ctx);
    let fg = fg_argv_runtime(catalog, engine, &toks);
    let transcript = transcript_runtime(engine, jsonl_path_str.as_deref());
    let settings_file = engine_settings_file_path(engine, ctx);
    let settings = if legacy_should_skip_settings(legacy_only, settings_file.as_deref()) {
        SettingsRuntime::default()
    } else {
        read_settings_runtime(catalog, engine, ctx)
    };
    let (settings_model, settings_effort) = (settings.model, settings.effort);
    let settings_cfg = SessionRuntimeConfig { model: settings_model.clone(), effort: settings_effort.clone() };
    let ordered: Vec<SessionRuntimeConfig> = if legacy_only {
        vec![cached.clone(), fg.clone(), transcript.clone(), settings_cfg.clone()]
    } else if engine == "claude" {
        vec![cached.clone(), transcript.clone(), fg.clone(), settings_cfg]
    } else {
        vec![cached.clone(), transcript.clone(), settings_cfg, fg.clone()]
    };
    let with_screen: Vec<SessionRuntimeConfig> = if has_screen {
        let mut v = vec![screen.clone()];
        v.extend(ordered);
        v
    } else {
        ordered
    };
    out.model = explicit_model.or_else(|| {
        first_non_empty(with_screen.iter().map(|x| x.model.clone()).collect())
    });
    out.effort = explicit_effort.or_else(|| {
        first_non_empty(with_screen.iter().map(|x| x.effort.clone()).collect())
    });
    out.effort = catalog.validate_effort(engine, out.effort.as_deref());
    out
}

/// JS `extractSessionRuntimeConfig(engine, ctx)`.
pub fn extract_session_runtime_config(
    engine: &str,
    ctx: &ResumeRuntimeProbe,
) -> SessionRuntimeConfig {
    extract_session_runtime_config_with(&load_catalog_default(), engine, ctx)
}

// ===== omp config path =====

fn resolve_omp_config_path_with_env(
    agent_dir: Option<&str>,
    home: Option<&str>,
    config_path: Option<&str>,
    env_override: Option<&BTreeMap<String, String>>,
) -> String {
    let pick = |raw: Option<&str>, allow_file: bool| -> Option<String> {
        let s = raw.map(js_trim).unwrap_or("");
        if s.is_empty() {
            return None;
        }
        let p = expand_tilde(s);
        if allow_file {
            let base = path_basename_str(&p).to_lowercase();
            if base.ends_with(".yml") || base.ends_with(".yaml") {
                return Some(p);
            }
        }
        Some(js_join(&[&p, "config.yml"]))
    };
    if let Some(direct) = config_path.and_then(trimmed_non_empty) {
        return expand_tilde(&direct);
    }
    if let Some(from_agent) = pick(agent_dir, true) {
        return from_agent;
    }
    let env_dir: String = match env_override {
        Some(map) => map
            .get("PI_CODING_AGENT_DIR")
            .map(|s| js_trim(s).to_string())
            .unwrap_or_default(),
        None => std::env::var("PI_CODING_AGENT_DIR")
            .map(|s| js_trim(&s).to_string())
            .unwrap_or_default(),
    };
    if !env_dir.is_empty() {
        return js_join(&[&expand_tilde(&env_dir), "config.yml"]);
    }
    let h = match home.and_then(trimmed_non_empty) {
        Some(h) => expand_tilde(&h),
        None => expand_tilde("~"),
    };
    js_join(&[&h, ".omp", "agent", "config.yml"])
}

/// JS `resolveOmpConfigPath({ agentDir, home, configPath })`.
/// Reads `PI_CODING_AGENT_DIR` from the process environment, exactly like
/// the JS original.
pub fn resolve_omp_config_path(
    agent_dir: Option<&Path>,
    home: Option<&Path>,
    config_path: Option<&Path>,
) -> String {
    let a = agent_dir.map(|p| p.to_string_lossy().into_owned());
    let h = home.map(|p| p.to_string_lossy().into_owned());
    let c = config_path.map(|p| p.to_string_lossy().into_owned());
    resolve_omp_config_path_with_env(a.as_deref(), h.as_deref(), c.as_deref(), None)
}

// ===== home candidates / proc tree / session storage location =====

fn resolve_home_candidates(
    pid: Option<u32>,
    proc_root: &str,
    home: Option<&str>,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |raw: Option<String>| {
        if let Some(s) = raw {
            let t = js_trim(&s).to_string();
            if t.starts_with('/') {
                out.push(t);
            }
        }
    };
    push(read_proc_env_var(pid, "HOME", proc_root));
    push(home.map(str::to_string));
    push(real_host_home());
    push(Some(homedir_js()));
    dedupe_paths(out)
}

fn expand_tilde_candidates(p: &str, homes: &[String]) -> Vec<String> {
    let homes: Vec<String> = homes.iter().filter(|h| !h.is_empty()).cloned().collect();
    let mut expansions: Vec<String> = Vec::new();
    if p == "~" {
        expansions.extend(homes.iter().cloned());
    } else if let Some(rest) = p.strip_prefix("~/") {
        for h in &homes {
            expansions.push(js_join(&[h, rest]));
        }
    } else if !p.is_empty() {
        expansions.push(p.to_string());
    }
    let mut with_real = expansions.clone();
    for x in &expansions {
        if let Some(rp) = realpath_str(x) {
            with_real.push(rp);
        }
    }
    dedupe_paths(with_real)
}

struct ProcTreeInfo {
    ppid: Option<u32>,
    comm: String,
    tokens: Vec<String>,
}

fn snapshot_proc_tree(
    proc_root: &str,
) -> (BTreeMap<u32, ProcTreeInfo>, BTreeMap<u32, Vec<u32>>) {
    let mut proc_map: BTreeMap<u32, ProcTreeInfo> = BTreeMap::new();
    let mut children: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    let Ok(rd) = std::fs::read_dir(proc_root) else {
        return (proc_map, children);
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let Ok(p) = name.parse::<u32>() else { continue };
        if p <= 1 || !is_pid_alive(Some(p), proc_root) {
            continue;
        }
        let stat = read_proc_stat_info(p, proc_root);
        let tokens = read_proc_cmdline_tokens(Some(p), proc_root);
        let ppid = stat.as_ref().and_then(|s| s.ppid);
        let comm = stat.map(|s| s.comm).unwrap_or_default();
        if let Some(pp) = ppid {
            if pp > 1 {
                children.entry(pp).or_default().push(p);
            }
        }
        proc_map.insert(p, ProcTreeInfo { ppid, comm, tokens });
    }
    (proc_map, children)
}

fn is_codex_binary_token(tok: &str) -> bool {
    let b = path_basename_str(tok);
    if b.is_empty() || b.starts_with("codex-pane-launch") {
        return false;
    }
    b == "codex" || b.starts_with("codex-")
}

fn is_codex_managed_daemon_tokens(tokens: &[String]) -> bool {
    tokens.iter().any(|t| is_codex_binary_token(t))
        && tokens.iter().any(|t| t == "app-server")
        && tokens.iter().any(|t| t == "--managed-daemon")
}

fn is_codex_app_server_tokens(tokens: &[String]) -> bool {
    !tokens.is_empty()
        && is_codex_binary_token(&tokens[0])
        && tokens[1..].iter().any(|t| t == "app-server")
        && !tokens.iter().any(|t| t == "--managed-daemon")
}

fn is_shell_or_launcher_parent(tokens: &[String], comm: &str) -> bool {
    let c = js_trim(comm);
    if matches!(c, "sh" | "bash" | "zsh" | "dash" | "fish") || c.starts_with("codex-pane-laun") {
        return true;
    }
    if tokens.is_empty() {
        return false;
    }
    let b0 = path_basename_str(&tokens[0])
        .trim_start_matches('-')
        .to_lowercase();
    if ["sh", "bash", "zsh", "dash", "fish"].contains(&b0.as_str())
        || b0.starts_with("codex-pane-launch")
    {
        return true;
    }
    if tokens.len() > 1 {
        let b1 = path_basename_str(&tokens[1]).to_lowercase();
        if b1.starts_with("codex-pane-launch") {
            return true;
        }
    }
    false
}

fn normalize_unix_socket_uri(raw: &str) -> Option<String> {
    let s = js_trim(raw);
    let rest = s.strip_prefix("unix://")?;
    (!rest.is_empty()).then(|| s.to_string())
}

fn extract_flag_socket_uri(tokens: &[String], flag: &str) -> Option<String> {
    for i in 0..tokens.len() {
        let t = &tokens[i];
        if t == flag {
            if let Some(nxt) = tokens.get(i + 1) {
                if let Some(u) = normalize_unix_socket_uri(nxt) {
                    return Some(u);
                }
            }
        } else if let Some(rest) = t.strip_prefix(&format!("{flag}=")) {
            if let Some(u) = normalize_unix_socket_uri(rest) {
                return Some(u);
            }
        }
    }
    None
}

fn collect_codex_session_pids(
    pid: Option<u32>,
    fg_pid: Option<u32>,
    term_pid: Option<u32>,
    fg_argv_tokens: &[String],
    proc_root: &str,
) -> Vec<u32> {
    let (proc_map, children) = snapshot_proc_tree(proc_root);
    let mut out: Vec<u32> = Vec::new();
    let mut seen: HashSet<u32> = HashSet::new();
    let push_pid = |raw: Option<u32>, out: &mut Vec<u32>, seen: &mut HashSet<u32>| {
        let Some(p) = raw else { return };
        if p <= 1 || seen.contains(&p) {
            return;
        }
        if !is_pid_alive(Some(p), proc_root) {
            return;
        }
        let tokens = proc_map
            .get(&p)
            .map(|info| info.tokens.clone())
            .unwrap_or_else(|| read_proc_cmdline_tokens(Some(p), proc_root));
        if is_codex_managed_daemon_tokens(&tokens) {
            return;
        }
        seen.insert(p);
        out.push(p);
    };
    push_pid(pid.or(fg_pid), &mut out, &mut seen);
    push_pid(fg_pid, &mut out, &mut seen);
    push_pid(term_pid, &mut out, &mut seen);

    if let Some(tnum) = term_pid.filter(|p| *p > 1) {
        let mut queue: Vec<u32> = vec![tnum];
        let mut visited: HashSet<u32> = HashSet::new();
        visited.insert(tnum);
        let mut qi = 0;
        while qi < queue.len() {
            let cur = queue[qi];
            qi += 1;
            if let Some(kids) = children.get(&cur) {
                for kid in kids.clone() {
                    if kid <= 1 || visited.contains(&kid) {
                        continue;
                    }
                    visited.insert(kid);
                    if let Some(info) = proc_map.get(&kid) {
                        if is_codex_managed_daemon_tokens(&info.tokens) {
                            continue;
                        }
                    }
                    push_pid(Some(kid), &mut out, &mut seen);
                    queue.push(kid);
                }
            }
        }
    }

    for cand in [pid, fg_pid] {
        let Some(p) = cand.filter(|x| *x > 1) else { continue };
        let ppid = proc_map
            .get(&p)
            .and_then(|i| i.ppid)
            .or_else(|| read_proc_stat_info(p, proc_root).and_then(|s| s.ppid));
        let Some(ppid) = ppid.filter(|x| *x > 1) else { continue };
        let (parent_tokens, parent_comm) = match proc_map.get(&ppid) {
            Some(info) => (info.tokens.clone(), info.comm.clone()),
            None => (
                read_proc_cmdline_tokens(Some(ppid), proc_root),
                read_proc_stat_info(ppid, proc_root).map(|s| s.comm).unwrap_or_default(),
            ),
        };
        if !is_shell_or_launcher_parent(&parent_tokens, &parent_comm) {
            continue;
        }
        if let Some(sibs) = children.get(&ppid) {
            for sib in sibs.clone() {
                if sib <= 1 {
                    continue;
                }
                if let Some(info) = proc_map.get(&sib) {
                    if is_codex_managed_daemon_tokens(&info.tokens) {
                        continue;
                    }
                }
                push_pid(Some(sib), &mut out, &mut seen);
            }
        }
    }

    let mut remote_uris: HashSet<String> = HashSet::new();
    if let Some(u) = extract_flag_socket_uri(fg_argv_tokens, "--remote") {
        remote_uris.insert(u);
    }
    for p in out.clone() {
        let tokens = proc_map
            .get(&p)
            .map(|i| i.tokens.clone())
            .unwrap_or_else(|| read_proc_cmdline_tokens(Some(p), proc_root));
        if let Some(u) = extract_flag_socket_uri(&tokens, "--remote") {
            remote_uris.insert(u);
        }
    }
    if !remote_uris.is_empty() {
        for (cand_pid, info) in &proc_map {
            if !is_codex_app_server_tokens(&info.tokens) {
                continue;
            }
            if let Some(uri) = extract_flag_socket_uri(&info.tokens, "--listen") {
                if remote_uris.contains(&uri) {
                    let cp = *cand_pid;
                    push_pid(Some(cp), &mut out, &mut seen);
                }
            }
        }
    }
    out
}

fn collect_proc_open_files<F>(pid: Option<u32>, proc_root: &str, matcher: F) -> Vec<String>
where
    F: Fn(&str) -> Option<String>,
{
    let mut hits = Vec::new();
    let Some(pid) = pid.filter(|p| *p > 0) else {
        return hits;
    };
    if !is_pid_alive(Some(pid), proc_root) {
        return hits;
    }
    let fd_dir = Path::new(proc_root).join(pid.to_string()).join("fd");
    let Ok(rd) = std::fs::read_dir(&fd_dir) else {
        return hits;
    };
    for entry in rd.flatten() {
        if let Ok(target) = std::fs::read_link(entry.path()) {
            let t = target.to_string_lossy().into_owned();
            if let Some(hit) = matcher(&t) {
                hits.push(hit);
            }
        }
    }
    hits
}

fn agy_presence_lock_valid(name: &str) -> bool {
    // /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\.lock$/i
    let lower = name.to_lowercase();
    let Some(uuid) = lower.strip_suffix(".lock") else {
        return false;
    };
    let parts: Vec<&str> = uuid.split('-').collect();
    if parts.len() != 5 {
        return false;
    }
    let lens = [8usize, 4, 4, 4, 12];
    parts.iter().zip(lens.iter()).all(|(part, len)| {
        part.len() == *len && part.chars().all(|c| c.is_ascii_hexdigit())
    })
}

fn resolve_agy_root_from_proc_fd(pid: Option<u32>, proc_root: &str) -> Option<String> {
    let mut locks: BTreeSet<String> = BTreeSet::new();
    let matcher = |t: &str| -> Option<String> {
        if agy_presence_lock_valid(&path_basename_str(t))
            && path_basename_str(&path_dirname_str(t)) == "presence"
        {
            Some(t.to_string())
        } else {
            None
        }
    };
    for target in collect_proc_open_files(pid, proc_root, matcher) {
        if let Some(canonical) = realpath_str(&target) {
            if path_basename_str(&path_dirname_str(&canonical)) != "presence" {
                continue;
            }
            if !agy_presence_lock_valid(&path_basename_str(&canonical)) {
                continue;
            }
            if !path_is_file(&canonical) {
                continue;
            }
            locks.insert(canonical);
        }
    }
    if locks.len() != 1 {
        return None;
    }
    let lock = locks.into_iter().next().unwrap();
    Some(path_dirname_str(&path_dirname_str(&lock)))
}

fn store_dir_str(spec: &Value, key: &str) -> Option<String> {
    spec.get("sessionStore")
        .and_then(|s| s.get(key))
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn measure_agy_storage(
    catalog: &EngineCatalog,
    native_id: &str,
    fg_pid: Option<u32>,
    home: Option<&str>,
    proc_root: &str,
) -> Option<String> {
    if native_id.is_empty() || native_id == "?" || native_id == "—" {
        return None;
    }
    let spec = catalog.spec("agy")?.clone();
    let conversations_dir = store_dir_str(&spec, "conversationsDir")?;
    let default_root = path_dirname_str(&expand_tilde(&conversations_dir));
    let fd_root = fg_pid.and_then(|p| resolve_agy_root_from_proc_fd(Some(p), proc_root));
    let homes = resolve_home_candidates(fg_pid, proc_root, home);
    let homes_dedup = dedupe_paths(homes);
    let expanded_roots: Vec<String> = expand_tilde_candidates(&conversations_dir, &homes_dedup)
        .iter()
        .map(|c| path_dirname_str(c))
        .collect();
    let mut roots: Vec<String> = Vec::new();
    if let Some(r) = fd_root.clone() {
        roots.push(r);
    }
    roots.extend(expanded_roots);
    roots.push(default_root.clone());
    let roots = dedupe_paths(roots);
    let db_name = format!("{native_id}.db");
    let root = roots
        .iter()
        .find(|r| stat_size_or_null(&js_join(&[r, "conversations", &db_name])).is_some())
        .cloned()
        .or(fd_root)
        .or_else(|| roots.last().cloned())
        .unwrap_or(default_root);
    let jsonl_path = js_join(&[
        &root,
        "brain",
        native_id,
        ".system_generated",
        "logs",
        "transcript_full.jsonl",
    ]);
    stat_size_or_null(&jsonl_path)?;
    Some(jsonl_path)
}

fn find_claude_transcript_path(
    catalog: &EngineCatalog,
    native_id: &str,
    fg_pid: Option<u32>,
    proc_root: &str,
) -> Option<String> {
    let spec = catalog.spec("claude")?;
    let projects_dir = store_dir_str(spec, "projectsDir")?;
    let cfg_dir = fg_pid.and_then(|p| read_proc_env_var(Some(p), "CLAUDE_CONFIG_DIR", proc_root));
    let mut candidate_dirs: Vec<String> = Vec::new();
    if let Some(cfg) = cfg_dir {
        candidate_dirs.push(js_join(&[&expand_tilde(&cfg), "projects"]));
    }
    candidate_dirs.push(expand_tilde(&projects_dir));
    let mut seen: HashSet<String> = HashSet::new();
    for pdir in candidate_dirs {
        if !seen.insert(pdir.clone()) || !path_exists(&pdir) {
            continue;
        }
        let Ok(rd) = std::fs::read_dir(&pdir) else { continue };
        for entry in rd.flatten() {
            let proj = entry.file_name().to_string_lossy().into_owned();
            let f = js_join(&[&pdir, &proj, &format!("{native_id}.jsonl")]);
            if path_exists(&f) {
                return Some(f);
            }
        }
    }
    None
}

fn collect_codex_rollouts(dir: &str) -> Vec<String> {
    fn visit(d: &str, out: &mut Vec<String>) {
        let Ok(rd) = std::fs::read_dir(d) else { return };
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let full = js_join(&[d, &name]);
            match entry.file_type() {
                Ok(ft) if ft.is_dir() => visit(&full, out),
                Ok(ft) if ft.is_file() => {
                    if name.starts_with("rollout-") && name.ends_with(".jsonl") {
                        out.push(full);
                    }
                }
                _ => {}
            }
        }
    }
    let mut out = Vec::new();
    visit(dir, &mut out);
    out
}

fn find_codex_rollout_path(
    catalog: &EngineCatalog,
    native_id: &str,
    fg_pid: Option<u32>,
    term_pid: Option<u32>,
    fg_argv_tokens: &[String],
    home: Option<&str>,
    proc_root: &str,
) -> Option<String> {
    let spec = catalog.spec("codex")?;
    let sessions_dir = store_dir_str(spec, "sessionsDir")?;
    let session_pids = if fg_pid.is_some() || term_pid.is_some() {
        collect_codex_session_pids(fg_pid, fg_pid, term_pid, fg_argv_tokens, proc_root)
    } else {
        Vec::new()
    };
    for spid in &session_pids {
        let matcher = |t: &str| -> Option<String> {
            let lower = t.to_lowercase();
            if t.contains(native_id)
                && lower.ends_with(".jsonl")
                && lower.contains("rollout-")
            {
                Some(t.to_string())
            } else {
                None
            }
        };
        let hits = collect_proc_open_files(Some(*spid), proc_root, matcher);
        if let Some(hit) = hits.into_iter().next() {
            if path_exists(&hit) {
                return Some(hit);
            }
        }
    }
    let mut env_pid_strs: Vec<String> = Vec::new();
    for p in [fg_pid, term_pid].into_iter().flatten() {
        env_pid_strs.push(p.to_string());
    }
    for p in &session_pids {
        env_pid_strs.push(p.to_string());
    }
    let env_pids: Vec<u32> = dedupe_paths(env_pid_strs)
        .iter()
        .filter_map(|s| s.parse::<u32>().ok())
        .collect();
    let mut homes: Vec<String> = Vec::new();
    for p in &env_pids {
        if let Some(h) = read_proc_env_var(Some(*p), "HOME", proc_root) {
            if !h.is_empty() {
                homes.push(h);
            }
        }
    }
    homes.extend(resolve_home_candidates(fg_pid, proc_root, home));
    let homes = dedupe_paths(homes);
    let mut dir_candidates: Vec<String> = Vec::new();
    for p in &env_pids {
        if let Some(ch) = read_proc_env_var(Some(*p), "CODEX_HOME", proc_root) {
            let joined = js_join(&[&ch, "sessions"]);
            dir_candidates.extend(expand_tilde_candidates(&joined, &homes));
        }
    }
    dir_candidates.push(expand_tilde(&sessions_dir));
    dir_candidates.extend(expand_tilde_candidates(&sessions_dir, &homes));
    let mut seen_real: HashSet<String> = HashSet::new();
    let mut hits: Vec<(String, std::time::SystemTime)> = Vec::new();
    for d in dedupe_paths(dir_candidates) {
        let rp = realpath_str(&d).unwrap_or(d.clone());
        if !seen_real.insert(rp) {
            continue;
        }
        for f in collect_codex_rollouts(&d) {
            if !f.contains(native_id) {
                continue;
            }
            if let Some(m) = stat_mtime(&f) {
                hits.push((f, m));
            }
        }
    }
    hits.sort_by(|a, b| b.1.cmp(&a.1));
    hits.into_iter().next().map(|(f, _)| f)
}

fn collect_pi_sessions_from_root(root: &str) -> Vec<String> {
    let mut files = Vec::new();
    if !path_exists(root) {
        return files;
    }
    let Ok(rd) = std::fs::read_dir(root) else {
        return files;
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let full = js_join(&[root, &name]);
        match entry.file_type() {
            Ok(ft) if ft.is_dir() => {
                if let Ok(rd2) = std::fs::read_dir(&full) {
                    for e2 in rd2.flatten() {
                        let n2 = e2.file_name().to_string_lossy().into_owned();
                        if e2.file_type().map(|t| t.is_file()).unwrap_or(false)
                            && n2.ends_with(".jsonl")
                        {
                            files.push(js_join(&[&full, &n2]));
                        }
                    }
                }
            }
            Ok(ft) if ft.is_file() => {
                if name.ends_with(".jsonl") {
                    files.push(full);
                }
            }
            _ => {}
        }
    }
    files
}

fn uuid_from_pi_filename(path: &str) -> Option<String> {
    // /_([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\.jsonl$/i
    let base = path_basename_str(path);
    let stem = base.strip_suffix(".jsonl").or_else(|| {
        let lower = base.to_lowercase();
        lower.strip_suffix(".jsonl").and({
            // case-insensitive suffix: fall back to byte slicing below
            None
        })
    });
    let stem = match stem {
        Some(s) => s.to_string(),
        None => {
            if base.to_lowercase().ends_with(".jsonl") {
                base[..base.len() - ".jsonl".len()].to_string()
            } else {
                base.clone()
            }
        }
    };
    let underscore = stem.rfind('_')?;
    let candidate = &stem[underscore + 1..];
    // validate uuid shape
    let parts: Vec<&str> = candidate.split('-').collect();
    if parts.len() != 5 {
        return None;
    }
    let lens = [8usize, 4, 4, 4, 12];
    if parts
        .iter()
        .zip(lens.iter())
        .all(|(p, l)| p.len() == *l && p.chars().all(|c| c.is_ascii_hexdigit()))
    {
        Some(candidate.to_string())
    } else {
        None
    }
}

fn pi_session_id_from_file(file_path: &str) -> Option<String> {
    if let Some(id) = uuid_from_pi_filename(file_path) {
        return Some(id);
    }
    let head = read_file_head_utf8(file_path, 4096);
    let first = head.split('\n').next().unwrap_or("");
    let parsed: Value = serde_json::from_str(first).ok()?;
    if parsed.get("type").and_then(Value::as_str) == Some("session") {
        if let Some(id) = parsed.get("id").and_then(Value::as_str) {
            if let Some(t) = trimmed_non_empty(id) {
                return Some(t);
            }
        }
    }
    None
}

fn sorted_latest_path(files: &mut Vec<String>) -> Option<String> {
    let mut with_mtime: Vec<(String, std::time::SystemTime)> = Vec::new();
    for f in files.drain(..) {
        match stat_mtime(&f) {
            Some(m) => with_mtime.push((f, m)),
            None => return None,
        }
    }
    with_mtime.sort_by(|a, b| b.1.cmp(&a.1));
    with_mtime.into_iter().next().map(|(f, _)| f)
}

fn find_pi_session_path(
    catalog: &EngineCatalog,
    native_id: &str,
    home: Option<&str>,
) -> Option<String> {
    let spec = catalog.spec("pi")?;
    let sessions_dir = store_dir_str(spec, "sessionsDir")?;
    // JS `findPiSessionPath` only expands the store path against the
    // process homedir.  In the panel/CLI parity setting the effective
    // home (probe home / proc HOME) is the isolated instance home, so we
    // additionally search that expansion — this only *adds* the
    // first-line-id match that the JS fallback (path-contains) cannot
    // see, and matches the CLI when HOME == probe home.
    let mut roots: Vec<String> = vec![expand_tilde(&sessions_dir)];
    if let Some(home) = home {
        let t = js_trim(home);
        if !t.is_empty() {
            let expanded_home = expand_tilde(t);
            let with_home_root = if sessions_dir == "~" {
                expanded_home.clone()
            } else if let Some(rest) = sessions_dir.strip_prefix("~/") {
                js_join(&[&expanded_home, rest])
            } else {
                expand_tilde(&sessions_dir)
            };
            roots.push(with_home_root);
        }
    }
    let mut files: Vec<String> = Vec::new();
    for root in dedupe_paths(roots) {
        files.extend(
            collect_pi_sessions_from_root(&root)
                .into_iter()
                .filter(|f| {
                    f.contains(native_id)
                        || pi_session_id_from_file(f).as_deref() == Some(native_id)
                }),
        );
    }
    let mut files = dedupe_paths(files);
    sorted_latest_path(&mut files)
}

fn find_kimi_wire_path(catalog: &EngineCatalog, native_id: &str) -> Option<String> {
    let spec = catalog.spec("kimi")?;
    let sessions_dir = store_dir_str(spec, "sessionsDir")?;
    let sroot = expand_tilde(&sessions_dir);
    if !path_exists(&sroot) || native_id.is_empty() || native_id == "?" || native_id == "—" {
        return None;
    }
    let mut dirs: Vec<String> = Vec::new();
    let Ok(rd) = std::fs::read_dir(&sroot) else { return None };
    for wd in rd.flatten() {
        if !wd.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let wd_name = wd.file_name().to_string_lossy().into_owned();
        let wdir = js_join(&[&sroot, &wd_name]);
        let Ok(rd2) = std::fs::read_dir(&wdir) else { continue };
        for sd in rd2.flatten() {
            let sd_name = sd.file_name().to_string_lossy().into_owned();
            if sd.file_type().map(|t| t.is_dir()).unwrap_or(false) && sd_name.contains(native_id) {
                dirs.push(js_join(&[&wdir, &sd_name]));
            }
        }
    }
    let mut files: Vec<String> = dirs
        .into_iter()
        .map(|d| js_join(&[&d, "agents", "main", "wire.jsonl"]))
        .filter(|f| path_exists(f))
        .collect();
    sorted_latest_path(&mut files)
}

struct SessionPids {
    fg_pid: Option<u32>,
    term_pid: Option<u32>,
}

fn measure_session_storage_jsonl(
    catalog: &EngineCatalog,
    engine: &str,
    native_id: Option<&str>,
    pids: SessionPids,
    fg_argv_tokens: &[String],
    home: Option<&str>,
    proc_root: &str,
) -> Option<String> {
    let (fg_pid, term_pid) = (pids.fg_pid, pids.term_pid);
    let id_ok = native_id
        .map(|id| !id.is_empty() && id != "?" && id != "—")
        .unwrap_or(false);
    if engine == "agy" {
        let id = native_id?;
        return measure_agy_storage(catalog, id, fg_pid, home, proc_root);
    }
    if matches!(engine, "claude" | "codex" | "pi" | "kimi") {
        if !id_ok {
            return None;
        }
        let id = native_id.unwrap();
        let f = match engine {
            "claude" => find_claude_transcript_path(catalog, id, fg_pid, proc_root),
            "codex" => find_codex_rollout_path(
                catalog,
                id,
                fg_pid,
                term_pid,
                fg_argv_tokens,
                home,
                proc_root,
            ),
            "kimi" => find_kimi_wire_path(catalog, id),
            _ => find_pi_session_path(catalog, id, home),
        }?;
        stat_size_or_null(&f)?;
        return Some(f);
    }
    None
}

fn resolve_session_transcript_path(
    catalog: &EngineCatalog,
    engine: &str,
    native_id: &str,
    home: Option<&str>,
    config_dir: Option<&str>,
) -> Option<String> {
    if native_id.is_empty() || native_id == "?" || native_id == "—" {
        return None;
    }
    let spec = catalog.spec(engine)?.clone();
    let store = spec.get("sessionStore")?.clone();
    let h: Option<String> = home.and_then(trimmed_non_empty).map(|t| expand_tilde(&t));
    let cfg: Option<String> = config_dir
        .and_then(trimmed_non_empty)
        .map(|t| expand_tilde(&t));
    let with_home = |p: &str| -> String {
        match &h {
            None => expand_tilde(p),
            Some(home) => {
                if p == "~" {
                    home.clone()
                } else if let Some(rest) = p.strip_prefix("~/") {
                    js_join(&[home, rest])
                } else {
                    expand_tilde(p)
                }
            }
        }
    };
    if engine == "agy" {
        let conversations = store.get("conversationsDir").and_then(Value::as_str)?;
        let root = path_dirname_str(&with_home(conversations));
        let f = js_join(&[
            &root,
            "brain",
            native_id,
            ".system_generated",
            "logs",
            "transcript_full.jsonl",
        ]);
        return path_exists(&f).then_some(f);
    }
    let store_type = store.get("type").and_then(Value::as_str).unwrap_or("");
    if store_type == "claudeJson" {
        let pdir = if let Some(cfg) = &cfg {
            js_join(&[cfg, "projects"])
        } else if let Some(home) = &h {
            js_join(&[home, ".claude", "projects"])
        } else {
            expand_tilde(store.get("projectsDir").and_then(Value::as_str)?)
        };
        if !path_exists(&pdir) {
            return None;
        }
        let Ok(rd) = std::fs::read_dir(&pdir) else { return None };
        for entry in rd.flatten() {
            let proj = entry.file_name().to_string_lossy().into_owned();
            let f = js_join(&[&pdir, &proj, &format!("{native_id}.jsonl")]);
            if path_exists(&f) {
                return Some(f);
            }
        }
        return None;
    }
    if store_type == "codexRollout" || store_type == "piSessions" {
        let sessions_dir = with_home(store.get("sessionsDir").and_then(Value::as_str)?);
        fn collect(d: &str, out: &mut Vec<String>) {
            let Ok(rd) = std::fs::read_dir(d) else { return };
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let full = js_join(&[d, &name]);
                match entry.file_type() {
                    Ok(ft) if ft.is_dir() => collect(&full, out),
                    Ok(ft) if ft.is_file() => {
                        if name.ends_with(".jsonl") {
                            out.push(full);
                        }
                    }
                    _ => {}
                }
            }
        }
        let mut files = Vec::new();
        collect(&sessions_dir, &mut files);
        let mut filtered: Vec<String> =
            files.into_iter().filter(|f| f.contains(native_id)).collect();
        return sorted_latest_path(&mut filtered);
    }
    if store_type == "kimiWire" {
        let sroot = with_home(store.get("sessionsDir").and_then(Value::as_str)?);
        if !path_exists(&sroot) {
            return None;
        }
        fn collect(d: &str, depth: usize, native_id: &str, out: &mut Vec<String>) {
            let Ok(rd) = std::fs::read_dir(d) else { return };
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let full = js_join(&[d, &name]);
                match entry.file_type() {
                    Ok(ft) if ft.is_dir() && depth < 4 => collect(&full, depth + 1, native_id, out),
                    Ok(ft) if ft.is_file() => {
                        if name == "wire.jsonl" && full.contains(native_id) {
                            out.push(full);
                        }
                    }
                    _ => {}
                }
            }
        }
        let mut files = Vec::new();
        collect(&sroot, 0, native_id, &mut files);
        return sorted_latest_path(&mut files);
    }
    None
}

// ===== opencode.db runtime (read-only via rusqlite) =====
//
// Mirrors JS `opencodeSessionRuntime` (engines.mjs): two steps only —
// `PRAGMA table_info(session_v2)` to find the model column, then
// `SELECT <model> FROM session_v2 WHERE id = ? LIMIT 1`. The JS has no
// `session`-table fallback, so neither does this. Any sqlite error
// degrades to nulls, exactly like the JS try/catch.

/// JS `safeIdent`: only `^[A-Za-z_][A-Za-z0-9_]*$` may be spliced into
/// SQL as an identifier; anything else is rejected (JS throws, which
/// its caller catches and degrades to nulls).
fn sqlite_safe_ident(name: &str) -> Option<String> {
    let mut chars = name.chars();
    let first_ok = chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
    let rest_ok = chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
    (first_ok && rest_ok).then(|| format!("\"{name}\""))
}

fn rusqlite_value_to_json(v: &rusqlite::types::Value) -> Value {
    use rusqlite::types::Value as SqlValue;
    match v {
        SqlValue::Null => Value::Null,
        SqlValue::Integer(i) => Value::Number((*i).into()),
        SqlValue::Real(f) => serde_json::Number::from_f64(*f)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        SqlValue::Text(s) => Value::String(s.clone()),
        SqlValue::Blob(b) => Value::String(String::from_utf8_lossy(b).into_owned()),
    }
}

fn opencode_session_runtime(ctx: &ResumeRuntimeProbe) -> SettingsRuntime {
    let mut out = SettingsRuntime::default();
    let Some(session_id) = ctx.session_id.as_deref().filter(|s| !s.is_empty()) else {
        return out;
    };
    let Some(db_path) = engine_settings_file_path("opencode", ctx) else {
        return out;
    };
    let Some(conn) = crate::sqlite_ro::open_sqlite_readonly(Path::new(&db_path)) else {
        return out;
    };
    // Step 1: PRAGMA table_info(session_v2) — column name is index 1.
    let mut stmt = match conn.prepare("PRAGMA table_info(session_v2)") {
        Ok(s) => s,
        Err(_) => return out,
    };
    let cols: Vec<String> = match stmt.query_map([], |row| row.get::<_, String>(1)) {
        Ok(rows) => rows.filter_map(|r| r.ok()).collect(),
        Err(_) => return out,
    };
    drop(stmt);
    if !cols.iter().any(|c| c == "id") {
        return out;
    }
    let Some(model_col) = cols
        .iter()
        .find(|c| c.eq_ignore_ascii_case("model"))
        .or_else(|| cols.iter().find(|c| c.to_lowercase().contains("model")))
    else {
        return out;
    };
    let Some(model_ident) = sqlite_safe_ident(model_col) else {
        return out;
    };
    // Step 2: SELECT <model> ... WHERE id = ?1 LIMIT 1 (bound parameter).
    // rusqlite binds the session id as TEXT; SQLite column affinity
    // applies exactly as it does for the JS DatabaseSync binding.
    let sql = format!("SELECT {model_ident} AS m FROM session_v2 WHERE id = ?1 LIMIT 1");
    let raw: Option<Value> = match conn.query_row(&sql, [session_id], |row| {
        row.get::<_, rusqlite::types::Value>(0)
    }) {
        Ok(v) => Some(rusqlite_value_to_json(&v)),
        Err(_) => None,
    };
    let (model, effort) = parse_opencode_model_value(raw.as_ref());
    out.model = model;
    out.effort = effort;
    out
}

// ===== resolveResumeRuntimeConfig / panel entry =====

fn probe_error_result(engine: &str) -> ResumeRuntimeResult {
    ResumeRuntimeResult {
        ok: true,
        engine: engine.to_string(),
        model: None,
        effort: None,
        source: None,
        extra_args: Vec::new(),
        preserve_config_yml: false,
        omp_config_path: None,
        reason: Some("probe_error".to_string()),
    }
}

/// JS `resolveResumeRuntimeConfig(engine, opts)`.
pub fn resolve_resume_runtime_config(
    engine: &str,
    opts: &ResumeRuntimeProbe,
) -> ResumeRuntimeResult {
    let catalog = load_catalog(opts);
    if catalog.load_failed {
        return probe_error_result(engine);
    }
    let proc_root = proc_root_str(opts);
    let fg_pid_str_home = read_proc_env_var(opts.fg_pid, "HOME", &proc_root);
    let effective_home: String = if let Some(h) = fg_pid_str_home {
        h
    } else if let Some(home) = opts.home.as_ref() {
        let s = home.to_string_lossy();
        match trimmed_non_empty(&s) {
            Some(t) => expand_tilde(&t),
            None => homedir_js(),
        }
    } else {
        homedir_js()
    };
    let native_id: Option<String> = opts.session_id.clone();
    let mut resolved_jsonl: Option<String> = match opts.jsonl_path.as_ref() {
        Some(p) => {
            let s = p.to_string_lossy();
            trimmed_non_empty(&s).map(|t| expand_tilde(&t))
        }
        None => None,
    };
    let config_dir_str = probe_opt_str(&opts.config_dir);
    if resolved_jsonl.is_none() {
        if let Some(nid) = native_id.as_deref().filter(|s| !s.is_empty()) {
            let raw_tokens = raw_fg_tokens(opts);
            let measured = measure_session_storage_jsonl(
                &catalog,
                engine,
                Some(nid),
                SessionPids {
                    fg_pid: opts.fg_pid,
                    term_pid: opts.term_pid,
                },
                &raw_tokens,
                Some(&effective_home),
                &proc_root,
            );
            resolved_jsonl = measured.or_else(|| {
                resolve_session_transcript_path(
                    &catalog,
                    engine,
                    nid,
                    Some(&effective_home),
                    config_dir_str.as_deref(),
                )
            });
        }
    }
    let mut runtime_ctx = opts.clone();
    runtime_ctx.home = Some(PathBuf::from(effective_home.clone()));
    runtime_ctx.session_id = native_id.clone();
    runtime_ctx.jsonl_path = resolved_jsonl.map(PathBuf::from);
    runtime_ctx.read_settings = true;
    runtime_ctx.proc_root = Some(PathBuf::from(proc_root.clone()));

    let runtime = extract_session_runtime_config_with(&catalog, engine, &runtime_ctx);
    let extra_args =
        build_model_effort_args_with(&catalog, engine, runtime.model.as_deref(), runtime.effort.as_deref());
    let spec = catalog.spec(engine);
    let model_flag = spec.map(|s| spec_flag(s, "modelFlag")).unwrap_or_default();
    let has_model_arg = !model_flag.is_empty()
        && extra_args
            .iter()
            .any(|a| a == &model_flag || a.starts_with(&format!("{model_flag}=")));
    let preserve = catalog
        .rotate_spec(engine)
        .and_then(|r| r.get("preserveConfigYml"))
        == Some(&Value::Bool(true))
        && has_model_arg;
    let omp_config_path = if preserve {
        Some(resolve_omp_config_path_with_env(
            config_dir_str.as_deref(),
            Some(&effective_home),
            None,
            opts.env.as_ref(),
        ))
    } else {
        None
    };
    let reason = if !extra_args.is_empty() {
        None
    } else if catalog
        .rotate_spec(engine)
        .and_then(|r| r.get("supportsCliModelFlag"))
        == Some(&Value::Bool(false))
    {
        Some("supports_cli_model_flag_false".to_string())
    } else if runtime.model.is_none() {
        Some("runtime_model_not_found".to_string())
    } else {
        Some("model_args_empty".to_string())
    };
    ResumeRuntimeResult {
        ok: true,
        engine: engine.to_string(),
        model: runtime.model,
        effort: runtime.effort,
        source: None,
        extra_args,
        preserve_config_yml: preserve,
        omp_config_path,
        reason,
    }
}

/// Panel entry (Wave-2 direct replacement for the
/// `node scripts/engines.mjs --resume-runtime` call in agent-panel):
/// `session_id`/`cwd` are passed explicitly like the panel probe call,
/// the rest comes from `probe` (mirrors `PanelResumeRuntimeProbe`).
pub fn resolve_panel_resume_runtime(
    engine_id: &str,
    session_id: &str,
    cwd: &Path,
    probe: &ResumeRuntimeProbe,
) -> ResumeRuntimeResult {
    let mut opts = probe.clone();
    opts.session_id = Some(session_id.to_string());
    opts.cwd = Some(cwd.to_path_buf());
    resolve_resume_runtime_config(engine_id, &opts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn uniq_id(prefix: &str) -> String {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        format!("{prefix}-{}-{nanos}-{n}", std::process::id())
    }

    fn write_file(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, content).unwrap();
    }

    fn isolated_probe(home: &Path) -> ResumeRuntimeProbe {
        ResumeRuntimeProbe {
            home: Some(home.to_path_buf()),
            env: Some(BTreeMap::new()),
            ..Default::default()
        }
    }

    // ---------- pure function tests ----------

    #[test]
    fn validate_effort_matches_js_rules() {
        assert_eq!(
            validate_engine_effort("claude", Some(" High ")),
            Some("high".to_string())
        );
        assert_eq!(validate_engine_effort("claude", Some("turbo")), None);
        assert_eq!(validate_engine_effort("claude", Some("")), None);
        assert_eq!(validate_engine_effort("claude", None), None);
        // claude allows low..max only; codex also none/minimal/ultra
        assert_eq!(validate_engine_effort("claude", Some("none")), None);
        assert_eq!(
            validate_engine_effort("codex", Some("ULTRA")),
            Some("ultra".to_string())
        );
        // unknown engine / engine without rotate.allowedEfforts
        assert_eq!(validate_engine_effort("nope-engine", Some("high")), None);
        assert_eq!(validate_engine_effort("zcode", Some("high")), None);
        // exact-key lookup: wrong case engine is unknown (JS getEngineSpec)
        assert_eq!(validate_engine_effort("Claude", Some("high")), None);
    }

    #[test]
    fn build_model_effort_args_per_engine() {
        // claude: --model + --settings env/effortLevel JSON (exact order)
        assert_eq!(
            build_model_effort_args("claude", Some("claude-opus-4-6"), Some("high")),
            vec![
                "--model".to_string(),
                "claude-opus-4-6".to_string(),
                "--settings".to_string(),
                "{\"env\":{\"CLAUDE_CODE_EFFORT_LEVEL\":\"high\"},\"effortLevel\":\"high\"}"
                    .to_string()
            ]
        );
        // claude invalid effort dropped, model kept
        assert_eq!(
            build_model_effort_args("claude", Some("m"), Some("turbo")),
            vec!["--model".to_string(), "m".to_string()]
        );
        // codex: -c prefix= form split into two tokens
        assert_eq!(
            build_model_effort_args("codex", Some("gpt-x"), Some("low")),
            vec![
                "--model".to_string(),
                "gpt-x".to_string(),
                "-c".to_string(),
                "model_reasoning_effort=low".to_string()
            ]
        );
        // pi / omp: --model + --thinking
        assert_eq!(
            build_model_effort_args("pi", Some("prov/m"), Some("xhigh")),
            vec![
                "--model".to_string(),
                "prov/m".to_string(),
                "--thinking".to_string(),
                "xhigh".to_string()
            ]
        );
        assert_eq!(
            build_model_effort_args("omp", Some("prov/m"), Some("off")),
            vec![
                "--model".to_string(),
                "prov/m".to_string(),
                "--thinking".to_string(),
                "off".to_string()
            ]
        );
        // kimi: no effortFlag → effort never emitted as a flag
        assert_eq!(
            build_model_effort_args("kimi", Some("kimi-k2"), Some("high")),
            vec!["--model".to_string(), "kimi-k2".to_string()]
        );
        // opencode: supportsCliModelFlag=false → always empty
        assert!(build_model_effort_args("opencode", Some("prov/m"), Some("high")).is_empty());
        // unknown engine
        assert!(build_model_effort_args("nope", Some("m"), Some("high")).is_empty());
        // model with whitespace is rejected (no --model token)
        assert_eq!(
            build_model_effort_args("codex", Some("bad model"), Some("low")),
            vec!["-c".to_string(), "model_reasoning_effort=low".to_string()]
        );
    }

    #[test]
    fn build_agy_model_effort_args_display_and_slug() {
        // known slug + effort → --settings display name JSON
        assert_eq!(
            build_model_effort_args("agy", Some("gemini-4-neon"), Some("high")),
            vec![
                "--settings".to_string(),
                "{\"model\":\"Gemini 4 Neon (High)\"}".to_string()
            ]
        );
        // slug with effort suffix, no explicit effort
        assert_eq!(
            build_model_effort_args("agy", Some("gemini-4-neon-low"), None),
            vec![
                "--settings".to_string(),
                "{\"model\":\"Gemini 4 Neon (Low)\"}".to_string()
            ]
        );
        // display-name input with paren effort
        assert_eq!(
            build_model_effort_args("agy", Some("Claude Opus 4.6 (High)"), None),
            vec![
                "--settings".to_string(),
                "{\"model\":\"Claude Opus 4.6 (High)\"}".to_string()
            ]
        );
        // unmapped slug → --settings with raw slug
        assert_eq!(
            build_model_effort_args("agy", Some("unknown-model"), Some("high")),
            vec![
                "--settings".to_string(),
                "{\"model\":\"unknown-model\"}".to_string()
            ]
        );
        // unknown display name with spaces → rejected entirely
        assert!(build_model_effort_args("agy", Some("Mystery Model"), None).is_empty());
        assert!(build_model_effort_args("agy", Some("Mystery Model (High)"), None).is_empty()
            || build_model_effort_args("agy", Some("Mystery Model (High)"), None)
                == vec!["--model".to_string(), "mystery-model".to_string()]);
        // effort-only (no model) → nothing
        assert!(build_model_effort_args("agy", None, Some("high")).is_empty());
    }

    #[test]
    fn strip_model_effort_args_cases() {
        let v = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // codex: -c model_reasoning_effort stripped, other -c kept; -m and --model stripped
        assert_eq!(
            strip_model_effort_args(
                "codex",
                &v(&["codex", "-m", "gpt-old", "-c", "model_reasoning_effort=low", "-c", "other=keep", "--model=gpt-x", "resume", "id"])
            ),
            v(&["codex", "-c", "other=keep", "resume", "id"])
        );
        // codex --config long form also stripped
        assert_eq!(
            strip_model_effort_args(
                "codex",
                &v(&["codex", "--config", "model_reasoning_effort=high", "--config", "x=1"])
            ),
            v(&["codex", "--config", "x=1"])
        );
        // claude: --settings effortLevel stripped, other keys preserved in order
        assert_eq!(
            strip_model_effort_args(
                "claude",
                &v(&["claude", "--settings", "{\"z\":1,\"effortLevel\":\"high\",\"a\":2}", "--model", "m", "--effort", "low", "keep"])
            ),
            {
                
                v(&["claude", "--settings", "{\"z\":1,\"a\":2}", "keep"])
            }
        );
        // claude: env CLAUDE_CODE_EFFORT_LEVEL stripped; empty env block removed
        assert_eq!(
            strip_model_effort_args(
                "claude",
                &v(&["claude", "--settings={\"env\":{\"CLAUDE_CODE_EFFORT_LEVEL\":\"high\"}}", "x"])
            ),
            v(&["claude", "x"])
        );
        assert_eq!(
            strip_model_effort_args(
                "claude",
                &v(&["claude", "--settings", "{\"env\":{\"CLAUDE_CODE_EFFORT_LEVEL\":\"high\",\"K\":\"v\"},\"effortLevel\":\"low\"}"])
            ),
            v(&["claude", "--settings", "{\"env\":{\"K\":\"v\"}}"])
        );
        // agy: --settings model stripped, other keys kept; model-only → whole flag gone
        assert_eq!(
            strip_model_effort_args(
                "agy",
                &v(&["agy", "--settings", "{\"model\":\"Gemini 4 Neon (High)\",\"theme\":\"dark\"}", "--model", "x"])
            ),
            v(&["agy", "--settings", "{\"theme\":\"dark\"}"])
        );
        assert_eq!(
            strip_model_effort_args(
                "agy",
                &v(&["agy", "--settings", "{\"model\":\"Gemini 4 Neon (High)\"}", "keep"])
            ),
            v(&["agy", "keep"])
        );
        // agy --settings non-JSON (file path) untouched
        assert_eq!(
            strip_model_effort_args("agy", &v(&["agy", "--settings", "/tmp/s.json"])),
            v(&["agy", "--settings", "/tmp/s.json"])
        );
        // pi / omp flags
        assert_eq!(
            strip_model_effort_args("pi", &v(&["pi", "--model=prov/m", "--thinking", "low", "x"])),
            v(&["pi", "x"])
        );
        assert_eq!(
            strip_model_effort_args("omp", &v(&["omp", "--thinking=high", "--model", "prov/m"])),
            v(&["omp"])
        );
        // unknown engine: no flags => unchanged
        assert_eq!(
            strip_model_effort_args("nope", &v(&["nope", "--model", "m"])),
            v(&["nope", "--model", "m"])
        );
    }

    #[test]
    fn apply_resume_runtime_to_tokens_cases() {
        let v = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let empty = ResumeRuntimeResult::default();
        // empty extraArgs → base returned untouched (old model args kept!)
        assert_eq!(
            apply_resume_runtime_to_tokens("claude", &v(&["claude", "--model", "old"]), &empty),
            v(&["claude", "--model", "old"])
        );
        let runtime = ResumeRuntimeResult {
            extra_args: v(&["--model", "new", "-c", "model_reasoning_effort=low"]),
            ..Default::default()
        };
        assert_eq!(
            apply_resume_runtime_to_tokens(
                "codex",
                &v(&["codex", "--model", "old", "-c", "model_reasoning_effort=high"]),
                &runtime
            ),
            v(&["codex", "--model", "new", "-c", "model_reasoning_effort=low"])
        );
    }

    #[test]
    fn tokenize_argv_quotes_and_escapes() {
        assert_eq!(
            tokenize_argv("claude --model 'claude opus' --effort high"),
            vec!["claude", "--model", "claude opus", "--effort", "high"]
        );
        assert_eq!(
            tokenize_argv("agy --model \"Gemini 4 Neon\""),
            vec!["agy", "--model", "Gemini 4 Neon"]
        );
        assert_eq!(
            tokenize_argv("x a\\ b '中文 路径' \"引 号\""),
            vec!["x", "a b", "中文 路径", "引 号"]
        );
        assert!(tokenize_argv("   ").is_empty());
        assert_eq!(tokenize_argv("a '' b"), vec!["a", "", "b"]);
    }

    #[test]
    fn screen_extraction_cases() {
        let get = |e: &str, t: &str| extract_screen_model_effort(e, t);
        // generic labelled
        let r = get("claude", "model: claude-opus-4-6\neffort: high");
        assert_eq!(r.model.as_deref(), Some("claude-opus-4-6"));
        assert_eq!(r.effort.as_deref(), Some("high"));
        // ANSI + CR stripped
        let r = get("claude", "\u{1B}[31mmodel: GPT-5.6-Luna\u{1B}[0m\r\neffort：low");
        assert_eq!(r.model.as_deref(), Some("gpt-5.6-luna"));
        assert_eq!(r.effort.as_deref(), Some("low"));
        // last labelled wins
        let r = get("pi", "model: first-model\nthinking: low\nmodel: second-model\nthinking: high");
        assert_eq!(r.model.as_deref(), Some("second-model"));
        assert_eq!(r.effort.as_deref(), Some("high"));
        // claude banner
        let r = get("claude", "Opus 4.6 with high effort");
        assert_eq!(r.effort.as_deref(), Some("high"));
        assert_eq!(r.model, None);
        // codex status line
        let r = get("codex", "gpt-5.6-luna low · 100% left");
        assert_eq!(r.model.as_deref(), Some("gpt-5.6-luna"));
        assert_eq!(r.effort.as_deref(), Some("low"));
        // codex paren
        let r = get("codex", "GPT-5.6-Terra (medium)");
        assert_eq!(r.model.as_deref(), Some("gpt-5.6-terra"));
        assert_eq!(r.effort.as_deref(), Some("medium"));
        // agy footer status bar (bottom lines)
        let r = get(
            "agy",
            "some chat line\nanother line\n? for shortcuts                     auto · Gemini 4 Neon · high · 1 task(s) · /tasks\n",
        );
        assert_eq!(r.model.as_deref(), Some("gemini-4-neon"));
        assert_eq!(r.effort.as_deref(), Some("high"));
        // agy header banner with decoration
        let r = get("agy", "▀▀▀▀▀▀▀▀      Gemini 4 Hydrogen (Low)\nchat");
        assert_eq!(r.model.as_deref(), Some("gemini-4-hydrogen"));
        assert_eq!(r.effort.as_deref(), Some("low"));
        // agy unknown paren word in footer → no guess
        let r = get("agy", "chat\nauto · Gemini 4 Neon · turbo");
        assert_eq!(r.model, None);
        // no labelled facts in prose → nulls
        let r = get("claude", "I love claude-opus models and high effort thinking");
        assert_eq!(r.model, None);
        assert_eq!(r.effort, None);
    }

    #[test]
    fn normalize_screen_model_cases() {
        assert_eq!(
            normalize_screen_model_id(Some("GPT-5.6-Luna")),
            Some("gpt-5.6-luna".to_string())
        );
        assert_eq!(
            normalize_screen_model_id(Some("Claude Opus 4.6 (High)")),
            Some("claude-opus-4.6".to_string())
        );
        assert_eq!(
            normalize_screen_model_id(Some("  prov/model_x.1  ")),
            Some("prov/model_x.1".to_string())
        );
        assert_eq!(normalize_screen_model_id(Some("")), None);
        assert_eq!(normalize_screen_model_id(None), None);
        assert_eq!(
            normalize_model_compare_key("  GPT 5 Luna "),
            "gpt-5-luna".to_string()
        );
    }

    #[test]
    fn toml_and_omp_yaml_parsers() {
        let toml = "model = \"gpt-a\" # comment\nmodel_reasoning_effort = 'low'\n[profiles.x]\nmodel = \"bad\"\n";
        assert_eq!(
            parse_top_level_toml_scalar(toml, "model").as_deref(),
            Some("gpt-a")
        );
        assert_eq!(
            parse_top_level_toml_scalar(toml, "model_reasoning_effort").as_deref(),
            Some("low")
        );
        let yaml = "modelRoles:\n  default: prov/omp-model # hi\n  other: x\nmodelThinkingLevels:\n  prov/omp-model: high\n";
        let parsed = parse_omp_config_text(yaml);
        assert_eq!(parsed.default_model.as_deref(), Some("prov/omp-model"));
        assert_eq!(
            parsed.thinking_levels.get("prov/omp-model").map(String::as_str),
            Some("high")
        );
        // quoted omp keys
        let yaml2 = "modelThinkingLevels:\n  \"prov/q:model\": medium\n";
        let parsed2 = parse_omp_config_text(yaml2);
        assert_eq!(
            parsed2.thinking_levels.get("prov/q:model").map(String::as_str),
            Some("medium")
        );
    }

    #[test]
    fn omp_config_path_resolution() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("h");
        // dir agentDir → join config.yml
        let agent_dir = tmp.path().join("agent dir");
        assert_eq!(
            resolve_omp_config_path(Some(&agent_dir), Some(&home), None),
            js_join(&[&agent_dir.to_string_lossy(), "config.yml"])
        );
        // file agentDir (.yml) → itself
        let file = agent_dir.join("custom.yaml");
        assert_eq!(
            resolve_omp_config_path(Some(&file), Some(&home), None),
            file.to_string_lossy().into_owned()
        );
        // explicit configPath wins verbatim
        let direct = tmp.path().join("direct.yml");
        assert_eq!(
            resolve_omp_config_path(Some(&agent_dir), Some(&home), Some(&direct)),
            direct.to_string_lossy().into_owned()
        );
        // home fallback
        assert_eq!(
            resolve_omp_config_path(None, Some(&home), None),
            js_join(&[&home.to_string_lossy(), ".omp", "agent", "config.yml"])
        );
    }

    #[test]
    fn extract_session_legacy_fg_only_mode() {
        // Only fgArgv supplied (legacy): fg wins over transcript.
        let tmp = tempfile::tempdir().unwrap();
        let transcript = tmp.path().join("t.jsonl");
        write_file(
            &transcript,
            "{\"message\":{\"model\":\"transcript-model\",\"effort\":\"low\"}}\n",
        );
        let ctx = ResumeRuntimeProbe {
            fg_argv: vec!["claude".into(), "--model".into(), "fg-model".into(), "--effort".into(), "high".into()],
            jsonl_path: Some(transcript),
            ..Default::default()
        };
        let r = extract_session_runtime_config("claude", &ctx);
        assert_eq!(r.model.as_deref(), Some("fg-model"));
        assert_eq!(r.effort.as_deref(), Some("high"));
        // fgArgv as text tokenizes quotes
        let ctx2 = ResumeRuntimeProbe {
            fg_argv_text: Some("codex --model 'gpt spaced' -c model_reasoning_effort=low".into()),
            ..Default::default()
        };
        let r2 = extract_session_runtime_config("codex", &ctx2);
        assert_eq!(r2.model.as_deref(), Some("gpt spaced"));
        assert_eq!(r2.effort.as_deref(), Some("low"));
    }

    #[test]
    fn extract_session_explicit_and_screen_priority() {
        let tmp = tempfile::tempdir().unwrap();
        write_file(
            &tmp.path().join(".claude/settings.json"),
            "{\"model\":\"settings-model\",\"effortLevel\":\"low\"}",
        );
        let mut ctx = isolated_probe(tmp.path());
        ctx.screen_text = Some("model: screen-model\neffort: high".into());
        let r = extract_session_runtime_config("claude", &ctx);
        assert_eq!(r.model.as_deref(), Some("screen-model"));
        assert_eq!(r.effort.as_deref(), Some("high"));
        ctx.explicit_model = Some("explicit-model".into());
        ctx.explicit_effort = Some("max".into());
        let r = extract_session_runtime_config("claude", &ctx);
        assert_eq!(r.model.as_deref(), Some("explicit-model"));
        assert_eq!(r.effort.as_deref(), Some("max"));
    }

    #[test]
    fn unknown_engine_graceful_result() {
        let tmp = tempfile::tempdir().unwrap();
        let probe = isolated_probe(tmp.path());
        let r = resolve_panel_resume_runtime("nope-engine", "sid-1", tmp.path(), &probe);
        assert!(r.ok);
        assert_eq!(r.engine, "nope-engine");
        assert_eq!(r.model, None);
        assert_eq!(r.effort, None);
        assert!(r.extra_args.is_empty());
        assert!(!r.preserve_config_yml);
        assert_eq!(r.omp_config_path, None);
        assert_eq!(r.reason.as_deref(), Some("runtime_model_not_found"));
        // serialized form matches JS key set exactly (no `source`)
        let v = serde_json::to_value(&r).unwrap();
        let obj = v.as_object().unwrap();
        let keys: Vec<&String> = obj.keys().collect();
        assert_eq!(
            keys,
            vec!["effort", "engine", "extraArgs", "model", "ok", "ompConfigPath", "preserveConfigYml", "reason"]
        );
        // serialized field order matches JS JSON.stringify order
        let raw = serde_json::to_string(&r).unwrap();
        assert_eq!(
            raw,
            "{\"ok\":true,\"engine\":\"nope-engine\",\"model\":null,\"effort\":null,\"extraArgs\":[],\"preserveConfigYml\":false,\"ompConfigPath\":null,\"reason\":\"runtime_model_not_found\"}"
        );
    }

    // ---------- node parity harness ----------

    fn fnv1a(bytes: &[u8]) -> u64 {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for b in bytes {
            hash ^= *b as u64;
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash
    }

    type TreeSnapshot = BTreeMap<String, (u64, Option<(u64, u32)>, u64)>;

    fn snapshot_tree(root: &Path, exclude_shm: bool, exclude_wal: bool) -> TreeSnapshot {
        fn walk(
            dir: &Path,
            prefix: &str,
            out: &mut TreeSnapshot,
            exclude_shm: bool,
            exclude_wal: bool,
        ) {
            let Ok(rd) = std::fs::read_dir(dir) else { return };
            let mut entries: Vec<_> = rd.flatten().collect();
            entries.sort_by_key(|e| e.file_name());
            for entry in entries {
                let name = entry.file_name().to_string_lossy().into_owned();
                let rel = if prefix.is_empty() {
                    name.clone()
                } else {
                    format!("{prefix}/{name}")
                };
                let path = entry.path();
                let ft = entry.file_type().ok();
                if ft.map(|t| t.is_dir()).unwrap_or(false) {
                    walk(&path, &rel, out, exclude_shm, exclude_wal);
                } else if ft.map(|t| t.is_file()).unwrap_or(false) {
                    if (exclude_shm && name.ends_with(".db-shm"))
                        || (exclude_wal && name.ends_with(".db-wal"))
                    {
                        continue;
                    }
                    let meta = std::fs::metadata(&path).ok();
                    let len = meta.as_ref().map(|m| m.len()).unwrap_or(0);
                    let mtime = meta
                        .as_ref()
                        .and_then(|m| m.modified().ok())
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| (d.as_secs(), d.subsec_nanos()));
                    let hash = std::fs::read(&path).map(|b| fnv1a(&b)).unwrap_or(0);
                    out.insert(rel, (len, mtime, hash));
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(root, "", &mut out, exclude_shm, exclude_wal);
        out
    }

    struct ParityCase {
        name: &'static str,
        engine: &'static str,
        session_id: String,
        home: PathBuf,
        cwd: PathBuf,
        fg_argv: Vec<String>,
        fg_argv_text_json_string: Option<String>,
        screen_text: Option<String>,
        config_dir: Option<PathBuf>,
        extra_env: Vec<(String, String)>,
    }

    fn run_parity_case(case: &ParityCase, failures: &mut Vec<String>) -> bool {
        std::fs::create_dir_all(&case.cwd).ok();

        let mut env_map: BTreeMap<String, String> = BTreeMap::new();
        for (k, v) in &case.extra_env {
            env_map.insert(k.clone(), v.clone());
        }
        let mut probe = ResumeRuntimeProbe {
            home: Some(case.home.clone()),
            config_dir: case.config_dir.clone(),
            fg_argv: case.fg_argv.clone(),
            fg_argv_text: case.fg_argv_text_json_string.clone(),
            screen_text: case.screen_text.clone(),
            env: Some(env_map),
            ..Default::default()
        };
        let _ = &mut probe;

        // Rust run (strict zero side-effect on home tree, except the
        // sqlite `-shm` wal-index: a real SQLite read-only open of a WAL
        // database performs wal-index recovery there. The main db file
        // and `-wal` contents are still compared strictly.)
        let before_rust = snapshot_tree(&case.home, true, false);
        let rust_result = resolve_panel_resume_runtime(
            case.engine,
            &case.session_id,
            &case.cwd,
            &probe,
        );
        let after_rust = snapshot_tree(&case.home, true, false);
        if before_rust != after_rust {
            failures.push(format!(
                "[{}] Rust run mutated home tree (excl. sqlite -shm)\n before={before_rust:?}\n after={after_rust:?}",
                case.name
            ));
        }

        // Stage 192 (C1613): compare all 8 fields against captured golden fixture (zero `node` spawn).
        let rust_value = serde_json::to_value(&rust_result).unwrap();
        let home_str = case.home.to_string_lossy();
        let mut expected: Option<Value> = None;
        for line in include_str!("../tests/fixtures/resume_runtime_golden.jsonl").lines() {
            if line.trim().is_empty() { continue; }
            let row: Value = serde_json::from_str(line).expect("valid golden jsonl");
            if row.get("name").and_then(Value::as_str) == Some(case.name) {
                expected = row.get("expected").cloned();
                break;
            }
        }
        let Some(exp) = expected else {
            failures.push(format!("[{}] missing golden fixture entry", case.name));
            return true;
        };
        for key in ["ok", "engine", "model", "effort", "extraArgs", "preserveConfigYml", "ompConfigPath", "reason"] {
            let rv = rust_value.get(key).map(|v| {
                let s = serde_json::to_string(v).unwrap().replace(home_str.as_ref(), "<HOME>");
                serde_json::from_str::<Value>(&s).unwrap()
            });
            let ev = exp.get(key).cloned();
            if rv != ev {
                failures.push(format!(
                    "[{}] field {key} mismatch vs golden\n  rust={rv:?}\n  golden={ev:?}",
                    case.name
                ));
            }
        }
        true
    }

    fn create_opencode_db_with_python(
        db_path: &Path,
        create_sql: &str,
        insert_sql: &str,
        params: &[&str],
        wal: bool,
    ) -> bool {
        if let Some(parent) = db_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let script = if wal {
            "import sqlite3,sys,os\ncon=sqlite3.connect(sys.argv[1])\ncon.execute('PRAGMA journal_mode=WAL')\ncon.execute(sys.argv[2])\ncon.execute(sys.argv[3], sys.argv[4:])\ncon.commit()\nos._exit(0)\n"
        } else {
            "import sqlite3,sys\ncon=sqlite3.connect(sys.argv[1])\ncon.execute(sys.argv[2])\ncon.execute(sys.argv[3], sys.argv[4:])\ncon.commit()\ncon.close()\n"
        };
        let mut cmd = std::process::Command::new("python3");
        cmd.arg("-c")
            .arg(script)
            .arg(db_path)
            .arg(create_sql)
            .arg(insert_sql);
        for p in params {
            cmd.arg(p);
        }
        match cmd.output() {
            Ok(out) => out.status.success() && db_path.exists(),
            Err(_) => false,
        }
    }

    #[test]
    fn node_parity_all_engines() {
        let mut failures: Vec<String> = Vec::new();
        let mut ran = 0usize;
        let mut skipped = 0usize;
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("家 目录 空格");
        std::fs::create_dir_all(&base).unwrap();

        let mut cases: Vec<ParityCase> = Vec::new();
        fn push_case(
            cases: &mut Vec<ParityCase>,
            name: &'static str,
            engine: &'static str,
            session: String,
            home: PathBuf,
            fg: Vec<String>,
        ) {
            let cwd = home.join("工作 目录");
            cases.push(ParityCase {
                name,
                engine,
                session_id: session,
                home,
                cwd,
                fg_argv: fg,
                fg_argv_text_json_string: None,
                screen_text: None,
                config_dir: None,
                extra_env: Vec::new(),
            });
        }
        let home_of = |slug: &str| base.join(slug);
        let v = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();

        // ---- claude ----
        {
            let h = home_of("claude-nosession");
            push_case(&mut cases, "claude-no-session", "claude", uniq_id("claude-none"), h, vec![]);
        }
        {
            let h = home_of("claude-settings");
            write_file(
                &h.join(".claude/settings.json"),
                "{\"model\":\"claude-opus-4-6\",\"effortLevel\":\"high\"}",
            );
            push_case(&mut cases, "claude-settings", "claude", uniq_id("claude-set"), h, vec![]);
        }
        {
            let h = home_of("claude-transcript");
            let id = uniq_id("claude-tr");
            write_file(
                &h.join(".claude/settings.json"),
                "{\"model\":\"settings-model\",\"effortLevel\":\"high\"}",
            );
            write_file(
                &h.join(".claude/projects/proj")
                    .join(format!("{id}.jsonl")),
                "{\"message\":{\"model\":\"claude-old-1\",\"effort\":\"low\"}}\n{\"message\":{\"model\":\"claude-opus-4-6\"}}\n",
            );
            push_case(&mut cases, "claude-transcript-wins", "claude", id, h, vec![]);
        }
        {
            let h = home_of("claude-fg");
            push_case(&mut cases, 
                "claude-fg-only",
                "claude",
                uniq_id("claude-fg"),
                h,
                v(&["claude", "--model", "claude-haiku-4-5", "--effort", "medium"]),
            );
        }
        {
            let h = home_of("claude-screen");
            write_file(
                &h.join(".claude/settings.json"),
                "{\"model\":\"settings-model\",\"effortLevel\":\"low\"}",
            );
            let mut c = ParityCase {
                name: "claude-screen-wins",
                engine: "claude",
                session_id: uniq_id("claude-scr"),
                cwd: h.join("工作 目录"),
                home: h,
                fg_argv: vec![],
                fg_argv_text_json_string: None,
                screen_text: Some("model: claude-opus-4-8\neffort: xhigh\n".into()),
                config_dir: None,
                extra_env: Vec::new(),
            };
            cases.push(std::mem::replace(&mut c, ParityCase {
                name: "",
                engine: "",
                session_id: String::new(),
                home: PathBuf::new(),
                cwd: PathBuf::new(),
                fg_argv: vec![],
                fg_argv_text_json_string: None,
                screen_text: None,
                config_dir: None,
                extra_env: Vec::new(),
            }));
        }
        {
            let h = home_of("claude-space-model");
            push_case(&mut cases, 
                "claude-fg-space-model",
                "claude",
                uniq_id("claude-sp"),
                h,
                v(&["claude", "--model", "bad model", "--effort", "high"]),
            );
        }
        {
            let h = home_of("claude-fg-settings");
            push_case(&mut cases, 
                "claude-fg-settings-effort",
                "claude",
                uniq_id("claude-fgs"),
                h,
                v(&["claude", "--settings", "{\"effortLevel\":\"max\",\"env\":{\"CLAUDE_CODE_EFFORT_LEVEL\":\"low\",\"X\":\"1\"}}"]),
            );
        }
        {
            let h = home_of("claude-banner");
            cases.push(ParityCase {
                name: "claude-banner",
                engine: "claude",
                session_id: uniq_id("claude-ban"),
                cwd: h.join("工作 目录"),
                home: h,
                fg_argv: vec![],
                fg_argv_text_json_string: None,
                screen_text: Some("Opus 4.6 with high effort\n".into()),
                config_dir: None,
                extra_env: Vec::new(),
            });
        }
        {
            let h = home_of("claude-configdir");
            let cfg = h.join("配置 目录 claude");
            write_file(
                &cfg.join("settings.json"),
                "{\"model\":\"cfg-model\",\"effortLevel\":\"medium\"}",
            );
            write_file(
                &h.join(".claude/settings.json"),
                "{\"model\":\"default-model\",\"effortLevel\":\"low\"}",
            );
            cases.push(ParityCase {
                name: "claude-config-dir",
                engine: "claude",
                session_id: uniq_id("claude-cfg"),
                cwd: h.join("工作 目录"),
                home: h,
                fg_argv: vec![],
                fg_argv_text_json_string: None,
                screen_text: None,
                config_dir: Some(cfg),
                extra_env: Vec::new(),
            });
        }
        // codex
        {
            let h = home_of("codex-nosession");
            push_case(&mut cases, "codex-no-session", "codex", uniq_id("codex-none"), h, vec![]);
        }
        {
            let h = home_of("codex-settings");
            write_file(
                &h.join(".codex/config.toml"),
                "# 注释\nmodel = \"gpt-5.6-luna\"\nmodel_reasoning_effort = \"medium\"\n[profiles.x]\nmodel = \"bad-model\"\n",
            );
            push_case(&mut cases, "codex-settings-toml", "codex", uniq_id("codex-set"), h, vec![]);
        }
        {
            let h = home_of("codex-transcript");
            let id = uniq_id("codex-tr");
            write_file(
                &h.join(".codex/config.toml"),
                "model = \"settings-model\"\nmodel_reasoning_effort = \"low\"\n",
            );
            write_file(
                &h.join(".codex/sessions/2026/01/01")
                    .join(format!("rollout-2026-{id}.jsonl")),
                "{\"payload\":{\"model\":\"gpt-old\",\"effort\":\"low\"}}\n{\"payload\":{\"model\":\"gpt-5.6-terra\",\"collaboration_mode\":{\"settings\":{\"model\":\"gpt-collab\",\"reasoning_effort\":\"high\"}}}}\n",
            );
            push_case(&mut cases, "codex-transcript-wins", "codex", id, h, vec![]);
        }
        {
            let h = home_of("codex-fg");
            push_case(&mut cases, 
                "codex-fg-args",
                "codex",
                uniq_id("codex-fg"),
                h,
                v(&["codex", "--model", "gpt-5.6-sol", "-c", "model_reasoning_effort=low", "-c", "other_key=keep"]),
            );
        }
        {
            let h = home_of("codex-screen-status");
            cases.push(ParityCase {
                name: "codex-screen-status",
                engine: "codex",
                session_id: uniq_id("codex-scr"),
                cwd: h.join("工作 目录"),
                home: h,
                fg_argv: vec![],
                fg_argv_text_json_string: None,
                screen_text: Some("gpt-5.6-luna low · 100% left\n".into()),
                config_dir: None,
                extra_env: Vec::new(),
            });
        }
        {
            let h = home_of("codex-screen-labelled");
            cases.push(ParityCase {
                name: "codex-screen-labelled",
                engine: "codex",
                session_id: uniq_id("codex-scr2"),
                cwd: h.join("工作 目录"),
                home: h,
                fg_argv: vec![],
                fg_argv_text_json_string: None,
                screen_text: Some("model: GPT-5.6-Luna\nreasoning effort: High\n".into()),
                config_dir: None,
                extra_env: Vec::new(),
            });
        }
        {
            let h = home_of("codex-configdir");
            let cfg = h.join("配置 codex");
            write_file(&cfg.join("config.toml"), "model = \"cfg-gpt\"\nmodel_reasoning_effort = \"xhigh\"\n");
            cases.push(ParityCase {
                name: "codex-config-dir",
                engine: "codex",
                session_id: uniq_id("codex-cfg"),
                cwd: h.join("工作 目录"),
                home: h,
                fg_argv: vec![],
                fg_argv_text_json_string: None,
                screen_text: None,
                config_dir: Some(cfg),
                extra_env: Vec::new(),
            });
        }
        // agy
        {
            let h = home_of("agy-nosession");
            push_case(&mut cases, "agy-no-session", "agy", uniq_id("agy-none"), h, vec![]);
        }
        {
            let h = home_of("agy-settings");
            write_file(
                &h.join(".gemini/antigravity-cli/settings.json"),
                "{\"model\":\"Gemini 4 Neon (High)\"}",
            );
            push_case(&mut cases, "agy-settings-display", "agy", uniq_id("agy-set"), h, vec![]);
        }
        {
            let h = home_of("agy-effortbybase");
            write_file(
                &h.join(".gemini/antigravity-cli/settings.json"),
                "{\"model\":\"Gemini 4 Pro\",\"effortByBase\":{\"gemini-4-pro\":\"medium\"}}",
            );
            push_case(&mut cases, "agy-settings-effortbybase", "agy", uniq_id("agy-bb"), h, vec![]);
        }
        {
            let h = home_of("agy-fg-settings");
            push_case(&mut cases, 
                "agy-fg-settings-json",
                "agy",
                uniq_id("agy-fgs"),
                h,
                v(&["agy", "--settings", "{\"model\":\"Claude Opus 4.6 (High)\"}"]),
            );
        }
        {
            let h = home_of("agy-transcript");
            let id = uniq_id("agy-tr");
            write_file(
                &h.join(".gemini/antigravity-cli/settings.json"),
                "{\"model\":\"Gemini 4 Flash (Max)\"}",
            );
            write_file(
                &h.join(".gemini/antigravity-cli/brain")
                    .join(&id)
                    .join(".system_generated/logs/transcript_full.jsonl"),
                "{\"model\":\"Gemini 4 Hydrogen (Low)\"}\n",
            );
            write_file(
                &h.join(".gemini/antigravity-cli/conversations")
                    .join(format!("{id}.db")),
                "",
            );
            push_case(&mut cases, "agy-transcript-wins", "agy", id, h, vec![]);
        }
        {
            let h = home_of("agy-screen-footer");
            cases.push(ParityCase {
                name: "agy-screen-footer",
                engine: "agy",
                session_id: uniq_id("agy-scr"),
                cwd: h.join("工作 目录"),
                home: h,
                fg_argv: vec![],
                fg_argv_text_json_string: None,
                screen_text: Some("chat line one\nchat line two\n? for shortcuts                     auto · Gemini 4 Neon · high · 1 task(s) · /tasks\n".into()),
                config_dir: None,
                extra_env: Vec::new(),
            });
        }
        {
            let h = home_of("agy-screen-header");
            cases.push(ParityCase {
                name: "agy-screen-header",
                engine: "agy",
                session_id: uniq_id("agy-scr2"),
                cwd: h.join("工作 目录"),
                home: h,
                fg_argv: vec![],
                fg_argv_text_json_string: None,
                screen_text: Some("▀▀▀▀▀▀▀▀      Gemini 4 Flash (Max)\nchat text\n".into()),
                config_dir: None,
                extra_env: Vec::new(),
            });
        }
        {
            let h = home_of("agy-unknown-display");
            write_file(
                &h.join(".gemini/antigravity-cli/settings.json"),
                "{\"model\":\"Mystery Model (High)\"}",
            );
            push_case(&mut cases, "agy-settings-unknown-display", "agy", uniq_id("agy-unk"), h, vec![]);
        }
        {
            let h = home_of("agy-fg-model-space");
            push_case(&mut cases, 
                "agy-fg-model-space-token",
                "agy",
                uniq_id("agy-fgm"),
                h,
                v(&["agy", "--model", "Gemini 4 Neon"]),
            );
        }
        // pi
        {
            let h = home_of("pi-nosession");
            push_case(&mut cases, "pi-no-session", "pi", uniq_id("pi-none"), h, vec![]);
        }
        {
            let h = home_of("pi-settings");
            write_file(
                &h.join(".pi/agent/settings.json"),
                "{\"defaultProvider\":\"anthropic\",\"defaultModel\":\"claude-sonnet-4\",\"defaultThinkingLevel\":\"medium\"}",
            );
            push_case(&mut cases, "pi-settings", "pi", uniq_id("pi-set"), h, vec![]);
        }
        {
            let h = home_of("pi-permodel");
            write_file(
                &h.join(".pi/agent/settings.json"),
                "{\"defaultProvider\":\"prov\",\"defaultModel\":\"m1\",\"defaultThinkingLevel\":\"low\",\"modelThinkingLevels\":{\"prov/m1\":\"high\"}}",
            );
            push_case(&mut cases, "pi-settings-permodel", "pi", uniq_id("pi-pm"), h, vec![]);
        }
        {
            let h = home_of("pi-transcript");
            let id = uniq_id("pi-tr");
            write_file(
                &h.join(".pi/agent/settings.json"),
                "{\"defaultProvider\":\"prov\",\"defaultModel\":\"settings-m\",\"defaultThinkingLevel\":\"low\"}",
            );
            write_file(
                &h.join(".pi/agent/sessions/slugdir")
                    .join(format!("2026_{id}.jsonl")),
                "{\"model\":\"prov/transcript-model\",\"thinkingLevel\":\"high\"}\n",
            );
            push_case(&mut cases, "pi-transcript-wins", "pi", id, h, vec![]);
        }
        {
            let h = home_of("pi-fg");
            push_case(&mut cases, 
                "pi-fg-args",
                "pi",
                uniq_id("pi-fg"),
                h,
                v(&["pi", "--model", "prov/m2", "--thinking", "low"]),
            );
        }
        {
            let h = home_of("pi-configdir");
            let cfg = h.join("配置 pi");
            write_file(
                &cfg.join("settings.json"),
                "{\"defaultProvider\":\"cfgprov\",\"defaultModel\":\"cfg-m\",\"defaultThinkingLevel\":\"xhigh\"}",
            );
            cases.push(ParityCase {
                name: "pi-config-dir",
                engine: "pi",
                session_id: uniq_id("pi-cfg"),
                cwd: h.join("工作 目录"),
                home: h,
                fg_argv: vec![],
                fg_argv_text_json_string: None,
                screen_text: None,
                config_dir: Some(cfg),
                extra_env: Vec::new(),
            });
        }
        // omp
        {
            let h = home_of("omp-nosession");
            push_case(&mut cases, "omp-no-session", "omp", uniq_id("omp-none"), h, vec![]);
        }
        {
            let h = home_of("omp-config-home");
            write_file(
                &h.join(".omp/agent/config.yml"),
                "modelRoles:\n  default: prov/omp-model\nmodelThinkingLevels:\n  prov/omp-model: high\n",
            );
            push_case(&mut cases, "omp-config-home-preserve", "omp", uniq_id("omp-home"), h, vec![]);
        }
        {
            let h = home_of("omp-config-file");
            let cfg_file = h.join("omp 配置/custom.yml");
            write_file(
                &cfg_file,
                "modelRoles:\n  default: \"prov/omp2:max\"\n",
            );
            write_file(
                &h.join("omp 配置/settings.json"),
                "{\"defaultThinkingLevel\":\"low\"}",
            );
            cases.push(ParityCase {
                name: "omp-config-dir-file",
                engine: "omp",
                session_id: uniq_id("omp-file"),
                cwd: h.join("工作 目录"),
                home: h,
                fg_argv: vec![],
                fg_argv_text_json_string: None,
                screen_text: None,
                config_dir: Some(cfg_file),
                extra_env: Vec::new(),
            });
        }
        {
            let h = home_of("omp-config-dir");
            let cfg = h.join("omp 配置 dir");
            write_file(
                &cfg.join("config.yml"),
                "modelRoles:\n  default: prov/m3\n",
            );
            write_file(
                &cfg.join("settings.json"),
                "{\"defaultThinkingLevel\":\"medium\"}",
            );
            cases.push(ParityCase {
                name: "omp-config-dir-settings-fallback",
                engine: "omp",
                session_id: uniq_id("omp-cfg"),
                cwd: h.join("工作 目录"),
                home: h,
                fg_argv: vec![],
                fg_argv_text_json_string: None,
                screen_text: None,
                config_dir: Some(cfg),
                extra_env: Vec::new(),
            });
        }
        {
            let h = home_of("omp-transcript");
            let id = uniq_id("omp-tr");
            write_file(
                &h.join(".omp/agent/config.yml"),
                "modelRoles:\n  default: prov/settings-m\n",
            );
            write_file(
                &h.join(".omp/agent/sessions/slug")
                    .join(format!("f_{id}.jsonl")),
                "{\"model\":\"prov/trans-model\",\"thinkingLevel\":\"low\"}\n",
            );
            push_case(&mut cases, "omp-transcript-wins", "omp", id, h, vec![]);
        }
        {
            let h = home_of("omp-fg");
            push_case(&mut cases, 
                "omp-fg-preserve",
                "omp",
                uniq_id("omp-fg"),
                h,
                v(&["omp", "--model", "prov/fg-model", "--thinking", "xhigh"]),
            );
        }
        // kimi
        {
            let h = home_of("kimi-nosession");
            push_case(&mut cases, "kimi-no-session", "kimi", uniq_id("kimi-none"), h, vec![]);
        }
        {
            let h = home_of("kimi-settings");
            write_file(
                &h.join(".kimi-code/config.toml"),
                "default_model = \"kimi-k2-turbo\"\neffort = \"high\"\n",
            );
            push_case(&mut cases, "kimi-settings", "kimi", uniq_id("kimi-set"), h, vec![]);
        }
        {
            let h = home_of("kimi-badeffort");
            write_file(
                &h.join(".kimi-code/config.toml"),
                "default_model = \"kimi-k2\"\neffort = \"turbo\"\n",
            );
            push_case(&mut cases, "kimi-settings-invalid-effort", "kimi", uniq_id("kimi-bad"), h, vec![]);
        }
        {
            let h = home_of("kimi-transcript");
            let id = uniq_id("kimi-tr");
            write_file(
                &h.join(".kimi-code/config.toml"),
                "default_model = \"settings-model\"\n",
            );
            write_file(
                &h.join(".kimi-code/sessions/wd_hash")
                    .join(format!("session_{id}"))
                    .join("agents/main/wire.jsonl"),
                "{\"model\":\"kimi-wire-model\",\"effort\":\"medium\"}\n",
            );
            push_case(&mut cases, "kimi-transcript-wins", "kimi", id, h, vec![]);
        }
        {
            let h = home_of("kimi-fg");
            push_case(&mut cases, 
                "kimi-fg-args",
                "kimi",
                uniq_id("kimi-fg"),
                h,
                v(&["kimi", "--model", "kimi-fg-model"]),
            );
        }
        // fg argv as JSON string (tokenize path)
        {
            let h = home_of("claude-fg-text");
            cases.push(ParityCase {
                name: "claude-fg-text-tokenize",
                engine: "claude",
                session_id: uniq_id("claude-txt"),
                cwd: h.join("工作 目录"),
                home: h,
                fg_argv: vec![],
                fg_argv_text_json_string: Some(
                    "claude --model 'claude opus x' --effort high".into(),
                ),
                screen_text: None,
                config_dir: None,
                extra_env: Vec::new(),
            });
        }
        // opencode (non-db)
        {
            let h = home_of("opencode-nosession");
            push_case(&mut cases, "opencode-no-session", "opencode", uniq_id("oc-none"), h, vec![]);
        }
        {
            let h = home_of("opencode-config-string");
            write_file(
                &h.join(".config/opencode/opencode.json"),
                "{\"model\":\"prov/cfg-model\"}",
            );
            push_case(&mut cases, "opencode-config-string", "opencode", uniq_id("oc-cfg"), h, vec![]);
        }
        {
            let h = home_of("opencode-config-object");
            write_file(
                &h.join(".config/opencode/opencode.json"),
                "{\"model\":{\"providerID\":\"anthropic\",\"id\":\"claude-sonnet-4\",\"variant\":\"high\"}}",
            );
            push_case(&mut cases, "opencode-config-object", "opencode", uniq_id("oc-obj"), h, vec![]);
        }
        // opencode db cases (python-created fixtures; skipped if python3 missing)
        {
            let h = home_of("opencode-db");
            let id = uniq_id("oc-db");
            let db = h.join(".local/share/opencode/opencode.db");
            write_file(
                &h.join(".config/opencode/opencode.json"),
                "{\"model\":{\"providerID\":\"cfgprov\",\"id\":\"cfg-model\",\"variant\":\"high\"}}",
            );
            if create_opencode_db_with_python(
                &db,
                "CREATE TABLE session_v2 (id TEXT PRIMARY KEY, model TEXT)",
                "INSERT INTO session_v2 VALUES (?, ?)",
                &[&id, "dbprov/db-model"],
                false,
            ) {
                push_case(&mut cases, "opencode-db-wins-model", "opencode", id.clone(), h.clone(), vec![]);
            } else {
                eprintln!("opencode-db fixture skipped (python3/sqlite unavailable)");
            }
        }
        {
            let h = home_of("opencode-db-modelid");
            let id = uniq_id("oc-dbid");
            let db = h.join(".local/share/opencode/opencode.db");
            if create_opencode_db_with_python(
                &db,
                "CREATE TABLE session_v2 (id TEXT, model_id TEXT)",
                "INSERT INTO session_v2 VALUES (?, ?)",
                &[&id, "prov2/col-model#low"],
                false,
            ) {
                push_case(&mut cases, "opencode-db-model-id-column", "opencode", id, h, vec![]);
            }
        }
        {
            let h = home_of("opencode-db-wal");
            let id = uniq_id("oc-wal");
            let db = h.join(".local/share/opencode/opencode.db");
            write_file(
                &h.join(".config/opencode/opencode.json"),
                "{\"model\":\"cfgprov/cfg-wal-model\"}",
            );
            if create_opencode_db_with_python(
                &db,
                "CREATE TABLE session_v2 (id TEXT PRIMARY KEY, model TEXT)",
                "INSERT INTO session_v2 VALUES (?, ?)",
                &[&id, "walprov/wal-model"],
                true,
            ) {
                push_case(&mut cases, "opencode-db-wal-overlay", "opencode", id, h, vec![]);
            }
        }
        {
            // XDG_DATA_HOME isolation: db lives under xdg dir, not home
            let h = home_of("opencode-xdg");
            let xdg = h.parent().unwrap().join("opencode-xdg-data");
            let id = uniq_id("oc-xdg");
            let db = xdg.join("opencode/opencode.db");
            if create_opencode_db_with_python(
                &db,
                "CREATE TABLE session_v2 (id TEXT PRIMARY KEY, model TEXT)",
                "INSERT INTO session_v2 VALUES (?, ?)",
                &[&id, "xdgprov/xdg-model"],
                false,
            ) {
                cases.push(ParityCase {
                    name: "opencode-xdg-data-home",
                    engine: "opencode",
                    session_id: id,
                    cwd: h.join("工作 目录"),
                    home: h,
                    fg_argv: vec![],
                    fg_argv_text_json_string: None,
                    screen_text: None,
                    config_dir: None,
                    extra_env: vec![(
                        "XDG_DATA_HOME".to_string(),
                        xdg.to_string_lossy().into_owned(),
                    )],
                });
            }
        }
        // ---- extra edge parity cases ----
        {
            // pi first-line session id (filename does not contain the id)
            let h = home_of("pi-firstline");
            let id = uniq_id("pi-first");
            write_file(
                &h.join(".pi/agent/sessions/slugdir/randomname.jsonl"),
                &format!("{{\"type\":\"session\",\"id\":\"{id}\"}}\n{{\"model\":\"prov/firstline-model\",\"thinkingLevel\":\"medium\"}}\n"),
            );
            push_case(&mut cases, "pi-transcript-firstline-id", "pi", id, h, vec![]);
        }
        {
            // claude modelSettings keyed by raw (untrimmed) model string
            let h = home_of("claude-modelsettings-rawkey");
            write_file(
                &h.join(".claude/settings.json"),
                "{\"model\":\" claude-x \",\"effortLevel\":\"low\",\"modelSettings\":{\" claude-x \":{\"effortLevel\":\"max\"}}}",
            );
            push_case(&mut cases, "claude-modelsettings-raw-key", "claude", uniq_id("claude-msr"), h, vec![]);
        }
        {
            // agy footer with uppercase TASK(S): JS footerRe is case-sensitive → no footer hit
            let h = home_of("agy-footer-upper");
            cases.push(ParityCase {
                name: "agy-screen-footer-uppercase-task",
                engine: "agy",
                session_id: uniq_id("agy-fup"),
                cwd: h.join("工作 目录"),
                home: h,
                fg_argv: vec![],
                fg_argv_text_json_string: None,
                screen_text: Some("chat\nauto · Gemini 4 Neon · high · 1 TASK(S)\n".into()),
                config_dir: None,
                extra_env: Vec::new(),
            });
        }
        {
            // agy settings slug with effort suffix
            let h = home_of("agy-slug-suffix");
            write_file(
                &h.join(".gemini/antigravity-cli/settings.json"),
                "{\"model\":\"gemini-4-neon-high\"}",
            );
            push_case(&mut cases, "agy-settings-slug-suffix", "agy", uniq_id("agy-slug"), h, vec![]);
        }
        {
            // codex transcript with non-object payload (effort falls back to top level)
            let h = home_of("codex-transcript-payloadstr");
            let id = uniq_id("codex-pt");
            write_file(
                &h.join(".codex/sessions/s").join(format!("rollout-{id}.jsonl")),
                "{\"payload\":\"str\",\"model\":\"top-model\",\"effort\":\"low\"}\n",
            );
            push_case(&mut cases, "codex-transcript-payload-string", "codex", id, h, vec![]);
        }
        {
            // opencode db model stored as JSON object text
            let h = home_of("opencode-db-jsonmodel");
            let id = uniq_id("oc-json");
            let db = h.join(".local/share/opencode/opencode.db");
            if create_opencode_db_with_python(
                &db,
                "CREATE TABLE session_v2 (id TEXT PRIMARY KEY, model TEXT)",
                "INSERT INTO session_v2 VALUES (?, ?)",
                &[&id, "{\"providerID\":\"dbp\",\"id\":\"dbm\",\"variant\":\"low\"}"],
                false,
            ) {
                push_case(&mut cases, "opencode-db-json-model-text", "opencode", id, h, vec![]);
            }
        }
        {
            // opencode db overflow payload (long model text spanning overflow pages)
            let h = home_of("opencode-db-overflow");
            let id = uniq_id("oc-ovf");
            let db = h.join(".local/share/opencode/opencode.db");
            let long_model = format!("prov/{}", "x".repeat(6000));
            if create_opencode_db_with_python(
                &db,
                "CREATE TABLE session_v2 (id TEXT PRIMARY KEY, model TEXT)",
                "INSERT INTO session_v2 VALUES (?, ?)",
                &[&id, &long_model],
                false,
            ) {
                push_case(&mut cases, "opencode-db-overflow-payload", "opencode", id, h, vec![]);
            }
        }
        {
            // opencode db many rows (interior btree pages)
            let h = home_of("opencode-db-manyrows");
            let id = uniq_id("oc-many");
            let db = h.join(".local/share/opencode/opencode.db");
            if let Some(parent) = db.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let script = "import sqlite3,sys\ncon=sqlite3.connect(sys.argv[1])\ncon.execute('CREATE TABLE session_v2 (id TEXT PRIMARY KEY, model TEXT)')\nrows=[(f'sess-{i}', f'prov/m{i}') for i in range(400)]\nrows.append((sys.argv[2], 'prov/target-model'))\ncon.executemany('INSERT INTO session_v2 VALUES (?,?)', rows)\ncon.commit()\ncon.close()\n";
            let created = std::process::Command::new("python3")
                .arg("-c")
                .arg(script)
                .arg(&db)
                .arg(&id)
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
            if created {
                push_case(&mut cases, "opencode-db-many-rows-interior", "opencode", id, h, vec![]);
            }
        }
        // unknown / unsupported
        {
            let h = home_of("unknown-engine");
            push_case(&mut cases, 
                "unknown-engine",
                "nope-engine",
                uniq_id("nope"),
                h,
                v(&["nope", "--model", "x"]),
            );
        }
        {
            let h = home_of("zcode-case");
            push_case(&mut cases, 
                "zcode-known-no-flags",
                "zcode",
                uniq_id("zcode"),
                h,
                v(&["zcode", "--model", "x"]),
            );
        }

        for case in &cases {
            std::fs::create_dir_all(&case.home).ok();
            if run_parity_case(case, &mut failures) {
                ran += 1;
            } else {
                skipped += 1;
            }
        }
        eprintln!(
            "node parity: {ran} cases ran, {skipped} skipped, {} failures",
            failures.len()
        );
        for f in &failures {
            eprintln!("---\n{f}");
        }
        assert!(
            failures.is_empty(),
            "{} parity failures (see stderr above)",
            failures.len()
        );
        assert!(ran >= 40, "expected at least 40 parity cases to run, ran {ran}");
    }

    fn vm_rss_kib() -> i64 {
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                return rest
                    .split_whitespace()
                    .next()
                    .and_then(|n| n.parse::<i64>().ok())
                    .expect("VmRSS value should parse as KiB");
            }
        }
        panic!("VmRSS not found in /proc/self/status");
    }

    /// C1399: a >200 MiB database must not be slurped into memory when
    /// reading one `session_v2` row. The old self-written reader loaded
    /// the whole file; rusqlite pages on demand, so the measured VmRSS
    /// increment around `opencode_session_runtime` stays well under
    /// 20 MiB. A warm-up read runs first so one-off sqlite/malloc
    /// arena growth is not attributed to the measured read.
    #[test]
    fn opencode_db_large_table_memory_increment_under_20mb() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("opencode.db");
        let big_bytes: usize = 210 * 1024 * 1024;
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE session_v2 (id TEXT PRIMARY KEY, model TEXT);\
                 CREATE TABLE big_payload (id INTEGER PRIMARY KEY, payload BLOB);",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session_v2 VALUES (?1, ?2)",
                ["big-target", "bigprov/big-model"],
            )
            .unwrap();
            // zeroblob() generates the payload inside SQLite; no huge
            // Rust-side allocation is needed to build the fixture.
            conn.execute(
                "INSERT INTO big_payload VALUES (1, zeroblob(?1))",
                [big_bytes as i64],
            )
            .unwrap();
        }
        let file_len = std::fs::metadata(&db_path).unwrap().len();
        assert!(
            file_len > 200 * 1024 * 1024,
            "fixture db should exceed 200 MiB, got {file_len} bytes"
        );

        let ctx = ResumeRuntimeProbe {
            session_id: Some("big-target".to_string()),
            opencode_db_path: Some(db_path.clone()),
            env: Some(BTreeMap::new()),
            ..Default::default()
        };

        // Warm-up (also asserts correctness), then measure a second read.
        let warm = opencode_session_runtime(&ctx);
        assert_eq!(warm.model.as_deref(), Some("bigprov/big-model"));

        let before_kib = vm_rss_kib();
        let got = opencode_session_runtime(&ctx);
        let after_kib = vm_rss_kib();
        assert_eq!(got.model.as_deref(), Some("bigprov/big-model"));

        let delta_kib = after_kib - before_kib;
        eprintln!(
            "large-db VmRSS: before={before_kib} KiB after={after_kib} KiB delta={delta_kib} KiB (db={file_len} bytes)"
        );
        assert!(
            delta_kib < 20 * 1024,
            "VmRSS increment {delta_kib} KiB must stay under 20 MiB for a {file_len}-byte db"
        );
        // tmp dropped here: the >200 MiB fixture is deleted with it.
    }

    #[test]
    fn i558_agy_statuslines_priority_orchestrator_and_effort_bug() {
        for &(line, exp_m, exp_e) in &[
            ("auto · Orchestrator · Gemini Neon · medium · 1 task(s) · /tasks", Some("gemini-pro-orchestrator-neon"), None),
            ("auto · Orchestrator · Gemini Neon · medium · 1 subagent · /agents · 1 task(s) · /tasks", Some("gemini-pro-orchestrator-neon"), None),
            ("auto · Orchestrator · Gemini Helium · high · 1 task(s) · /tasks", None, None),
            ("auto · Orchestrator · Gemini Carbon · high", Some("gemini-pro-orchestrator"), None),
            ("auto · Gemini Neon · high · 2 subagents · /agents · 1 task(s) · /tasks", Some("gemini-4-neon"), Some("high")),
            ("auto · Gemini Helium · medium · 1 task(s) · /tasks", Some("gemini-helium"), Some("medium")),
            ("? for shortcuts                                         Orchestrator (Neon)", Some("gemini-pro-orchestrator-neon"), None),
        ] { let g = extract_screen_model_effort("agy", &format!("body effort: high\n{line}")); assert_eq!((g.model.as_deref(), g.effort.as_deref()), (exp_m, exp_e), "line={line}"); }
        assert_eq!(build_model_effort_args("agy", Some("gemini-pro-orchestrator-neon"), Some("high")), vec!["--settings", "{\"model\":\"Orchestrator (Neon)\"}"]);
        assert_eq!(build_model_effort_args("agy", Some("Orchestrator (Neon)"), Some("medium")), vec!["--settings", "{\"model\":\"Orchestrator (Neon)\"}"]);
        assert_eq!(build_model_effort_args("agy", Some("gemini-helium"), Some("medium")), vec!["--settings", "{\"model\":\"Gemini Helium (Medium)\"}"]);
        let tmp = tempfile::tempdir().unwrap();
        let (root, home, sid) = (tmp.path().join("proj"), tmp.path().join("home"), "sid-orch-1");
        let tr = home.join(".gemini/antigravity-cli/brain").join(sid).join(".system_generated/logs/transcript_full.jsonl");
        write_file(&tr, "{\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-helium-medium\",\"thinking\":\"Visual diagnostics prose.\"}\n");
        write_file(&home.join(".gemini/antigravity-cli/settings.json"), "{\"model\":\"Gemini Helium (High)\"}");
        let probe = |scr: Option<&str>, fg: Vec<&str>| ResumeRuntimeProbe { home: Some(home.clone()), cwd: Some(root.clone()), session_id: Some(sid.into()), jsonl_path: Some(tr.clone()), screen_text: scr.map(str::to_string), fg_argv: fg.into_iter().map(str::to_string).collect(), read_settings: true, env: Some(BTreeMap::new()), ..Default::default() };
        let r_eff = resolve_resume_runtime_config("agy", &probe(None, vec![]));
        assert_eq!((r_eff.model.as_deref(), r_eff.effort.as_deref()), (Some("gemini-helium"), Some("medium")));
        let r_unm = resolve_resume_runtime_config("agy", &probe(Some("auto · Orchestrator · Gemini Helium · high · 1 task(s) · /tasks"), vec!["agy", "--model", "gemini-helium"]));
        assert_eq!((r_unm.model, r_unm.reason.as_deref()), (None, Some("runtime_model_not_found")));
        let r_fg = resolve_resume_runtime_config("agy", &probe(None, vec!["agy", "--model", "gemini-pro-orchestrator-neon"]));
        assert_eq!((r_fg.model.as_deref(), r_fg.effort.as_deref(), r_fg.extra_args.as_slice()), (Some("gemini-helium"), Some("medium"), &["--settings".to_string(), "{\"model\":\"Gemini Helium (Medium)\"}".to_string()][..]));
        write_file(&root.join("work/runtime/seat-runtime.json"), &format!("{{\"members\":{{\"sup\":{{\"nativeId\":\"{sid}\",\"screenModel\":\"gemini-pro-orchestrator\"}}}}}}"));
        let r_cache = resolve_resume_runtime_config("agy", &probe(Some("user@host:~$ "), vec!["agy", "--model", "gemini-helium"]));
        assert_eq!((r_cache.model.as_deref(), r_cache.effort), (Some("gemini-pro-orchestrator"), None));
        let mut other = probe(None, vec!["agy", "--model", "gemini-helium"]); other.session_id = Some("sid-other".into());
        assert_eq!(resolve_resume_runtime_config("agy", &other).model.as_deref(), Some("gemini-helium"));
    }

    #[test]
    fn s4_cached_seat_runtime_priority_and_native_id() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("proj");
        let home = tmp.path().join("home");
        let sr = root.join("work/runtime/seat-runtime.json");
        let write_sr = |body: String| write_file(&sr, &body);
        // agy ordinary model/effort from seat-runtime beats fg_argv
        write_sr(r#"{"members":{"sup":{"nativeId":"sid-agy","model":"gemini-helium","effort":"high"}}}"#.into());
        let probe = |sid: &str, fg: Vec<&str>| ResumeRuntimeProbe {
            home: Some(home.clone()), cwd: Some(root.clone()), session_id: Some(sid.into()),
            fg_argv: fg.into_iter().map(str::to_string).collect(), read_settings: true,
            env: Some(BTreeMap::new()), ..Default::default()
        };
        let r = resolve_resume_runtime_config("agy", &probe("sid-agy", vec!["agy", "--model", "gemini-4-neon"]));
        assert_eq!((r.model.as_deref(), r.effort.as_deref()), (Some("gemini-helium"), Some("high")));
        // agy Orchestrator model from seat-runtime also beats fg_argv, effort None
        write_sr(r#"{"members":{"sup":{"nativeId":"sid-agy","model":"gemini-pro-orchestrator","effort":"high"}}}"#.into());
        let r = resolve_resume_runtime_config("agy", &probe("sid-agy", vec!["agy", "--model", "gemini-4-neon"]));
        assert_eq!((r.model.as_deref(), r.effort), (Some("gemini-pro-orchestrator"), None));
        // mismatched nativeId must not be reused
        let r = resolve_resume_runtime_config("agy", &probe("sid-other", vec!["agy", "--model", "gemini-helium"]));
        assert_eq!(r.model.as_deref(), Some("gemini-helium"));
        // non-agy engine: matching seat-runtime beats fg_argv, mismatched falls back
        write_sr(r#"{"members":{"leader":{"nativeId":"sid-claude","model":"claude-opus-4-5","effort":"high"}}}"#.into());
        let cprobe = |sid: &str| ResumeRuntimeProbe {
            home: Some(home.clone()), cwd: Some(root.clone()), session_id: Some(sid.into()),
            fg_argv: vec!["claude".into(), "--model".into(), "claude-sonnet-4-5".into()],
            read_settings: true, env: Some(BTreeMap::new()), ..Default::default()
        };
        let r = resolve_resume_runtime_config("claude", &cprobe("sid-claude"));
        assert_eq!((r.model.as_deref(), r.effort.as_deref()), (Some("claude-opus-4-5"), Some("high")));
        let r = resolve_resume_runtime_config("claude", &cprobe("sid-miss"));
        assert_eq!(r.model.as_deref(), Some("claude-sonnet-4-5"));
    }

    #[test]
    fn s4_c1733_plan_execute_annotations_still_win_over_executor_model() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("acct");
        let sid = "sid-s4-ann";
        let ann = home.join(".gemini/antigravity-cli/annotations").join(format!("{sid}.pbtxt"));
        let tr = home.join(".gemini/antigravity-cli/brain").join(sid).join(".system_generated/logs/transcript_full.jsonl");
        write_file(&ann, "title:\"t\" plan_execute:true\n");
        write_file(&tr, concat!(
            "{\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-medium\",\"tool_calls\":[{\"name\":\"exit_plan_mode\"}]}\n",
            "{\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-hydrogen-medium\",\"tool_calls\":[{\"name\":\"write_file\"}]}\n"
        ));
        let probe = ResumeRuntimeProbe {
            home: Some(home.clone()), session_id: Some(sid.into()), jsonl_path: Some(tr),
            read_settings: true, env: Some(BTreeMap::new()), ..Default::default()
        };
        let r = resolve_resume_runtime_config("agy", &probe);
        assert_eq!((r.model.as_deref(), r.effort), (Some("gemini-pro-orchestrator-neon"), None));
    }

}







