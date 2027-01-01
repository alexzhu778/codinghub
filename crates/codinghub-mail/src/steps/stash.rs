//! `m1b`: 1:1 port of `scripts/mail/steps/stash.mjs` — draft stash,
//! restore, verification, sweep, and manual copied marking (Stage 092 S1a).
//!
//! On-disk stash format is byte-compatible with `scripts/mail.mjs`
//! `createStash`: `.stash/<term>-<ts>-<tail>.md` (text) + `.json` meta
//! (`v/stashId/role/term/engine/createdAt/state/mailId/chars/sha256`, all
//! `0600`). Roster parsing, mail logging, and gate evidence are injected
//! through [`StashDeps`] (JS `ctx`/`parseRoster`/`appendMailLog` seams);
//! [`RealStashDeps`] wires real screen/history/paste transport today and
//! `m1a`/`m1e` supply their log/roster/gate implementations. Unconfirmed
//! placeholder stashes are never deleted blindly (C116-G3): they card.
//!
//! JS exports mirrored:
//! - `sweepStashes` → [`sweep_stashes`]
//! - `restoreManualClearStash` → [`restore_manual_clear_stash`]
//! - `markCopied` → [`mark_copied`]
//! - (internal, kept public for `m1d`/`m1e` reuse) `stashDir` → [`stash_dir`],
//!   `stashDraft` → [`stash_draft`], `readStash` → [`read_stash`],
//!   `listStashes` → [`list_stashes`], `updateStashMeta` →
//!   [`update_stash_meta`], `deleteStashFiles` → [`delete_stash_files`],
//!   `emergencyRestore` → [`emergency_restore`],
//!   `restoreStashes` → [`restore_stashes`], plus pane/letter ownership
//!   helpers documented per-function.

use crate::input::lib::{self, get_input_spec};
use crate::steps::screen::{self, PasteDraftVerified, ScreenTransport};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Block owner tag for skeleton tracking.
pub const BLOCK: &str = "m1b";

/// Source JS module mirrored by this file.
pub const JS_SOURCE: &str = "scripts/mail/steps/stash.mjs";

/// Pending-verify stash state (JS `STASH_STATE_PENDING_VERIFY`).
pub const STASH_STATE_PENDING_VERIFY: &str = "pending_verify";
/// Copied-stash delete signal: 10 minutes after 【复制】.
pub const STASH_DELETE_COPIED_MS: i64 = 600_000;
/// Stash age delete signal: 24 hours after creation.
pub const STASH_DELETE_AGE_MS: i64 = 86_400_000;
/// Pending-verify window while a work round is still running (~10 min).
pub const RESTORE_VERIFY_WINDOW_MS: i64 = 600_000;

/// Typed stash metadata view (lossless `extra` bag for unknown keys).
#[derive(Debug, Clone, PartialEq)]
pub struct StashMeta {
    /// Format version (`v`, always written as 1).
    pub v: u64,
    /// Stash id (file basename).
    pub stash_id: String,
    /// Owner role.
    pub role: String,
    /// Target terminal (name or address) when recorded.
    pub term: Option<String>,
    /// Target engine when recorded.
    pub engine: Option<String>,
    /// Creation instant (ms) when recorded.
    pub created_at: Option<i64>,
    /// Stash state (`stashed|pending_restore|manual_clear|card|pending_verify`).
    pub state: String,
    /// Associated mail id.
    pub mail_id: Option<String>,
    /// Text char count at creation.
    pub chars: usize,
    /// Text sha256 hex.
    pub sha256: String,
    /// Human-draft confirmation when recorded.
    pub confirmed_draft: Option<bool>,
    /// 【复制】 instant (ms) when marked.
    pub copied_at: Option<i64>,
    /// Rotate-deferral marker (`rotate`) when present.
    pub deferred_by: Option<String>,
    /// Pending-verify deadline (ms).
    pub restore_verify_until: Option<i64>,
    /// Pending-verify joined text being checked.
    pub restore_verify_text: Option<String>,
    /// Unknown preserved fields.
    pub extra: Map<String, Value>,
}

const META_KNOWN_KEYS: &[&str] = &[
    "v",
    "stashId",
    "role",
    "term",
    "engine",
    "createdAt",
    "state",
    "mailId",
    "chars",
    "sha256",
    "confirmedDraft",
    "copiedAt",
    "deferredBy",
    "restoreVerifyUntil",
    "restoreVerifyText",
];

fn meta_str(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::to_string)
}

fn meta_i64(v: &Value, key: &str) -> Option<i64> {
    v.get(key)
        .and_then(|x| x.as_i64().or_else(|| x.as_f64().map(|f| f as i64)))
}

impl StashMeta {
    fn from_value(v: &Value) -> Option<Self> {
        if !v.is_object() {
            return None;
        }
        let mut extra = Map::new();
        if let Some(obj) = v.as_object() {
            for (k, val) in obj {
                if !META_KNOWN_KEYS.contains(&k.as_str()) {
                    extra.insert(k.clone(), val.clone());
                }
            }
        }
        Some(Self {
            v: v.get("v").and_then(Value::as_u64).unwrap_or(1),
            stash_id: meta_str(v, "stashId").unwrap_or_default(),
            role: meta_str(v, "role").unwrap_or_default(),
            term: meta_str(v, "term"),
            engine: meta_str(v, "engine"),
            created_at: meta_i64(v, "createdAt"),
            state: meta_str(v, "state").unwrap_or_default(),
            mail_id: meta_str(v, "mailId"),
            chars: v.get("chars").and_then(Value::as_u64).unwrap_or(0) as usize,
            sha256: meta_str(v, "sha256").unwrap_or_default(),
            confirmed_draft: v.get("confirmedDraft").and_then(Value::as_bool),
            copied_at: meta_i64(v, "copiedAt"),
            deferred_by: meta_str(v, "deferredBy"),
            restore_verify_until: meta_i64(v, "restoreVerifyUntil"),
            restore_verify_text: meta_str(v, "restoreVerifyText"),
            extra,
        })
    }

    /// Serializes back to the JS meta object shape (unknown keys preserved).
    pub fn to_value(&self) -> Value {
        let mut m = self.extra.clone();
        m.insert("v".into(), Value::from(self.v));
        m.insert("stashId".into(), Value::String(self.stash_id.clone()));
        m.insert("role".into(), Value::String(self.role.clone()));
        m.insert(
            "term".into(),
            self.term.clone().map_or(Value::Null, Value::String),
        );
        m.insert(
            "engine".into(),
            self.engine.clone().map_or(Value::Null, Value::String),
        );
        if let Some(at) = self.created_at {
            m.insert("createdAt".into(), Value::from(at));
        }
        m.insert("state".into(), Value::String(self.state.clone()));
        m.insert(
            "mailId".into(),
            self.mail_id.clone().map_or(Value::Null, Value::String),
        );
        m.insert("chars".into(), Value::from(self.chars as u64));
        m.insert("sha256".into(), Value::String(self.sha256.clone()));
        if let Some(c) = self.confirmed_draft {
            m.insert("confirmedDraft".into(), Value::Bool(c));
        }
        if let Some(at) = self.copied_at {
            m.insert("copiedAt".into(), Value::from(at));
        }
        if let Some(d) = &self.deferred_by {
            m.insert("deferredBy".into(), Value::String(d.clone()));
        }
        if let Some(at) = self.restore_verify_until {
            m.insert("restoreVerifyUntil".into(), Value::from(at));
        }
        if let Some(t) = &self.restore_verify_text {
            m.insert("restoreVerifyText".into(), Value::String(t.clone()));
        }
        Value::Object(m)
    }
}

/// One stash two-piece set (`<id>.md` + `<id>.json`).
#[derive(Debug, Clone, PartialEq)]
pub struct StashRecord {
    /// Typed metadata view.
    pub meta: StashMeta,
    /// Draft text (md body, verbatim).
    pub text: String,
    /// `<id>.md` path.
    pub md_path: PathBuf,
    /// `<id>.json` path.
    pub json_path: PathBuf,
    /// Owner role.
    pub role: String,
    /// Stash id.
    pub stash_id: String,
    /// Restorable-mapping flags (JS stash objects gain these in manual flow).
    pub typed: bool,
    /// Screen mode (`plain` default / `styled` when recorded upstream).
    pub mode: String,
    /// Confirmed human draft (top-level JS field mirror).
    pub confirmed_draft: bool,
}

impl StashRecord {
    fn is_confirmed_draft(&self) -> bool {
        self.confirmed_draft || self.meta.confirmed_draft == Some(true)
    }
}

/// `work/mail/<role>/.stash` directory.
pub fn stash_dir(root: &Path, role: &str) -> PathBuf {
    root.join("work").join("mail").join(role).join(".stash")
}

fn mail_dir(root: &Path, role: &str) -> PathBuf {
    root.join("work").join("mail").join(role)
}

fn ensure_mail_office(root: &Path, role: &str) -> Result<(), String> {
    let dir = mail_dir(root, role);
    for sub in ["queue", "delivered", "dead", ".stash"] {
        std::fs::create_dir_all(dir.join(sub)).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// JS `sanitizeRole`: non `[A-Za-z0-9_-]` → `_`, strip leading `_`, 64 cap.
pub fn sanitize_role(raw: &str) -> String {
    let mapped: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let stripped = mapped.trim_start_matches('_');
    let taken: String = stripped.chars().take(64).collect();
    if taken.is_empty() {
        "unknown".to_string()
    } else {
        taken
    }
}

fn sha256_hex(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn write_file_0600(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path).map_err(|e| e.to_string())?;
    f.write_all(bytes).map_err(|e| e.to_string())?;
    drop(f);
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    Ok(())
}

fn rand_suffix() -> String {
    let mut buf = [0u8; 8];
    let n = match std::fs::File::open("/dev/urandom")
        .and_then(|mut f| {
            use std::io::Read;
            f.read_exact(&mut buf)
        })
        .map(|()| u64::from_le_bytes(buf))
    {
        Ok(n) => n,
        Err(_) => (crate::hc::now_ms() as u64) ^ ((std::process::id() as u64) << 32),
    };
    format!("{n:016x}")
}

/// Creates a stash (JS `createStash` on-disk format, `0600`): unique
/// `<termSafe>-<ts>-<tail>[-n]` id; returns the stash id, or `None` on any
/// IO failure (JS throws; callers abort with `stash_failed`).
#[allow(clippy::too_many_arguments)]
pub fn create_stash(
    root: &Path,
    role: &str,
    term: Option<&str>,
    text: &str,
    state: &str,
    mail_id: Option<&str>,
    engine: Option<&str>,
    now_ms: i64,
    confirmed_draft: Option<bool>,
) -> Option<String> {
    if codinghub_project::test_guard::assert_writable_root(root, "mail.createStash", None).is_err()
    {
        return None;
    }
    ensure_mail_office(root, role).ok()?;
    let ts = now_ms;
    let term_safe = sanitize_role(term.unwrap_or(""));
    let tail = mail_id
        .filter(|m| !m.is_empty())
        .map(sanitize_role)
        .unwrap_or_else(|| "draft".to_string());
    let dir = stash_dir(root, role);
    let mut name = format!("{term_safe}-{ts}-{tail}");
    let mut n = 1u32;
    while dir.join(format!("{name}.md")).exists() {
        name = format!("{term_safe}-{ts}-{tail}-{n}");
        n += 1;
    }
    let mut meta = Map::new();
    meta.insert("v".into(), Value::from(1));
    meta.insert("stashId".into(), Value::String(name.clone()));
    meta.insert("role".into(), Value::String(role.to_string()));
    meta.insert(
        "term".into(),
        term.map(str::to_string).map_or(Value::Null, Value::String),
    );
    meta.insert(
        "engine".into(),
        engine
            .map(str::to_string)
            .map_or(Value::Null, Value::String),
    );
    meta.insert("createdAt".into(), Value::from(ts));
    meta.insert("state".into(), Value::String(state.to_string()));
    meta.insert(
        "mailId".into(),
        mail_id
            .map(str::to_string)
            .map_or(Value::Null, Value::String),
    );
    // JS `text.length` counts UTF-16 code units (an astral character is 2).
    meta.insert(
        "chars".into(),
        Value::from(text.encode_utf16().count() as u64),
    );
    meta.insert("sha256".into(), Value::String(sha256_hex(text)));
    if let Some(c) = confirmed_draft {
        meta.insert("confirmedDraft".into(), Value::Bool(c));
    }
    write_file_0600(&dir.join(format!("{name}.md")), text.as_bytes()).ok()?;
    let pretty = format!(
        "{}\n",
        serde_json::to_string_pretty(&Value::Object(meta)).ok()?
    );
    write_file_0600(&dir.join(format!("{name}.json")), pretty.as_bytes()).ok()?;
    Some(name)
}

/// Stash-draft helper (JS `stashDraft`): `0600` create, failures ⇒ `None`.
#[allow(clippy::too_many_arguments)]
pub fn stash_draft(
    root: &Path,
    role: &str,
    term: Option<&str>,
    text: &str,
    mail_id: Option<&str>,
    engine: Option<&str>,
    now_ms: i64,
    confirmed_draft: Option<bool>,
) -> Option<String> {
    create_stash(
        root,
        role,
        term,
        text,
        "stashed",
        mail_id,
        engine,
        now_ms,
        confirmed_draft,
    )
}

/// Reads one stash two-piece set; any missing/corrupt piece ⇒ `None`.
pub fn read_stash(root: &Path, role: &str, stash_id: &str) -> Option<StashRecord> {
    let json_path = stash_dir(root, role).join(format!("{stash_id}.json"));
    let md_path = stash_dir(root, role).join(format!("{stash_id}.md"));
    let meta_value: Value = serde_json::from_slice(&std::fs::read(&json_path).ok()?).ok()?;
    let meta = StashMeta::from_value(&meta_value)?;
    // Lossy UTF-8 (Node `utf8` read semantics): corrupted draft bytes become
    // U+FFFD instead of making the whole stash unreadable.
    let text = String::from_utf8_lossy(&std::fs::read(&md_path).ok()?).into_owned();
    let confirmed = meta.confirmed_draft == Some(true);
    Some(StashRecord {
        meta,
        text,
        md_path,
        json_path,
        role: role.to_string(),
        stash_id: stash_id.to_string(),
        typed: false,
        mode: "plain".to_string(),
        confirmed_draft: confirmed,
    })
}

/// Lists readable stashes for a role (dotfiles skipped), sorted by id for
/// determinism (JS returns raw `readdir` order).
///
/// A stash whose `.md` draft exists but whose `.json` meta is corrupted or
/// unparseable is still listed (synthetic default meta, lossy draft text):
/// a damaged meta file must never orphan the only copy of a draft.
pub fn list_stashes(root: &Path, role: &str) -> Vec<StashRecord> {
    let dir = stash_dir(root, role);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut ids: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        if let Some(id) = name.strip_suffix(".json") {
            ids.insert(id.to_string());
        } else if let Some(id) = name.strip_suffix(".md") {
            ids.insert(id.to_string());
        }
    }
    let mut out = Vec::new();
    for id in ids {
        if let Some(s) = read_stash(root, role, &id) {
            out.push(s);
            continue;
        }
        let md_path = dir.join(format!("{id}.md"));
        let Ok(bytes) = std::fs::read(&md_path) else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes).into_owned();
        out.push(StashRecord {
            meta: StashMeta {
                v: 1,
                stash_id: id.clone(),
                role: role.to_string(),
                term: None,
                engine: None,
                created_at: None,
                state: String::new(),
                mail_id: None,
                chars: text.encode_utf16().count(),
                sha256: sha256_hex(&text),
                confirmed_draft: None,
                copied_at: None,
                deferred_by: None,
                restore_verify_until: None,
                restore_verify_text: None,
                extra: Map::new(),
            },
            text,
            md_path,
            json_path: dir.join(format!("{id}.json")),
            role: role.to_string(),
            stash_id: id,
            typed: false,
            mode: "plain".to_string(),
            confirmed_draft: false,
        });
    }
    out.sort_by(|a, b| a.stash_id.cmp(&b.stash_id));
    out
}

/// Atomic meta patch (JS `updateStashMeta`): tmp write (`0600`) + rename,
/// forcing `stashId` and `v: 1`.
pub fn update_stash_meta(
    root: &Path,
    role: &str,
    stash_id: &str,
    patch: &Map<String, Value>,
) -> bool {
    if codinghub_project::test_guard::assert_writable_root(root, "mail.stash", None).is_err() {
        return false;
    }
    let Some(record) = read_stash(root, role, stash_id) else {
        return false;
    };
    let raw = match std::fs::read(&record.json_path) {
        Ok(b) => b,
        Err(_) => return false,
    };
    let parsed: Value = match serde_json::from_slice(&raw) {
        Ok(v) => v,
        Err(_) => return false,
    };
    let Some(mut obj) = parsed.as_object().cloned() else {
        return false;
    };
    for (k, v) in patch {
        obj.insert(k.clone(), v.clone());
    }
    obj.insert("stashId".into(), Value::String(stash_id.to_string()));
    obj.insert("v".into(), Value::from(1));
    let tmp = PathBuf::from(format!(
        "{}.tmp-{}-{}",
        record.json_path.display(),
        std::process::id(),
        &rand_suffix()[..8]
    ));
    let body = match serde_json::to_string_pretty(&Value::Object(obj)) {
        Ok(s) => format!("{s}\n"),
        Err(_) => return false,
    };
    if write_file_0600(&tmp, body.as_bytes()).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    if std::fs::rename(&tmp, &record.json_path).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    true
}

/// Deletes both stash files (missing pieces ignored, JS `deleteStashFiles`).
pub fn delete_stash_files(root: &Path, role: &str, stash_id: &str) {
    if codinghub_project::test_guard::assert_writable_root(root, "mail.stash", None).is_err() {
        return;
    }
    for suffix in [".md", ".json"] {
        let _ = std::fs::remove_file(stash_dir(root, role).join(format!("{stash_id}{suffix}")));
    }
}

/// Mail roles on disk (`work/mail/*` containing `queue/`), sorted
/// (JS `listMailRoles` filesystem rule).
pub fn list_mail_roles_fs(root: &Path) -> Vec<String> {
    let base = root.join("work").join("mail");
    let Ok(entries) = std::fs::read_dir(&base) else {
        return Vec::new();
    };
    let mut out: Vec<String> = entries
        .flatten()
        .filter(|e| e.path().is_dir() && e.path().join("queue").exists())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    out.sort();
    out
}

/// Pane key for a terminal object (JS `paneTerm`): address, then name,
/// then the fallback raw value.
pub fn pane_term(g: &Value, fallback: &str) -> String {
    for key in ["address", "name"] {
        if let Some(s) = g.get(key).and_then(Value::as_str)
            && !s.is_empty()
        {
            return s.to_string();
        }
    }
    fallback.to_string()
}

/// Confirmed-idle status (JS `isConfirmedIdleStatus`): no error and
/// `status.state` exactly `idle`/`done`.
pub fn is_confirmed_idle_status(g: &Value) -> bool {
    if g.get("error").is_some_and(|e| !e.is_null()) {
        return false;
    }
    matches!(
        g.pointer("/status/state").and_then(Value::as_str),
        Some("idle" | "done")
    )
}

/// Mail-log event fields (JS `appendMailLog` subset used by stash steps).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StashLogFields {
    /// Sender field.
    pub from: String,
    /// Recipient field.
    pub to: String,
    /// Related id.
    pub id: String,
    /// Reason code.
    pub reason: String,
}

/// Injectable mail-log sink.
pub type MailLogSink = Arc<dyn Fn(&Path, &str, &str, &StashLogFields) + Send + Sync>;

/// Screen-pair view needed by stash verification (JS `readScreenPair` subset).
#[derive(Debug, Clone, PartialEq)]
pub struct StashScreenPair {
    /// Error code when the read failed.
    pub error: Option<String>,
    /// Located state.
    pub state: String,
    /// Located draft text.
    pub draft_text: String,
}

/// Letter targeting view for pane ownership (JS `letter.target*` fields).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LetterTarget {
    /// `targetEngine` (empty when untargeted).
    pub target_engine: String,
    /// `targetTerm` (empty when untargeted).
    pub target_term: String,
}

/// Dependency seam for stash steps (JS `ctx` + roster/log/gate injections).
/// Every method is required: roster, gate evidence, rotate state, and the
/// circuit breaker must be wired explicitly by each implementation (the
/// production [`RealStashDeps`] takes them as injected closures).
pub trait StashDeps: Send + Sync {
    /// Clock (ms since epoch).
    fn now_ms(&self) -> i64;
    /// Per-terminal circuit breaker (JS `isTerminalCircuitOpen`).
    fn is_circuit_open(&self, term: &str) -> bool;
    /// Raw `hc get` object or `{"error": ...}` (JS `safeGetAsync`).
    fn safe_get(&self, term: &str) -> Value;
    /// Screen pair for delete-signal/pending verification.
    fn read_screen_pair(&self, term: &str, engine: &str) -> StashScreenPair;
    /// Screen + 400-line history (`None` on failure).
    fn read_history(&self, term: &str) -> Option<String>;
    /// Verified draft paste-back.
    fn paste_draft_verified(&self, term: &str, engine: &str, text: &str) -> PasteDraftVerified;
    /// Audit logging (JS `appendMailLog`).
    fn append_mail_log(&self, root: &Path, role: &str, event: &str, fields: &StashLogFields);
    /// Mailbox roles (JS `listMailRoles`).
    fn list_mail_roles(&self, root: &Path) -> Vec<String> {
        list_mail_roles_fs(root)
    }
    /// Roster `(hcTerm, engine)` for a role (JS `parseRoster`).
    fn roster_term_engine(&self, root: &Path, role: &str) -> Option<(Option<String>, String)>;
    /// Gate typed-input evidence since a window (JS `gate.sawTypedInput`).
    fn saw_typed_input(&self, term: &str, since_ms: i64) -> bool;
    /// Rotate-freeze state for labels (JS `rotatingStateSafe`); `"rotating"`
    /// freezes sweep judgments for that stash.
    fn rotating_state(
        &self,
        root: &Path,
        role: &str,
        labels: &Map<String, Value>,
    ) -> Option<String>;
}

/// Roster `(hcTerm, engine)` lookup injected into [`RealStashDeps`].
pub type RosterTermEngineFn =
    Arc<dyn Fn(&Path, &str) -> Option<(Option<String>, String)> + Send + Sync>;
/// Gate typed-input evidence predicate injected into [`RealStashDeps`].
pub type SawTypedInputFn = Arc<dyn Fn(&str, i64) -> bool + Send + Sync>;
/// Rotate-freeze state lookup injected into [`RealStashDeps`].
pub type RotatingStateFn =
    Arc<dyn Fn(&Path, &str, &Map<String, Value>) -> Option<String> + Send + Sync>;

/// Real deps over a [`ScreenTransport`]: real get/read/history/paste plus
/// explicitly injected log, roster, gate, and rotate-state closures. There
/// is deliberately no silent file-log default.
pub struct RealStashDeps {
    /// Screen transport.
    pub screen: Arc<dyn ScreenTransport>,
    /// Mail-log sink.
    pub log_sink: MailLogSink,
    /// Roster `(hcTerm, engine)` lookup.
    pub roster_term_engine: RosterTermEngineFn,
    /// Gate typed-input evidence predicate.
    pub saw_typed_input: SawTypedInputFn,
    /// Rotate-freeze state lookup.
    pub rotating_state: RotatingStateFn,
}

impl RealStashDeps {
    /// Wires real transport with every injected seam explicit.
    pub fn new(
        screen: Arc<dyn ScreenTransport>,
        log_sink: MailLogSink,
        roster_term_engine: RosterTermEngineFn,
        saw_typed_input: SawTypedInputFn,
        rotating_state: RotatingStateFn,
    ) -> Self {
        Self {
            screen,
            log_sink,
            roster_term_engine,
            saw_typed_input,
            rotating_state,
        }
    }
}

impl StashDeps for RealStashDeps {
    fn now_ms(&self) -> i64 {
        self.screen.now_ms()
    }
    fn is_circuit_open(&self, term: &str) -> bool {
        self.screen.is_circuit_open(term)
    }
    fn safe_get(&self, term: &str) -> Value {
        screen::raw_get(self.screen.as_ref(), term)
    }
    fn read_screen_pair(&self, term: &str, engine: &str) -> StashScreenPair {
        let pair = screen::read_screen_pair(self.screen.as_ref(), term, engine);
        StashScreenPair {
            error: pair.error,
            state: pair.rec.state,
            draft_text: pair.rec.draft_text,
        }
    }
    fn read_history(&self, term: &str) -> Option<String> {
        screen::read_history(self.screen.as_ref(), term)
    }
    fn paste_draft_verified(&self, term: &str, engine: &str, text: &str) -> PasteDraftVerified {
        let spec = get_input_spec(engine);
        screen::paste_draft_verified(self.screen.as_ref(), term, engine, &spec, text)
    }
    fn append_mail_log(&self, root: &Path, role: &str, event: &str, fields: &StashLogFields) {
        (self.log_sink)(root, role, event, fields);
    }
    fn roster_term_engine(&self, root: &Path, role: &str) -> Option<(Option<String>, String)> {
        (self.roster_term_engine)(root, role)
    }
    fn saw_typed_input(&self, term: &str, since_ms: i64) -> bool {
        (self.saw_typed_input)(term, since_ms)
    }
    fn rotating_state(
        &self,
        root: &Path,
        role: &str,
        labels: &Map<String, Value>,
    ) -> Option<String> {
        (self.rotating_state)(root, role, labels)
    }
}

fn log_event(deps: &dyn StashDeps, root: &Path, role: &str, event: &str, id: &str, reason: &str) {
    deps.append_mail_log(
        root,
        role,
        event,
        &StashLogFields {
            from: String::new(),
            to: role.to_string(),
            id: id.to_string(),
            reason: reason.to_string(),
        },
    );
}

fn patch_map(pairs: &[(&str, Value)]) -> Map<String, Value> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_string(), v.clone()))
        .collect()
}

/// Stash pane resolution (JS `stashPaneTermAsync`): recorded term wins —
/// same as roster/fallback reuse directly, otherwise resolve it itself;
/// resolution failure keeps the raw value (never fall back to roster pane).
pub fn stash_pane_term(
    deps: &dyn StashDeps,
    stash: &StashRecord,
    fallback: Option<&str>,
    roster_raw: &str,
) -> Option<String> {
    let raw = stash.meta.term.clone().unwrap_or_default();
    let raw = raw.trim().to_string();
    if raw.is_empty() {
        return fallback.map(str::to_string);
    }
    if raw == roster_raw || fallback == Some(raw.as_str()) {
        return fallback.map(str::to_string);
    }
    if deps.is_circuit_open(&raw) {
        return Some(raw);
    }
    let g = deps.safe_get(&raw);
    let ok = g.get("error").is_none_or(|e| e.is_null());
    if ok && g.get("state").and_then(Value::as_str) == Some("live") {
        return Some(pane_term(&g, &raw));
    }
    Some(raw)
}

/// Stash engine (JS `stashEngine`): recorded engine or the step fallback.
pub fn stash_engine(stash: &StashRecord, fallback: &str) -> String {
    match stash.meta.engine.as_deref() {
        Some(e) if !e.is_empty() => e.to_string(),
        _ => fallback.to_string(),
    }
}

/// Resolves a raw terminal to its address; get failures keep the raw value
/// (fail-safe, never guess a reroute). Empty raw ⇒ `None`.
pub fn resolve_pane_address(deps: &dyn StashDeps, raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty() {
        return None;
    }
    let g = deps.safe_get(t);
    if g.get("error").is_none_or(|e| e.is_null()) {
        Some(pane_term(&g, t))
    } else {
        Some(t.to_string())
    }
}

/// Letter→pane ownership (JS `letterBelongsToPaneAsync`, I-130): engine
/// mismatch never delivers; untargeted letters belong to the roster pane.
pub fn letter_belongs_to_pane(
    deps: &dyn StashDeps,
    letter: &LetterTarget,
    pane: &str,
    engine: &str,
    roster_pane: &str,
) -> bool {
    let target_engine = letter.target_engine.trim();
    if !target_engine.is_empty() && target_engine != engine {
        return false;
    }
    let target_term = letter.target_term.trim();
    if target_term.is_empty() {
        return pane == roster_pane;
    }
    resolve_pane_address(deps, target_term).as_deref() == Some(pane)
}

/// Stash→pane ownership (JS `stashBelongsToPaneAsync`): legacy term-less
/// stashes belong only to the roster pane, never a default-draft reroute.
pub fn stash_belongs_to_pane(
    deps: &dyn StashDeps,
    stash: &StashRecord,
    pane: &str,
    engine: &str,
    roster_pane: Option<&str>,
) -> bool {
    let stash_engine_name = stash.meta.engine.clone().unwrap_or_default();
    let stash_engine_name = stash_engine_name.trim().to_string();
    if !stash_engine_name.is_empty() && stash_engine_name != engine {
        return false;
    }
    let raw = stash.meta.term.clone().unwrap_or_default();
    let raw = raw.trim().to_string();
    // JS compares against String(rosterPane): null becomes "null".
    let roster_str = roster_pane.unwrap_or("null");
    if raw.is_empty() {
        return pane == roster_str;
    }
    resolve_pane_address(deps, &raw).as_deref() == Some(pane)
}

/// Preserve result (JS `{ restorable, carded }`).
#[derive(Debug, Clone, PartialEq)]
pub struct PreserveResult {
    /// Stashes allowed into restore flows.
    pub restorable: Vec<StashRecord>,
    /// Stash ids carded as unconfirmed placeholders.
    pub carded: Vec<String>,
}

/// Unconfirmed placeholders card instead of restoring (C116-G3): only
/// `confirmedDraft === true` or non-placeholder stashes restore; the rest
/// are kept on disk as `card` with an audit line, never deleted pasted.
pub fn preserve_unconfirmed_placeholder_stashes(
    deps: &dyn StashDeps,
    root: &Path,
    role: &str,
    engine: &str,
    stashes: &[StashRecord],
) -> PreserveResult {
    let mut restorable = Vec::new();
    let mut carded = Vec::new();
    for s in stashes {
        let confirmed = s.is_confirmed_draft();
        let mut placeholder = false;
        if !confirmed {
            let s_engine = match s.meta.engine.as_deref() {
                Some(e) if !e.is_empty() => e.to_string(),
                _ => engine.to_string(),
            };
            placeholder = lib::is_placeholder(&s.text, &get_input_spec(&s_engine));
        }
        if confirmed || !placeholder {
            restorable.push(s.clone());
            continue;
        }
        let _ = update_stash_meta(
            root,
            role,
            &s.stash_id,
            &patch_map(&[("state", Value::String("card".into()))]),
        );
        log_event(
            deps,
            root,
            role,
            "card",
            &s.stash_id,
            "unconfirmed_placeholder",
        );
        carded.push(s.stash_id.clone());
    }
    PreserveResult { restorable, carded }
}

/// Emergency restore after ABORT-cleared drafts (JS `emergencyRestore`):
/// placeholder guard first, then one joined verified paste; exact deletes,
/// folded keeps, otherwise `pending_restore`.
pub fn emergency_restore(
    deps: &dyn StashDeps,
    root: &Path,
    role: &str,
    term: &str,
    engine: &str,
    stashes: &[StashRecord],
) {
    let preserved = preserve_unconfirmed_placeholder_stashes(deps, root, role, engine, stashes);
    let restorable = preserved.restorable;
    if restorable.is_empty() {
        return;
    }
    let joined = restorable
        .iter()
        .map(|s| s.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let pr = deps.paste_draft_verified(term, engine, &joined);
    if pr.ok && pr.verified_via.as_deref() == Some("exact") {
        for s in &restorable {
            delete_stash_files(root, role, &s.stash_id);
            log_event(
                deps,
                root,
                role,
                "stash_deleted",
                &s.stash_id,
                "abort_restored",
            );
        }
        return;
    }
    if pr.ok && pr.verified_via.as_deref() == Some("collapsed") {
        for s in &restorable {
            log_event(
                deps,
                root,
                role,
                "restore_ok",
                &s.stash_id,
                "abort_fold_keep",
            );
        }
        return;
    }
    for s in &restorable {
        let _ = update_stash_meta(
            root,
            role,
            &s.stash_id,
            &patch_map(&[("state", Value::String("pending_restore".into()))]),
        );
    }
}

/// Plain-screen proxy-evidence requirement (JS `plainDraftNeedsProxyEvidence`,
/// C4b): rule-ended boxes whose placeholders carry `try ...` suggestions
/// cannot distinguish ghosts from drafts on plain screens.
pub fn plain_draft_needs_proxy_evidence(engine: &str) -> bool {
    let spec = get_input_spec(engine);
    if spec.body.end != "rule" {
        return false;
    }
    // JS `\b` is an ASCII word boundary; `(?-u:\b)` mirrors it in Rust regex.
    let try_re = regex::Regex::new(r"(?i)(?-u:\b)try(?-u:\b)").expect("static regex");
    spec.placeholder.patterns.iter().any(|p| try_re.is_match(p))
}

/// Restore outcome (JS `{ restorable: [ids], carded }`).
#[derive(Debug, Clone, PartialEq)]
pub struct RestoreResult {
    /// Restorable stash ids consumed by this call (deleted/kept per outcome).
    pub restorable: Vec<String>,
    /// Carded unconfirmed-placeholder ids.
    pub carded: Vec<String>,
    /// Stash ids verified restored via folded/collapsed representation (kept
    /// on disk for sweep, NOT a restore failure).
    pub folded_kept: Vec<String>,
}

/// Success-path restore (JS `restoreStashes`, D3): gate evidence or styled
/// typing required for ghost-prone engines; verified paste only; failures
/// degrade to `pending_verify` (round still running) or `card` (confirmed
/// idle mismatch) — the sole copy is never deleted on uncertainty.
#[allow(clippy::too_many_arguments)]
pub fn restore_stashes(
    deps: &dyn StashDeps,
    root: &Path,
    role: &str,
    term: &str,
    engine: &str,
    stashes: &[StashRecord],
    lock_start_ms: i64,
    evidence_start_ms: Option<i64>,
) -> RestoreResult {
    let preserved = preserve_unconfirmed_placeholder_stashes(deps, root, role, engine, stashes);
    let carded = preserved.carded.clone();
    let restorable = preserved.restorable;
    if restorable.is_empty() {
        return RestoreResult {
            restorable: Vec::new(),
            carded,
            folded_kept: Vec::new(),
        };
    }
    let ids: Vec<String> = restorable.iter().map(|s| s.stash_id.clone()).collect();
    let joined = restorable
        .iter()
        .map(|s| s.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let evidence_since = evidence_start_ms
        .filter(|v| *v > 0)
        .unwrap_or(lock_start_ms);
    let proxy_evidence = deps.saw_typed_input(term, (deps.now_ms() - evidence_since).max(1));
    let mode = if restorable.first().is_some_and(|s| s.mode == "styled") {
        "styled"
    } else {
        "plain"
    };
    if !proxy_evidence && mode == "plain" && plain_draft_needs_proxy_evidence(engine) {
        for s in &restorable {
            let _ = update_stash_meta(
                root,
                role,
                &s.stash_id,
                &patch_map(&[("state", Value::String("card".into()))]),
            );
            log_event(
                deps,
                root,
                role,
                "card",
                &s.stash_id,
                &format!("{engine}_plain_no_evidence"),
            );
        }
        return RestoreResult {
            restorable: ids,
            carded,
            folded_kept: Vec::new(),
        };
    }
    let pr = deps.paste_draft_verified(term, engine, &joined);
    if pr.ok {
        if pr.verified_via.as_deref() == Some("collapsed") {
            for s in &restorable {
                log_event(deps, root, role, "restore_ok", &s.stash_id, "fold_keep");
            }
            return RestoreResult {
                folded_kept: ids.clone(),
                restorable: ids,
                carded,
            };
        }
        for s in &restorable {
            delete_stash_files(root, role, &s.stash_id);
            log_event(deps, root, role, "stash_deleted", &s.stash_id, "restored");
        }
        return RestoreResult {
            restorable: ids,
            carded,
            folded_kept: Vec::new(),
        };
    }
    if pr.reason.as_deref() == Some("paste_failed") {
        for s in &restorable {
            let _ = update_stash_meta(
                root,
                role,
                &s.stash_id,
                &patch_map(&[("state", Value::String("pending_restore".into()))]),
            );
            log_event(
                deps,
                root,
                role,
                "restore_fail",
                &s.stash_id,
                "paste_failed",
            );
        }
        return RestoreResult {
            restorable: ids,
            carded,
            folded_kept: Vec::new(),
        };
    }
    let g = deps.safe_get(term);
    let status_state = g
        .pointer("/status/state")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let active_round = status_state == "working" || status_state == "starting";
    let confirmed_idle = is_confirmed_idle_status(&g);
    if !confirmed_idle || active_round {
        let verify_until = deps.now_ms() + RESTORE_VERIFY_WINDOW_MS;
        for s in &restorable {
            let _ = update_stash_meta(
                root,
                role,
                &s.stash_id,
                &patch_map(&[
                    ("state", Value::String(STASH_STATE_PENDING_VERIFY.into())),
                    ("restoreVerifyUntil", Value::from(verify_until)),
                    ("restoreVerifyText", Value::String(joined.clone())),
                ]),
            );
            log_event(
                deps,
                root,
                role,
                "restore_ok",
                &s.stash_id,
                "pending_verify",
            );
        }
        return RestoreResult {
            restorable: ids,
            carded,
            folded_kept: Vec::new(),
        };
    }
    let reason = match pr.reason.as_deref() {
        Some("read_failed" | "read_incomplete") => "verify_read_failed",
        _ => "mismatch",
    };
    for s in &restorable {
        let _ = update_stash_meta(
            root,
            role,
            &s.stash_id,
            &patch_map(&[("state", Value::String("card".into()))]),
        );
        log_event(deps, root, role, "card", &s.stash_id, reason);
    }
    RestoreResult {
        restorable: ids,
        carded,
        folded_kept: Vec::new(),
    }
}

fn verify_pending_stash(
    deps: &dyn StashDeps,
    root: &Path,
    role: &str,
    term: Option<&str>,
    engine: &str,
    stash: &StashRecord,
) -> Option<String> {
    let text = stash
        .meta
        .restore_verify_text
        .clone()
        .unwrap_or_else(|| stash.text.clone());
    let confirmed_draft = stash.meta.confirmed_draft == Some(true);
    let Some(term) = term.filter(|t| !t.trim().is_empty()) else {
        let _ = update_stash_meta(
            root,
            role,
            &stash.stash_id,
            &patch_map(&[("state", Value::String("card".into()))]),
        );
        log_event(deps, root, role, "card", &stash.stash_id, "no_term");
        return None;
    };
    if deps.is_circuit_open(term) {
        return None;
    }
    let scr = deps.read_screen_pair(term, engine);
    if scr.error.as_deref() == Some("circuit_open") || deps.is_circuit_open(term) {
        return None;
    }
    if scr.error.is_none()
        && (scr.state == "draft" || (scr.state == "placeholder" && confirmed_draft))
        && screen::normalize_text(&scr.draft_text) == screen::normalize_text(&text)
    {
        return Some("restored".into());
    }
    let input_known =
        scr.error.is_none() && ["ready", "draft", "placeholder"].contains(&scr.state.as_str());
    let history = if input_known {
        deps.read_history(term)
    } else {
        None
    };
    if let Some(h) = &history
        && screen::history_has_complete_user_block(h, engine, &text)
    {
        return Some("restored".into());
    }
    let until = stash.meta.restore_verify_until.unwrap_or(0);
    if until > 0 && deps.now_ms() >= until {
        let _ = update_stash_meta(
            root,
            role,
            &stash.stash_id,
            &patch_map(&[("state", Value::String("card".into()))]),
        );
        log_event(deps, root, role, "card", &stash.stash_id, "verify_timeout");
        return None;
    }
    let g = deps.safe_get(term);
    let rec_state = if scr.error.is_some() {
        ""
    } else {
        scr.state.as_str()
    };
    if !is_confirmed_idle_status(&g) || rec_state == "covered" {
        return None;
    }
    let _ = update_stash_meta(
        root,
        role,
        &stash.stash_id,
        &patch_map(&[("state", Value::String("card".into()))]),
    );
    let reason = if scr.error.is_some() {
        "verify_read_failed"
    } else {
        "mismatch"
    };
    log_event(deps, root, role, "card", &stash.stash_id, reason);
    None
}

fn stash_delete_signal(
    deps: &dyn StashDeps,
    term: Option<&str>,
    engine: &str,
    stash: &StashRecord,
) -> Option<String> {
    let now_ms = deps.now_ms();
    let meta = &stash.meta;
    let confirmed_draft = meta.confirmed_draft == Some(true);
    if let Some(copied) = meta.copied_at
        && now_ms - copied >= STASH_DELETE_COPIED_MS
    {
        return Some("copied_10min".into());
    }
    if let Some(created) = meta.created_at
        && now_ms - created >= STASH_DELETE_AGE_MS
    {
        return Some("age_24h".into());
    }
    let term = term.filter(|t| !t.trim().is_empty())?;
    if deps.is_circuit_open(term) {
        return None;
    }
    let scr = deps.read_screen_pair(term, engine);
    if scr.error.is_none() {
        if (scr.state == "draft" || (scr.state == "placeholder" && confirmed_draft))
            && screen::normalize_text(&scr.draft_text) == screen::normalize_text(&stash.text)
        {
            return Some("screen_match".into());
        }
        if !["ready", "draft", "placeholder"].contains(&scr.state.as_str()) {
            return None;
        }
        if let Some(h) = deps.read_history(term)
            && screen::history_has_complete_user_block(&h, engine, &stash.text)
        {
            return Some("history_match".into());
        }
    }
    None
}

/// One swept deletion (JS `{ role, stashId, reason }`).
#[derive(Debug, Clone, PartialEq)]
pub struct DeletedStash {
    /// Owner role.
    pub role: String,
    /// Deleted stash id.
    pub stash_id: String,
    /// Delete signal (`screen_match|history_match|copied_10min|age_24h|restored`).
    pub reason: String,
}

/// `sweep_stashes` result.
#[derive(Debug, Clone, PartialEq)]
pub struct SweepResult {
    /// Deleted stashes this pass.
    pub deleted: Vec<DeletedStash>,
    /// `no_root` when the root was empty (JS skip shape).
    pub skipped: Option<String>,
}

/// Per-round stash sweep (JS `sweepStashes`): age/copied timers, screen
/// match, and history sent-blocks delete; `manual_clear` stashes and
/// rotate-frozen stashes never participate; each stash is judged against
/// its own recorded pane/engine.
pub fn sweep_stashes(deps: &dyn StashDeps, root: &Path) -> SweepResult {
    if root.as_os_str().is_empty() {
        return SweepResult {
            deleted: Vec::new(),
            skipped: Some("no_root".into()),
        };
    }
    let mut deleted: Vec<DeletedStash> = Vec::new();
    for role in deps.list_mail_roles(root) {
        let stashes = list_stashes(root, &role);
        if stashes.is_empty() {
            continue;
        }
        let member = deps.roster_term_engine(root, &role);
        let (member_term, engine) = match &member {
            Some((t, e)) => (t.clone(), e.clone()),
            None => (None, String::new()),
        };
        let mut term: Option<String> = match member_term.as_deref() {
            Some(t) if !t.is_empty() && t != "—" => Some(t.to_string()),
            _ => None,
        };
        let roster_raw = member_term.clone().unwrap_or_default();
        let mut role_labels = Map::new();
        if let Some(t) = term.clone()
            && !deps.is_circuit_open(&t)
        {
            let g = deps.safe_get(&t);
            if g.get("error").is_none_or(|e| e.is_null()) {
                if let Some(labels) = g.get("labels").and_then(Value::as_object) {
                    role_labels = labels.clone();
                }
                term = Some(pane_term(&g, &t));
            }
        }
        for s in &stashes {
            if s.meta.state == "manual_clear" {
                continue;
            }
            if s.meta.deferred_by.as_deref() == Some("rotate")
                && deps.rotating_state(root, &role, &role_labels).as_deref() == Some("rotating")
            {
                continue;
            }
            let s_term = stash_pane_term(deps, s, term.as_deref(), &roster_raw);
            let s_engine = stash_engine(s, &engine);
            if s.meta.state == STASH_STATE_PENDING_VERIFY {
                let verified =
                    verify_pending_stash(deps, root, &role, s_term.as_deref(), &s_engine, s);
                if verified.as_deref() == Some("restored") {
                    delete_stash_files(root, &role, &s.stash_id);
                    log_event(deps, root, &role, "stash_deleted", &s.stash_id, "restored");
                    deleted.push(DeletedStash {
                        role: role.clone(),
                        stash_id: s.stash_id.clone(),
                        reason: "restored".into(),
                    });
                }
                continue;
            }
            if let Some(reason) = stash_delete_signal(deps, s_term.as_deref(), &s_engine, s) {
                delete_stash_files(root, &role, &s.stash_id);
                log_event(deps, root, &role, "stash_deleted", &s.stash_id, &reason);
                deleted.push(DeletedStash {
                    role: role.clone(),
                    stash_id: s.stash_id.clone(),
                    reason,
                });
            }
        }
    }
    SweepResult {
        deleted,
        skipped: None,
    }
}

/// Manual-clear restore tail (JS `restoreManualClearStash`): this pane's
/// `manual_clear` stashes only; courier-notify residue deletes without
/// pasting; the rest flow through [`restore_stashes`]. Returns restorable ids.
pub fn restore_manual_clear_stash(
    deps: &dyn StashDeps,
    root: &Path,
    role: &str,
    term: &str,
    engine: &str,
    roster_pane: Option<&str>,
) -> Vec<String> {
    let mut stashes: Vec<StashRecord> = Vec::new();
    for s in list_stashes(root, role) {
        if s.meta.state != "manual_clear" {
            continue;
        }
        if !stash_belongs_to_pane(deps, &s, term, engine, roster_pane) {
            continue;
        }
        if lib::is_courier_notify_residue(&s.text) {
            delete_stash_files(root, role, &s.stash_id);
            log_event(
                deps,
                root,
                role,
                "stash_deleted",
                &s.stash_id,
                "courier_notify_residue",
            );
            continue;
        }
        let mut mapped = s.clone();
        mapped.typed = true;
        mapped.mode = "plain".to_string();
        mapped.confirmed_draft = s.meta.confirmed_draft == Some(true);
        stashes.push(mapped);
    }
    let res = restore_stashes(
        deps,
        root,
        role,
        term,
        engine,
        &stashes,
        deps.now_ms(),
        None,
    );
    res.restorable
}

/// `mark_copied` result (JS `{ ok, role?, stashId, error? }`).
#[derive(Debug, Clone, PartialEq)]
pub struct MarkCopiedResult {
    /// Whether `copiedAt` was stamped.
    pub ok: bool,
    /// Owning role when found.
    pub role: Option<String>,
    /// Stash id addressed.
    pub stash_id: String,
    /// `no_root` / `not_found` / `meta_write_failed`.
    pub error: Option<String>,
}

/// 【复制】receipt (JS `markCopied`): stamps `copiedAt` (`0600` kept); the
/// sweep deletes the stash 10 minutes later.
pub fn mark_copied(deps: &dyn StashDeps, root: &Path, stash_id: &str) -> MarkCopiedResult {
    let id = stash_id.to_string();
    if root.as_os_str().is_empty() {
        return MarkCopiedResult {
            ok: false,
            role: None,
            stash_id: id,
            error: Some("no_root".into()),
        };
    }
    for role in deps.list_mail_roles(root) {
        let Some(_s) = read_stash(root, &role, &id) else {
            continue;
        };
        let now = deps.now_ms();
        if update_stash_meta(
            root,
            &role,
            &id,
            &patch_map(&[("copiedAt", Value::from(now))]),
        ) {
            return MarkCopiedResult {
                ok: true,
                role: Some(role),
                stash_id: id,
                error: None,
            };
        }
        return MarkCopiedResult {
            ok: false,
            role: None,
            stash_id: id,
            error: Some("meta_write_failed".into()),
        };
    }
    MarkCopiedResult {
        ok: false,
        role: None,
        stash_id: id,
        error: Some("not_found".into()),
    }
}
