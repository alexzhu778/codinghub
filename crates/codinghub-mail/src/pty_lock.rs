//! `m1b`: 1:1 port of `scripts/pty-lock.mjs` — PTY lock-screen safe delivery
//! combo: hang lock labels → mode-aware draft clear (breaks the 60 s
//! draft_wait lock) → reliable send (75 s > draft_wait) → auto-unlock, plus
//! draft capture/stash/restore primitives (Stage 059/081/082).
//!
//! Lock semantics are pure UI labels (best-effort, non-mutual-exclusion):
//! `codinghub.pty_lock_at` within TTL means locked; expired means unlocked.
//! Draft stash files are atomic `0600`, never overwrite a non-empty stash.
//! `hc` is injected via [`HcRunner`] (real CLI by default), mirroring JS
//! `deps.hc`; framed bracketed paste speaks the real herdr-core socket.
//!
//! JS exports mirrored:
//! - `PTY_LOCK_LABEL` / `PTY_LOCK_MSG_LABEL` / `PTY_LOCK_AT_LABEL` /
//!   `PTY_LOCK_TTL_LABEL` → [`PTY_LOCK_LABEL`] etc.
//! - `PTY_LOCK_DEFAULT_TTL_MS` → [`PTY_LOCK_DEFAULT_TTL_MS`]
//! - `PTY_SEND_TIMEOUT_MS` → [`PTY_SEND_TIMEOUT_MS`]
//! - `sanitizeLockValue` → [`sanitize_lock_value`]
//! - `parsePtyLockFromLabels` → [`parse_pty_lock_from_labels`]
//! - `acquirePtyLock` → [`acquire_pty_lock`]
//! - `releasePtyLock` → [`release_pty_lock`]
//! - `clearTerminalDraft` → [`clear_terminal_draft`]
//! - `sendWithPtyLock` → [`send_with_pty_lock`]
//! - `STASHED_DRAFT_FILENAME` → [`STASHED_DRAFT_FILENAME`]
//! - `inspectPromptDraftFromScreen` → [`inspect_prompt_draft_from_screen`]
//! - `parseTerminalStatusDecision` → [`parse_terminal_status_decision`]
//! - `unwrapHcReadScreenText` → [`unwrap_hc_read_screen_text`]
//! - `extractPromptDraftFromScreen` → [`extract_prompt_draft_from_screen`]
//! - `writeStashedDraft` → [`write_stashed_draft`]
//! - `readStashedDraft` → [`read_stashed_draft`]
//! - `clearStashedDraft` → [`clear_stashed_draft`]
//! - `captureAndClearTerminalDraft` → [`capture_and_clear_terminal_draft`]
//! - `captureAndClearTerminalDraftAsync` → [`capture_and_clear_terminal_draft_async`]
//! - `pasteTextNoEnter` → [`paste_text_no_enter`] / [`paste_text_no_enter_sync`]

use crate::hc::{self, HcResult};
use crate::input::herdr::{self, KIND_CLOSE, KIND_DATA};
use crate::input::lib::{self, InputSpec};
use serde_json::{Map, Value};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Block owner tag for skeleton tracking.
pub const BLOCK: &str = "m1b";

/// Source JS module mirrored by this file.
pub const JS_SOURCE: &str = "scripts/pty-lock.mjs";

/// Lock-screen primary label (non-empty = locked).
pub const PTY_LOCK_LABEL: &str = "codinghub.pty_lock";
/// Lock-screen message label (empty = cleared).
pub const PTY_LOCK_MSG_LABEL: &str = "codinghub.pty_lock_msg";
/// Lock timestamp label (ms; TTL basis; missing = lock valid).
pub const PTY_LOCK_AT_LABEL: &str = "codinghub.pty_lock_at";
/// Lock TTL label (ms; delivery locks use 120 s, default otherwise).
pub const PTY_LOCK_TTL_LABEL: &str = "codinghub.pty_lock_ttl";
/// Default lock TTL: 10 minutes (expired = unlocked).
pub const PTY_LOCK_DEFAULT_TTL_MS: i64 = 600_000;
/// Reliable-send timeout: 75 s, strictly above herdr-core `draft_wait` 60 s.
pub const PTY_SEND_TIMEOUT_MS: u64 = 75_000;
/// Stashed draft filename under `work/handoffs/<role>/` (mode 0600).
pub const STASHED_DRAFT_FILENAME: &str = ".stashed-draft.txt";
/// Draft char cap (JS `PROMPT_DRAFT_MAX_CHARS`).
pub const PROMPT_DRAFT_MAX_CHARS: usize = 16_384;

/// Sanitizes a lock label value (JS `sanitizeLockValue`): C0/C1 control runs
/// fold to one space, whitespace collapses, trimmed, truncated (`max_len=0`
/// means the JS default of 200).
pub fn sanitize_lock_value(raw: &str, max_len: usize) -> String {
    let n = if max_len == 0 { 200 } else { max_len.max(1) };
    let mut out = String::new();
    let mut pending_space = false;
    for ch in raw.chars() {
        let c = ch as u32;
        let is_control = c <= 0x1f || (0x7f..=0x9f).contains(&c);
        let ch = if is_control { ' ' } else { ch };
        if ch.is_whitespace() {
            pending_space = !out.is_empty();
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);
        }
    }
    out.trim().chars().take(n).collect()
}

/// Parsed effective PTY lock (JS `parsePtyLockFromLabels` result).
#[derive(Debug, Clone, PartialEq)]
pub struct PtyLockInfo {
    /// Lock reason (primary label value, trimmed).
    pub reason: String,
    /// Sanitized message label.
    pub message: String,
    /// Lock timestamp ms when parseable.
    pub locked_at: Option<i64>,
    /// Effective TTL ms (label TTL or the 10-minute default).
    pub ttl_ms: i64,
}

fn label_num(v: Option<&Value>) -> Option<f64> {
    match v {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

/// Parses a PTY lock from terminal labels (JS `parsePtyLockFromLabels`):
/// primary label non-empty required; expired by effective TTL ⇒ `None`;
/// missing timestamp means the lock is valid.
pub fn parse_pty_lock_from_labels(labels: &Map<String, Value>, now_ms: i64) -> Option<PtyLockInfo> {
    let raw = labels.get(PTY_LOCK_LABEL).and_then(Value::as_str)?;
    if raw.trim().is_empty() {
        return None;
    }
    let at = label_num(labels.get(PTY_LOCK_AT_LABEL));
    let locked_at = at.filter(|a| a.is_finite() && *a > 0.0).map(|a| a as i64);
    let ttl = label_num(labels.get(PTY_LOCK_TTL_LABEL));
    let ttl_ms = ttl
        .filter(|t| t.is_finite() && *t > 0.0)
        .map(|t| t as i64)
        .unwrap_or(PTY_LOCK_DEFAULT_TTL_MS);
    if let Some(at) = locked_at
        && now_ms - at > ttl_ms
    {
        return None;
    }
    Some(PtyLockInfo {
        reason: raw.trim().to_string(),
        message: sanitize_lock_value(
            labels
                .get(PTY_LOCK_MSG_LABEL)
                .and_then(Value::as_str)
                .unwrap_or(""),
            200,
        ),
        locked_at,
        ttl_ms,
    })
}

/// Injectable `hc` CLI runner (JS `deps.hc`); real CLI by default.
pub trait HcRunner: Send + Sync {
    /// Runs `hc <args>` with a bounded timeout.
    fn hc(&self, args: &[String], timeout_ms: u64) -> HcResult;
}

/// Real `hc` binary runner.
pub struct RealHcRunner;

impl HcRunner for RealHcRunner {
    fn hc(&self, args: &[String], timeout_ms: u64) -> HcResult {
        if args.first().map(String::as_str) == Some("paste-no-enter") && args.len() >= 3 {
            let out = paste_text_no_enter_sync(&args[1], &args[2], &PasteOpts::default());
            return if out.ok {
                HcResult {
                    status: 0,
                    out: String::new(),
                    err: String::new(),
                    error: None,
                }
            } else {
                let detail = out
                    .error
                    .or(out.reason)
                    .unwrap_or_else(|| "paste_failed".to_string());
                HcResult {
                    status: 1,
                    out: String::new(),
                    err: detail.clone(),
                    error: Some(detail),
                }
            };
        }
        hc::hc(args, timeout_ms)
    }
}

/// `acquire_pty_lock` result.
#[derive(Debug, Clone, PartialEq)]
pub struct AcquirePtyLockResult {
    /// Whether the label write exited 0.
    pub ok: bool,
    /// Sanitized reason actually written.
    pub reason: String,
    /// Sanitized message actually written.
    pub message: String,
    /// Lock timestamp written.
    pub locked_at: i64,
    /// Raw CLI result.
    pub result: HcResult,
}

/// Hangs the three lock labels atomically (JS `acquirePtyLock`): empty
/// reason falls back to `pty_lock`; positive `ttl_ms` appends the TTL label.
pub fn acquire_pty_lock(
    runner: &dyn HcRunner,
    term: &str,
    reason: &str,
    message: &str,
    ttl_ms: Option<u64>,
    now_ms: i64,
) -> AcquirePtyLockResult {
    let reason_val = {
        let s = sanitize_lock_value(reason, 200);
        if s.is_empty() {
            "pty_lock".to_string()
        } else {
            s
        }
    };
    let msg_val = sanitize_lock_value(message, 200);
    let mut args = vec![
        "label".to_string(),
        term.to_string(),
        format!("{PTY_LOCK_LABEL}={reason_val}"),
        format!("{PTY_LOCK_MSG_LABEL}={msg_val}"),
        format!("{PTY_LOCK_AT_LABEL}={now_ms}"),
    ];
    if let Some(ttl) = ttl_ms.filter(|t| *t > 0) {
        args.push(format!("{PTY_LOCK_TTL_LABEL}={ttl}"));
    }
    let result = runner.hc(&args, 15_000);
    AcquirePtyLockResult {
        ok: result.status == 0,
        reason: reason_val,
        message: msg_val,
        locked_at: now_ms,
        result,
    }
}

/// `release_pty_lock` result.
#[derive(Debug, Clone, PartialEq)]
pub struct ReleasePtyLockResult {
    /// Whether the label clear exited 0.
    pub ok: bool,
    /// Raw CLI result.
    pub result: HcResult,
}

/// Clears the three lock labels (JS `releasePtyLock`; empty = delete).
pub fn release_pty_lock(runner: &dyn HcRunner, term: &str) -> ReleasePtyLockResult {
    let result = runner.hc(
        &[
            "label".to_string(),
            term.to_string(),
            format!("{PTY_LOCK_LABEL}="),
            format!("{PTY_LOCK_MSG_LABEL}="),
            format!("{PTY_LOCK_AT_LABEL}="),
        ],
        15_000,
    );
    ReleasePtyLockResult {
        ok: result.status == 0,
        result,
    }
}

/// `clear_terminal_draft` options (JS `opts`).
#[derive(Default)]
pub struct ClearDraftOpts<'a> {
    /// `"shell"` (default: optional PTY reset then `ctrl+c`) or `"tui"`
    /// (single `ctrl+u`, never `ctrl+c`).
    pub mode: &'a str,
    /// Shell pid for the optional reset hook (shell mode only).
    pub shell_pid: Option<u32>,
    /// Shell mode only: skip keys after the reset hook.
    pub skip_keys: bool,
    /// Optional full PTY reset hook (I-059), shell mode only.
    pub reset: Option<&'a dyn Fn(u32)>,
}

/// Mode-aware draft clear (JS `clearTerminalDraft`): never throws; a
/// panicking reset hook becomes the JS error-shaped result (`status: -1`).
/// Returns `None` only for shell mode with `skip_keys`.
pub fn clear_terminal_draft(
    runner: &dyn HcRunner,
    term: &str,
    opts: &ClearDraftOpts<'_>,
) -> Option<HcResult> {
    if opts.mode == "tui" {
        return Some(runner.hc(
            &["keys".to_string(), term.to_string(), "ctrl+u".to_string()],
            10_000,
        ));
    }
    if let (Some(reset), Some(pid)) = (opts.reset, opts.shell_pid) {
        let reset_fn = reset;
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            reset_fn(pid);
        }))
        .is_err();
        if panicked {
            let msg = "reset hook panicked".to_string();
            return Some(HcResult {
                status: -1,
                out: String::new(),
                err: msg.clone(),
                error: Some(msg),
            });
        }
    }
    if opts.skip_keys {
        return None;
    }
    Some(runner.hc(
        &["keys".to_string(), term.to_string(), "ctrl+c".to_string()],
        10_000,
    ))
}

/// `send_with_pty_lock` options.
pub struct SendWithLockOpts<'a> {
    /// Lock reason label.
    pub reason: &'a str,
    /// Lock message label.
    pub message: &'a str,
    /// Clear mode (`shell`/`tui`).
    pub mode: &'a str,
    /// Shell pid for the reset hook.
    pub shell_pid: Option<u32>,
    /// Optional reset hook.
    pub reset: Option<&'a dyn Fn(u32)>,
    /// Skip clear keys (shell mode).
    pub skip_keys: bool,
    /// Keep the lock after sending.
    pub keep_lock: bool,
    /// Send timeout (`None`/`0` ⇒ 75 s, JS `Number(...) || PTY_SEND_TIMEOUT_MS`).
    pub timeout_ms: Option<u64>,
    /// Clock for the lock timestamp.
    pub now_ms: i64,
}

impl Default for SendWithLockOpts<'_> {
    fn default() -> Self {
        Self {
            reason: "",
            message: "",
            mode: "shell",
            shell_pid: None,
            reset: None,
            skip_keys: false,
            keep_lock: false,
            timeout_ms: None,
            now_ms: 0,
        }
    }
}

/// `send_with_pty_lock` result (JS spread of the send result + lock/cleared).
#[derive(Debug, Clone, PartialEq)]
pub struct SendWithPtyLockResult {
    /// Raw send result.
    pub sent: HcResult,
    /// Lock acquisition info.
    pub lock: AcquirePtyLockResult,
    /// Whether the lock was kept.
    pub lock_kept: bool,
    /// Clear result (`None` when keys were skipped).
    pub cleared: Option<HcResult>,
}

/// Four-step combo (JS `sendWithPtyLock`): lock → clear → reliable send →
/// unlock in all paths unless `keep_lock` (no early return skips unlock).
pub fn send_with_pty_lock(
    runner: &dyn HcRunner,
    term: &str,
    text: &str,
    opts: &SendWithLockOpts<'_>,
) -> SendWithPtyLockResult {
    let now_ms = if opts.now_ms == 0 {
        hc::now_ms()
    } else {
        opts.now_ms
    };
    let lock = acquire_pty_lock(runner, term, opts.reason, opts.message, None, now_ms);
    let cleared = clear_terminal_draft(
        runner,
        term,
        &ClearDraftOpts {
            mode: opts.mode,
            shell_pid: opts.shell_pid,
            skip_keys: opts.skip_keys,
            reset: opts.reset,
        },
    );
    let timeout = opts
        .timeout_ms
        .filter(|t| *t > 0)
        .unwrap_or(PTY_SEND_TIMEOUT_MS);
    let sent = runner.hc(
        &["send".to_string(), term.to_string(), text.to_string()],
        timeout,
    );
    if !opts.keep_lock {
        let _ = release_pty_lock(runner, term);
    }
    SendWithPtyLockResult {
        sent,
        lock,
        lock_kept: opts.keep_lock,
        cleared,
    }
}

// ---------------------------------------------------------------------------
// Draft inspection (JS inspect/extract family over input::lib locate)
// ---------------------------------------------------------------------------

/// `inspect_prompt_draft_from_screen` result.
#[derive(Debug, Clone, PartialEq)]
pub struct InspectResult {
    /// `draft` | `ready` | `placeholder` | `ambiguous`.
    pub state: String,
    /// Ambiguity reason when applicable.
    pub reason: Option<String>,
    /// Prompt row (`-1` when no prompt was isolated).
    pub prompt_row: i32,
    /// Body end row (`-1` when unknown).
    pub body_end_row: i32,
    /// Draft text (draft state only).
    pub draft: String,
    /// Placeholder candidate text (placeholder state only).
    pub candidate_text: String,
    /// Engine that produced the verdict (probe winner).
    pub engine: String,
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

const PROMPT_PLACEHOLDER_RES: &[&str] = &[
    r"^ask codex to do anything$",
    r"^type your message$",
    r"^send a message$",
    r"^enter a prompt$",
    r"^ask anything$",
    r"^auto mode: plan$",
    r"^auto mode:[^\n]*\(shift\+tab to cycle\)$",
    r#"^try "[^"]+"$"#,
    r"^已终止$",
];
const PROMPT_SYSTEM_PREFIXES: &[&str] = &["[from:", "# 🔄", "[会话新生]", "[强制重生]"];

fn rule_line_re() -> regex::Regex {
    regex::Regex::new(r"^\s*[─━]{8,}\s*$").expect("static regex")
}

fn is_blank_line(s: &str) -> bool {
    s.trim().is_empty()
}

fn strip_input_body_line(raw: &str, spec: &InputSpec) -> String {
    let mut s = raw.replace('\r', "");
    if let Ok(re) = regex::Regex::new(&spec.body.strip_right) {
        s = re.replace(&s, "").into_owned();
    }
    if let Ok(re) = regex::Regex::new(&spec.body.strip_left) {
        s = re.replace(&s, "").into_owned();
    }
    s.trim_end().to_string()
}

fn extract_prompt_rest(line: &str, spec: &InputSpec) -> String {
    let rest_raw = match lib::build_prompt_regex(spec) {
        Some(re) => match re.find(line) {
            Some(m) => &line[m.end()..],
            None => line,
        },
        None => line,
    };
    let stripped = match regex::Regex::new(&spec.body.strip_right) {
        Ok(re) => re.replace(rest_raw, "").into_owned(),
        Err(_) => rest_raw.to_string(),
    };
    stripped.trim_end().to_string()
}

fn classify_draft_text(
    raw_text: &str,
    spec: &InputSpec,
    prompt_row: i32,
    body_end_row: i32,
    cand_engine: &str,
) -> InspectResult {
    let draft = truncate_chars(raw_text.trim(), PROMPT_DRAFT_MAX_CHARS);
    if draft.is_empty() {
        return InspectResult {
            state: "ready".into(),
            reason: None,
            prompt_row,
            body_end_row,
            draft: String::new(),
            candidate_text: String::new(),
            engine: cand_engine.to_string(),
        };
    }
    let lower = draft.to_lowercase();
    let placeholder_hit = lib::is_placeholder(&draft, spec)
        || PROMPT_PLACEHOLDER_RES
            .iter()
            .any(|p| regex::Regex::new(p).is_ok_and(|re| re.is_match(&lower)));
    if placeholder_hit {
        return InspectResult {
            state: "placeholder".into(),
            reason: Some("placeholder_pattern".into()),
            prompt_row,
            body_end_row,
            draft: String::new(),
            candidate_text: draft,
            engine: cand_engine.to_string(),
        };
    }
    if PROMPT_SYSTEM_PREFIXES.iter().any(|p| draft.starts_with(p)) {
        return InspectResult {
            state: "placeholder".into(),
            reason: Some("system_prefix".into()),
            prompt_row,
            body_end_row,
            draft: String::new(),
            candidate_text: draft,
            engine: cand_engine.to_string(),
        };
    }
    if draft.replace(['█', '▌'], "").trim().is_empty() {
        return InspectResult {
            state: "placeholder".into(),
            reason: Some("cursor_only".into()),
            prompt_row,
            body_end_row,
            draft: String::new(),
            candidate_text: draft,
            engine: cand_engine.to_string(),
        };
    }
    InspectResult {
        state: "draft".into(),
        reason: None,
        prompt_row,
        body_end_row,
        draft,
        candidate_text: String::new(),
        engine: cand_engine.to_string(),
    }
}

fn has_history_marker_in_box(lines: &[String], prompt_row: i32, body_end_row: i32) -> bool {
    let end = (body_end_row.max(0) as usize).min(lines.len());
    let start = prompt_row.max(0) as usize;
    if start >= end {
        return false;
    }
    for (i, line) in lines.iter().enumerate().take(end).skip(start) {
        let raw: String = if (i as i32) > prompt_row {
            let t = line.trim_start();
            let t = t.strip_prefix('│').unwrap_or(t);
            let t2 = t.trim_end();
            t2.strip_suffix('│').unwrap_or(t2).trim().to_string()
        } else {
            line.trim().to_string()
        };
        if raw
            .chars()
            .next()
            .is_some_and(|c| matches!(c, '○' | '●' | '↳'))
        {
            return true;
        }
    }
    false
}

fn rescue_internal_blank_draft(
    lines: &[String],
    cand_engine: &str,
    spec: &InputSpec,
    prompt_row: i32,
    body_end_row: i32,
) -> InspectResult {
    let fail = |reason: &str, end_row: i32| InspectResult {
        state: "ambiguous".into(),
        reason: Some(reason.into()),
        prompt_row,
        body_end_row: end_row,
        draft: String::new(),
        candidate_text: String::new(),
        engine: cand_engine.to_string(),
    };
    if prompt_row < 0 || prompt_row as usize >= lines.len() {
        return fail("internal_blank", body_end_row);
    }
    let rule_re = rule_line_re();
    let end_kind = spec.body.end.as_str();
    let (content_end_row, result_end_row): (i32, i32) = if end_kind == "rule" {
        let top_ok = prompt_row > 0 && rule_re.is_match(&lines[(prompt_row - 1) as usize]);
        let bot_ok = body_end_row > prompt_row
            && (body_end_row as usize) < lines.len()
            && rule_re.is_match(&lines[body_end_row as usize]);
        if body_end_row > prompt_row && has_history_marker_in_box(lines, prompt_row, body_end_row) {
            return fail("history_marker_in_box", body_end_row);
        }
        if !top_ok || !bot_ok {
            return fail("missing_double_rule", body_end_row);
        }
        (body_end_row, body_end_row)
    } else if end_kind == "box-close" {
        let end_re = regex::Regex::new(&spec.body.end_pattern).ok();
        let bot_ok = end_re.as_ref().is_some_and(|re| {
            body_end_row > prompt_row
                && (body_end_row as usize) < lines.len()
                && re.is_match(&lines[body_end_row as usize])
        });
        let top_re = regex::Regex::new(r"^\s*╭[─┬━]+╮\s*$").expect("static regex");
        let side_re = regex::Regex::new(r"^\s*│").expect("static regex");
        let mut top_ok = false;
        let mut r = prompt_row - 1;
        while r >= 0 {
            if top_re.is_match(&lines[r as usize]) {
                top_ok = true;
                break;
            }
            if side_re.is_match(&lines[r as usize]) {
                r -= 1;
                continue;
            }
            break;
        }
        if body_end_row > prompt_row && has_history_marker_in_box(lines, prompt_row, body_end_row) {
            return fail("history_marker_in_box", body_end_row);
        }
        if !top_ok || !bot_ok {
            return fail("internal_blank", body_end_row);
        }
        (body_end_row, body_end_row)
    } else if end_kind == "blank" {
        let footer_res: Vec<regex::Regex> = spec
            .body
            .footer_patterns
            .iter()
            .filter_map(|p| regex::Regex::new(p).ok())
            .collect();
        if footer_res.is_empty() {
            return fail("internal_blank", -1);
        }
        let mut bot = lines.len() as i32 - 1;
        while bot > prompt_row && is_blank_line(&lines[bot as usize]) {
            bot -= 1;
        }
        let mut footer_start = bot + 1;
        let mut footer_count = 0i32;
        while footer_start - 1 > prompt_row
            && footer_res
                .iter()
                .any(|re| re.is_match(&lines[(footer_start - 1) as usize]))
        {
            footer_start -= 1;
            footer_count += 1;
        }
        if footer_count < 1 || footer_start <= prompt_row {
            return fail("internal_blank", -1);
        }
        if has_history_marker_in_box(lines, prompt_row, footer_start) {
            return fail("history_marker_in_box", footer_start);
        }
        let result_end = if is_blank_line(&lines[(footer_start - 1) as usize]) {
            footer_start - 1
        } else {
            footer_start
        };
        (footer_start, result_end)
    } else {
        return fail("internal_blank", body_end_row);
    };

    let raw = &lines[(prompt_row + 1) as usize..content_end_row.max(0) as usize];
    let mut last_content: i32 = -1;
    for (idx, row) in raw.iter().enumerate() {
        if !is_blank_line(row) {
            last_content = idx as i32;
        }
    }
    let cont_re = regex::Regex::new(&spec.body.continuation).ok();
    let empty_side_re = regex::Regex::new(r"^\s*│\s*│\s*$").expect("static regex");
    let mut body_rows: Vec<String> = Vec::new();
    if last_content >= 0 {
        for row in raw.iter().take(last_content as usize + 1) {
            if is_blank_line(row) {
                body_rows.push(String::new());
                continue;
            }
            if end_kind == "box-close" && empty_side_re.is_match(row) {
                body_rows.push(String::new());
                continue;
            }
            let cont_ok = cont_re.as_ref().is_some_and(|re| re.is_match(row));
            if !cont_ok {
                return fail("unexpected_body_line", result_end_row);
            }
            body_rows.push(strip_input_body_line(row, spec));
        }
    }
    if body_rows.len() > spec.body.max_rows {
        return fail("too_many_rows", result_end_row);
    }
    let prompt_rest = extract_prompt_rest(&lines[prompt_row as usize], spec);
    let mut parts = vec![prompt_rest];
    parts.extend(body_rows);
    let body_text = parts.join("\n").trim_end().to_string();
    classify_draft_text(&body_text, spec, prompt_row, result_end_row, cand_engine)
}

fn evaluate_screen_for_engine(
    plain: &str,
    lines: &[String],
    cand_engine: &str,
    allow_loose_pi: bool,
    spec: &InputSpec,
) -> InspectResult {
    let loc = lib::locate_input(plain, spec);
    let prompt_row = loc.prompt_row.unwrap_or(-1);
    let body_end_row = loc.body_end_row.unwrap_or(-1);
    let require_double_rule =
        cand_engine == "agy" || cand_engine == "omp" || (!allow_loose_pi && cand_engine == "pi");
    if require_double_rule && loc.state == "draft" {
        let rule_re = rule_line_re();
        let top_ok = prompt_row > 0 && rule_re.is_match(&lines[(prompt_row - 1) as usize]);
        let bot_ok = body_end_row >= 0
            && (body_end_row as usize) < lines.len()
            && rule_re.is_match(&lines[body_end_row as usize]);
        if !top_ok || !bot_ok {
            return InspectResult {
                state: "ambiguous".into(),
                reason: Some("missing_double_rule".into()),
                prompt_row,
                body_end_row,
                draft: String::new(),
                candidate_text: String::new(),
                engine: cand_engine.to_string(),
            };
        }
    }
    if prompt_row >= 0
        && body_end_row > prompt_row
        && has_history_marker_in_box(lines, prompt_row, body_end_row)
    {
        return InspectResult {
            state: "ambiguous".into(),
            reason: Some("history_marker_in_box".into()),
            prompt_row,
            body_end_row,
            draft: String::new(),
            candidate_text: String::new(),
            engine: cand_engine.to_string(),
        };
    }
    if loc.state == "ambiguous" && loc.reason.as_deref() == Some("internal_blank") {
        return rescue_internal_blank_draft(lines, cand_engine, spec, prompt_row, body_end_row);
    }
    if loc.state == "placeholder" {
        let candidate = truncate_chars(loc.text.trim(), PROMPT_DRAFT_MAX_CHARS);
        return InspectResult {
            state: "placeholder".into(),
            reason: loc
                .reason
                .clone()
                .or_else(|| Some("placeholder_pattern".into())),
            prompt_row,
            body_end_row,
            draft: String::new(),
            candidate_text: candidate,
            engine: cand_engine.to_string(),
        };
    }
    if loc.state != "draft" {
        return InspectResult {
            state: loc.state.clone(),
            reason: loc.reason.clone(),
            prompt_row,
            body_end_row,
            draft: String::new(),
            candidate_text: String::new(),
            engine: cand_engine.to_string(),
        };
    }
    classify_draft_text(&loc.text, spec, prompt_row, body_end_row, cand_engine)
}

fn continuation_depth(raw_spec: &Value) -> usize {
    let src = raw_spec
        .pointer("/input/body/continuation")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(open) = src.find('{') else {
        return 0;
    };
    let digits: String = src[open + 1..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().unwrap_or(0)
}

/// Engines with configured prompt glyphs, deeper continuations first
/// (I-215 probe order; JS `promptProbeEngines`).
fn prompt_probe_engines() -> Vec<String> {
    let Some(raw) = lib::raw_engines_value() else {
        return Vec::new();
    };
    let Some(map) = raw
        .get("engines")
        .and_then(Value::as_object)
        .or_else(|| raw.as_object())
    else {
        return Vec::new();
    };
    let mut entries: Vec<(String, usize)> = map
        .iter()
        .filter(|(_, spec)| {
            spec.pointer("/input/prompt/glyphs")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty())
        })
        .map(|(id, spec)| (id.clone(), continuation_depth(spec)))
        .collect();
    // Stable descending sort keeps registry order within equal depth.
    entries.sort_by(|a, b| b.1.cmp(&a.1));
    entries.into_iter().map(|(id, _)| id).collect()
}

fn normalize_draft_engine(engine: &str) -> String {
    let e = engine.trim().to_lowercase();
    match e.as_str() {
        "antigravity" => "agy".to_string(),
        "kimi-code" => "kimi".to_string(),
        other => other.to_string(),
    }
}

/// Screens input-box draft state (JS `inspectPromptDraftFromScreen`):
/// explicit configured engines evaluate directly; unknown engines probe
/// bottom-most prompt rows across the glyph-configured registry. Never
/// fabricates a draft: unrecognized ⇒ `ambiguous` with empty draft.
pub fn inspect_prompt_draft_from_screen(screen_text: &str, engine: &str) -> InspectResult {
    let plain = hc::strip_ansi(screen_text);
    let lines: Vec<String> = plain.split('\n').map(str::to_string).collect();
    let norm = normalize_draft_engine(engine);
    if !norm.is_empty() && !lib::engine_glyphs(&norm).is_empty() {
        let spec = lib::get_input_spec(&norm);
        return evaluate_screen_for_engine(&plain, &lines, &norm, true, &spec);
    }
    let candidates: Vec<InspectResult> = prompt_probe_engines()
        .iter()
        .map(|cand| {
            evaluate_screen_for_engine(&plain, &lines, cand, false, &lib::get_input_spec(cand))
        })
        .collect();
    let with_prompt: Vec<&InspectResult> =
        candidates.iter().filter(|c| c.prompt_row >= 0).collect();
    if with_prompt.is_empty() {
        return InspectResult {
            state: "ambiguous".into(),
            reason: Some("no_prompt".into()),
            prompt_row: -1,
            body_end_row: -1,
            draft: String::new(),
            candidate_text: String::new(),
            engine: String::new(),
        };
    }
    let max_row = with_prompt.iter().map(|c| c.prompt_row).max().unwrap_or(-1);
    let at_bottom: Vec<&InspectResult> = with_prompt
        .iter()
        .copied()
        .filter(|c| c.prompt_row == max_row)
        .collect();
    if let Some(non_draft) = at_bottom.iter().find(|c| {
        c.state == "ready" || c.state == "placeholder" || c.reason.as_deref() == Some("menu")
    }) {
        return (*non_draft).clone();
    }
    if let Some(draft_hit) = at_bottom.iter().find(|c| c.state == "draft") {
        return (*draft_hit).clone();
    }
    at_bottom
        .first()
        .map(|c| (*c).clone())
        .unwrap_or_else(|| InspectResult {
            state: "ambiguous".into(),
            reason: Some("no_prompt".into()),
            prompt_row: -1,
            body_end_row: -1,
            draft: String::new(),
            candidate_text: String::new(),
            engine: String::new(),
        })
}

/// `hc get` status decision (JS `parseTerminalStatusDecision`).
#[derive(Debug, Clone, PartialEq)]
pub struct TerminalStatusDecision {
    /// Whether the terminal is live and 7501-ready.
    pub ok: bool,
    /// Failure reason when not ok.
    pub reason: Option<String>,
    /// Parsed terminal object on success.
    pub term_obj: Option<Value>,
    /// Decided status object on success.
    pub status: Option<Value>,
}

/// Parses `hc get` output and decides 7501 readiness (non-live/missing/
/// blocked/error are all `ok: false`).
pub fn parse_terminal_status_decision(
    hc_result: &HcResult,
    engine: &str,
) -> TerminalStatusDecision {
    if hc_result.error.is_some() || hc_result.status != 0 {
        return TerminalStatusDecision {
            ok: false,
            reason: Some("hc_get_failed".into()),
            term_obj: None,
            status: None,
        };
    }
    let term_obj: Value = match serde_json::from_str(&hc_result.out) {
        Ok(v) => v,
        Err(_) => {
            return TerminalStatusDecision {
                ok: false,
                reason: Some("hc_get_bad_json".into()),
                term_obj: None,
                status: None,
            };
        }
    };
    if !term_obj.is_object() || term_obj.get("error").is_some_and(|e| !e.is_null()) {
        return TerminalStatusDecision {
            ok: false,
            reason: Some("terminal_absent".into()),
            term_obj: None,
            status: None,
        };
    }
    let spec = lib::get_input_spec(&normalize_draft_engine(engine));
    let decided = lib::decide_status(&term_obj, &spec);
    if decided.state != "ready" {
        return TerminalStatusDecision {
            ok: false,
            reason: decided.reason.or_else(|| Some("status_hold".into())),
            term_obj: None,
            status: None,
        };
    }
    TerminalStatusDecision {
        ok: true,
        reason: None,
        term_obj: Some(term_obj),
        status: decided.status,
    }
}

/// `unwrap_hc_read_screen_text` result.
#[derive(Debug, Clone, PartialEq)]
pub struct UnwrapReadResult {
    /// Whether the envelope unwrapped successfully.
    pub ok: bool,
    /// `read_failed` | `read_incomplete` on failure.
    pub reason: Option<String>,
    /// Screen text on success.
    pub text: String,
}

/// Unwraps `hc read` plain text or `{text, complete}` envelopes (JS
/// `unwrapHcReadScreenText`): incomplete/error envelopes never pass.
pub fn unwrap_hc_read_screen_text(raw_out: &str) -> UnwrapReadResult {
    let s = raw_out;
    if s.trim_start().starts_with('{')
        && let Ok(j) = serde_json::from_str::<Value>(s)
        && j.is_object()
    {
        if j.get("error").is_some_and(|e| !e.is_null()) {
            return UnwrapReadResult {
                ok: false,
                reason: Some("read_failed".into()),
                text: String::new(),
            };
        }
        if j.get("complete").and_then(Value::as_bool) == Some(false) {
            return UnwrapReadResult {
                ok: false,
                reason: Some("read_incomplete".into()),
                text: String::new(),
            };
        }
        if let Some(t) = j.get("text").and_then(Value::as_str) {
            return UnwrapReadResult {
                ok: true,
                reason: None,
                text: t.to_string(),
            };
        }
    }
    UnwrapReadResult {
        ok: true,
        reason: None,
        text: s.to_string(),
    }
}

/// Extracts the unsent TUI draft from screen text (JS
/// `extractPromptDraftFromScreen`): non-draft states yield `""`.
pub fn extract_prompt_draft_from_screen(screen_text: &str, engine: &str) -> String {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        inspect_prompt_draft_from_screen(screen_text, engine)
    })) {
        Ok(res) if res.state == "draft" => res.draft,
        _ => String::new(),
    }
}

// ---------------------------------------------------------------------------
// Stashed draft files (atomic 0600, no-overwrite)
// ---------------------------------------------------------------------------

fn rand_suffix() -> String {
    let mut buf = [0u8; 8];
    let n = match std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut buf)) {
        Ok(()) => u64::from_le_bytes(buf),
        Err(_) => (hc::now_ms() as u64) ^ ((std::process::id() as u64) << 32),
    };
    format!("{n:016x}")
}

/// Atomically stashes a draft (JS `writeStashedDraft`): non-blank text only,
/// same-dir temp file + `0600` + rename; an existing non-empty stash is
/// never overwritten. Any failure removes the temp file and returns `false`.
pub fn write_stashed_draft(stash_path: &Path, text: &str) -> bool {
    if text.trim().is_empty() || stash_path.as_os_str().is_empty() {
        return false;
    }
    let tmp = PathBuf::from(format!(
        "{}.tmp-{}-{}",
        stash_path.display(),
        std::process::id(),
        &rand_suffix()[..8]
    ));
    let attempt = || -> Result<(), ()> {
        // Read raw bytes so a corrupted (non-UTF-8) non-empty stash is never
        // mistaken for missing and overwritten.
        if let Ok(existing) = std::fs::read(stash_path)
            && !String::from_utf8_lossy(&existing).trim().is_empty()
        {
            return Err(());
        }
        if let Some(parent) = stash_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|_| ())?;
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp).map_err(|_| ())?;
        f.write_all(text.as_bytes()).map_err(|_| ())?;
        drop(f);
        #[cfg(unix)]
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600)).map_err(|_| ())?;
        std::fs::rename(&tmp, stash_path).map_err(|_| ())?;
        Ok(())
    };
    if attempt().is_ok() {
        true
    } else {
        let _ = std::fs::remove_file(&tmp);
        false
    }
}

/// Reads a stashed draft verbatim (JS `readStashedDraft`): missing/blank ⇒ `""`.
/// Corrupted (non-UTF-8) bytes are lossy-decoded (bad bytes become U+FFFD)
/// instead of treating the file as missing/empty, matching Node's `utf8`
/// read replacement behaviour.
pub fn read_stashed_draft(stash_path: &Path) -> String {
    match std::fs::read(stash_path) {
        Ok(bytes) => {
            let s = String::from_utf8_lossy(&bytes).into_owned();
            if s.trim().is_empty() {
                String::new()
            } else {
                s
            }
        }
        Err(_) => String::new(),
    }
}

/// Deletes a stashed draft (JS `clearStashedDraft`); reports real deletion.
pub fn clear_stashed_draft(stash_path: &Path) -> bool {
    std::fs::remove_file(stash_path).is_ok()
}

// ---------------------------------------------------------------------------
// Capture + clear combo (sync + async)
// ---------------------------------------------------------------------------

struct CapturePlan {
    state: String,
    draft: String,
    candidate_text: String,
    stashed: bool,
    can_clear: bool,
    reason: Option<String>,
}

fn resolve_capture_clear_plan(
    read_out: &str,
    engine: &str,
    stash_path: Option<&Path>,
    log_reason: &dyn Fn(&str),
) -> CapturePlan {
    let unwrapped = unwrap_hc_read_screen_text(read_out);
    if !unwrapped.ok {
        let reason = unwrapped
            .reason
            .clone()
            .unwrap_or_else(|| "read_failed".into());
        log_reason(&reason);
        return CapturePlan {
            state: "ambiguous".into(),
            draft: String::new(),
            candidate_text: String::new(),
            stashed: false,
            can_clear: false,
            reason: Some(reason),
        };
    }
    let inspected = inspect_prompt_draft_from_screen(&unwrapped.text, engine);
    if inspected.state == "draft" {
        let draft = inspected.draft.clone();
        let stashed =
            !draft.is_empty() && stash_path.is_some_and(|p| write_stashed_draft(p, &draft));
        if stashed {
            return CapturePlan {
                state: "draft".into(),
                draft: draft.clone(),
                candidate_text: draft,
                stashed: true,
                can_clear: true,
                reason: None,
            };
        }
        let reason = if stash_path.is_some() {
            "stash_failed"
        } else {
            "stash_path_missing"
        };
        log_reason(reason);
        return CapturePlan {
            state: "draft".into(),
            draft: draft.clone(),
            candidate_text: draft,
            stashed: false,
            can_clear: false,
            reason: Some(reason.into()),
        };
    }
    if inspected.state == "placeholder" {
        let candidate = truncate_chars(inspected.candidate_text.trim(), PROMPT_DRAFT_MAX_CHARS);
        if candidate.is_empty() {
            return CapturePlan {
                state: "ready".into(),
                draft: String::new(),
                candidate_text: String::new(),
                stashed: false,
                can_clear: true,
                reason: None,
            };
        }
        let stashed = stash_path.is_some_and(|p| write_stashed_draft(p, &candidate));
        if stashed {
            return CapturePlan {
                state: "placeholder".into(),
                draft: String::new(),
                candidate_text: candidate,
                stashed: true,
                can_clear: true,
                reason: None,
            };
        }
        let reason = if stash_path.is_some() {
            "stash_failed"
        } else {
            "stash_path_missing"
        };
        log_reason(reason);
        return CapturePlan {
            state: "placeholder".into(),
            draft: String::new(),
            candidate_text: candidate,
            stashed: false,
            can_clear: false,
            reason: Some(reason.into()),
        };
    }
    if inspected.state == "ready" {
        return CapturePlan {
            state: "ready".into(),
            draft: String::new(),
            candidate_text: String::new(),
            stashed: false,
            can_clear: true,
            reason: None,
        };
    }
    let reason = inspected
        .reason
        .clone()
        .unwrap_or_else(|| "ambiguous".into());
    log_reason(&reason);
    CapturePlan {
        state: "ambiguous".into(),
        draft: String::new(),
        candidate_text: String::new(),
        stashed: false,
        can_clear: false,
        reason: Some(reason),
    }
}

fn verify_placeholder_after_clear(
    reread: Option<&HcResult>,
    engine: &str,
    candidate_text: &str,
    stash_path: Option<&Path>,
) -> (String, bool) {
    let read_ok = reread.is_some_and(|r| r.error.is_none() && r.status == 0);
    if read_ok {
        let unwrapped = unwrap_hc_read_screen_text(reread.map(|r| r.out.as_str()).unwrap_or(""));
        if unwrapped.ok {
            let after = inspect_prompt_draft_from_screen(&unwrapped.text, engine);
            if after.state == "placeholder"
                && lib::normalize_placeholder_text(&after.candidate_text)
                    == lib::normalize_placeholder_text(candidate_text)
            {
                if let Some(p) = stash_path {
                    let _ = clear_stashed_draft(p);
                }
                return (String::new(), false);
            }
        }
    }
    (candidate_text.to_string(), true)
}

/// `capture_and_clear_terminal_draft` options (sync version).
#[derive(Default)]
pub struct CaptureOpts<'a> {
    /// Engine hint for screen inspection.
    pub engine: &'a str,
    /// Stash destination (required to clear any content).
    pub stash_path: Option<&'a Path>,
    /// Clear mode (`tui` is the JS sync default).
    pub mode: &'a str,
    /// Shell pid for the reset hook.
    pub shell_pid: Option<u32>,
    /// Skip clear keys (shell mode).
    pub skip_keys: bool,
    /// Optional reset hook.
    pub reset: Option<&'a dyn Fn(u32)>,
    /// Optional reason logger (JS `onLog`, panic-isolated).
    pub on_log: Option<&'a dyn Fn(&str)>,
}

/// Sync capture+clear result (JS `{ draft, stashed, cleared, reason }`).
#[derive(Debug, Clone, PartialEq)]
pub struct CaptureResult {
    /// Captured draft (or kept placeholder candidate).
    pub draft: String,
    /// Whether the draft is safely stashed.
    pub stashed: bool,
    /// Clearkeys result (`None` when nothing was cleared / keys skipped).
    pub cleared: Option<HcResult>,
    /// Machine reason when nothing could be safely cleared.
    pub reason: Option<String>,
}

/// Capture + clear (JS `captureAndClearTerminalDraft`, sync): 7501 gate →
/// read → inspect → stash-before-clear only; read/ambiguous/unstashed
/// never sends clear keys.
pub fn capture_and_clear_terminal_draft(
    runner: &dyn HcRunner,
    term: &str,
    opts: &CaptureOpts<'_>,
) -> CaptureResult {
    let log_reason = |code: &str| {
        if let Some(on_log) = opts.on_log
            && !code.is_empty()
        {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                on_log(code);
            }));
        }
    };
    let engine = opts.engine;
    let mut state = "ambiguous".to_string();
    let mut draft = String::new();
    let mut candidate_text = String::new();
    let mut stashed = false;
    let mut cleared: Option<HcResult> = None;
    let reason: Option<String>;
    let mut can_clear = false;

    let get_res = runner.hc(&["get".to_string(), term.to_string()], 5_000);
    let status = parse_terminal_status_decision(&get_res, engine);
    if !status.ok {
        reason = status.reason.clone();
        if let Some(r) = &reason {
            log_reason(r);
        }
    } else {
        let r = runner.hc(&["read".to_string(), term.to_string()], 8_000);
        if r.error.is_some() || r.status != 0 {
            reason = Some("read_failed".into());
            log_reason("read_failed");
        } else {
            let plan = resolve_capture_clear_plan(&r.out, engine, opts.stash_path, &log_reason);
            state = plan.state;
            draft = plan.draft;
            candidate_text = plan.candidate_text;
            stashed = plan.stashed;
            can_clear = plan.can_clear;
            reason = plan.reason;
        }
    }
    if can_clear {
        let mode = if opts.mode.is_empty() {
            "tui"
        } else {
            opts.mode
        };
        cleared = clear_terminal_draft(
            runner,
            term,
            &ClearDraftOpts {
                mode,
                shell_pid: opts.shell_pid,
                skip_keys: opts.skip_keys,
                reset: opts.reset,
            },
        );
        if state == "placeholder" && stashed {
            let did_clear = !opts.skip_keys
                && cleared
                    .as_ref()
                    .is_some_and(|c| c.error.is_none() && c.status == 0);
            if !did_clear {
                draft = candidate_text.clone();
            } else {
                let reread = runner.hc(&["read".to_string(), term.to_string()], 8_000);
                let (d, s) = verify_placeholder_after_clear(
                    Some(&reread),
                    engine,
                    &candidate_text,
                    opts.stash_path,
                );
                draft = d;
                stashed = s;
            }
        }
    }
    CaptureResult {
        draft,
        stashed,
        cleared,
        reason,
    }
}

/// Async capture+clear result (JS async shape: `cleared` is a bool).
#[derive(Debug, Clone, PartialEq)]
pub struct CaptureAsyncResult {
    /// Captured draft (or kept placeholder candidate).
    pub draft: String,
    /// Whether the draft is safely stashed.
    pub stashed: bool,
    /// Whether `ctrl+u` landed.
    pub cleared: bool,
    /// Machine reason when nothing could be safely cleared.
    pub reason: Option<String>,
}

/// Capture + clear (JS `captureAndClearTerminalDraftAsync`): same plan,
/// always `keys ctrl+u` (10 s) on the blocking pool; never blocks the
/// executor, never throws. The `onLog` hook is sync-only (see
/// [`capture_and_clear_terminal_draft`]).
pub async fn capture_and_clear_terminal_draft_async<R>(
    runner: R,
    term: &str,
    engine: &str,
    stash_path: Option<PathBuf>,
) -> CaptureAsyncResult
where
    R: HcRunner + Send + 'static,
{
    let term = term.to_string();
    let engine = engine.to_string();
    let joined = tokio::task::spawn_blocking(move || {
        let noop = |_code: &str| {};
        let mut state = "ambiguous".to_string();
        let mut draft = String::new();
        let mut candidate_text = String::new();
        let mut stashed = false;
        let mut cleared = false;
        let reason: Option<String>;
        let mut can_clear = false;
        let get_res = runner.hc(&["get".to_string(), term.clone()], 5_000);
        let status = parse_terminal_status_decision(&get_res, &engine);
        if !status.ok {
            reason = status.reason.clone();
        } else {
            let r = runner.hc(&["read".to_string(), term.clone()], 8_000);
            if r.error.is_some() || r.status != 0 {
                reason = Some("read_failed".into());
            } else {
                let plan =
                    resolve_capture_clear_plan(&r.out, &engine, stash_path.as_deref(), &noop);
                state = plan.state;
                draft = plan.draft;
                candidate_text = plan.candidate_text;
                stashed = plan.stashed;
                can_clear = plan.can_clear;
                reason = plan.reason;
            }
        }
        if can_clear {
            let k = runner.hc(
                &["keys".to_string(), term.clone(), "ctrl+u".to_string()],
                10_000,
            );
            cleared = k.error.is_none() && k.status == 0;
            if state == "placeholder" && stashed {
                if !cleared {
                    draft = candidate_text.clone();
                } else {
                    let reread = runner.hc(&["read".to_string(), term.clone()], 8_000);
                    let (d, s) = verify_placeholder_after_clear(
                        Some(&reread),
                        &engine,
                        &candidate_text,
                        stash_path.as_deref(),
                    );
                    draft = d;
                    stashed = s;
                }
            }
        }
        CaptureAsyncResult {
            draft,
            stashed,
            cleared,
            reason,
        }
    })
    .await;
    joined.unwrap_or_else(|_| CaptureAsyncResult {
        draft: String::new(),
        stashed: false,
        cleared: false,
        reason: Some("task_failed".into()),
    })
}

// ---------------------------------------------------------------------------
// pasteTextNoEnter (framed bracketed paste, never Enter)
// ---------------------------------------------------------------------------

/// Paste outcome (JS `{ ok, skipped?, reason?, error?, bytes?, cols?, rows? }`).
#[derive(Debug, Clone, PartialEq)]
pub struct PasteOutcome {
    /// Whether the paste landed.
    pub ok: bool,
    /// Whether nothing was attempted (empty / mock-env guard).
    pub skipped: bool,
    /// Skip reason (`empty` / `mock_hc_env`).
    pub reason: Option<String>,
    /// Failure message.
    pub error: Option<String>,
    /// Cleaned payload byte length on success.
    pub bytes: usize,
    /// Terminal cols observed.
    pub cols: u32,
    /// Terminal rows observed.
    pub rows: u32,
}

impl PasteOutcome {
    fn failed(error: impl Into<String>) -> Self {
        Self {
            ok: false,
            skipped: false,
            reason: None,
            error: Some(error.into()),
            bytes: 0,
            cols: 0,
            rows: 0,
        }
    }
    fn skipped(reason: &str) -> Self {
        Self {
            ok: false,
            skipped: true,
            reason: Some(reason.into()),
            error: None,
            bytes: 0,
            cols: 0,
            rows: 0,
        }
    }
}

/// `paste_text_no_enter` options (sync core; JS `opts`).
#[derive(Default)]
pub struct PasteOpts<'a> {
    /// Explicit framed socket path (bypasses the mock-env guard).
    pub socket_path: Option<&'a Path>,
    /// Overall timeout (`0` ⇒ 5000 ms, JS `Number(...) || 5000`).
    pub timeout_ms: u64,
    /// Post-paste settle (`0` ⇒ 120 ms).
    pub settle_ms: u64,
    /// Injected native paste (tests / alternate transports): receives the
    /// cleaned text; panics become `{ ok: false, error }` like JS try/catch.
    pub paste_fn: Option<PasteFn<'a>>,
}

/// Optional injected paste callback signature for [`PasteOpts`].
pub type PasteFn<'a> = &'a dyn Fn(&str, &str) -> PasteOutcome;

/// Cleans paste text (JS inline): strip every ESC, CRLF/CR normalize to LF
/// (a bare CR must never submit).
pub fn clean_paste_text(text: &str) -> String {
    text.replace('\u{1b}', "")
        .replace("\r\n", "\n")
        .replace('\r', "\n")
}

/// Bracketed paste without Enter (JS `pasteTextNoEnter`, sync core):
/// `hello{framed}` → `terminal.get` (size read-only, 120×36 fallback) →
/// `terminal.attach{observe:false}` → one `ESC[200~…ESC[201~` KIND_DATA
/// frame → settle → KIND_CLOSE. Never appends CR/Enter; socket always closes.
pub fn paste_text_no_enter_sync(term: &str, text: &str, opts: &PasteOpts<'_>) -> PasteOutcome {
    let clean = clean_paste_text(text);
    if clean.trim().is_empty() {
        return PasteOutcome::skipped("empty");
    }
    if let Some(paste_fn) = opts.paste_fn {
        let term_owned = term.to_string();
        let clean_owned = clean.clone();
        return match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            paste_fn(&term_owned, &clean_owned)
        })) {
            Ok(o) => o,
            Err(payload) => {
                let msg = if let Some(s) = payload.downcast_ref::<String>() {
                    s.clone()
                } else if let Some(s) = payload.downcast_ref::<&str>() {
                    (*s).to_string()
                } else {
                    "paste_fn panicked".to_string()
                };
                PasteOutcome::failed(msg)
            }
        };
    }
    let hc_bin_set = std::env::var("HC_BIN")
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false);
    if hc_bin_set && opts.socket_path.is_none() {
        return PasteOutcome::skipped("mock_hc_env");
    }
    let sock_path: PathBuf = opts
        .socket_path
        .map(Path::to_path_buf)
        .unwrap_or_else(herdr::default_framed_socket_path);
    let timeout_ms = if opts.timeout_ms == 0 {
        5_000
    } else {
        opts.timeout_ms
    };
    let settle_ms = if opts.settle_ms == 0 {
        120
    } else {
        opts.settle_ms
    };
    let paste_bytes = clean.len();
    let mut stream = match UnixStream::connect(&sock_path) {
        Ok(s) => s,
        Err(e) => return PasteOutcome::failed(format!("paste[connect]: {e}")),
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(1_000)));
    let start = Instant::now();
    let deadline = start + Duration::from_millis(timeout_ms);
    let hello = serde_json::json!({
        "jsonrpc": "2.0", "id": 0, "method": "hello", "params": { "framed": true },
    });
    if let Err(e) = stream.write_all(format!("{hello}\n").as_bytes()) {
        return PasteOutcome::failed(format!("paste[hello]: {e}"));
    }
    let mut stage = PasteStage::Hello;
    let mut parser = herdr::FrameParser::new(16 * 1024 * 1024);
    let mut hello_buf: Vec<u8> = Vec::new();
    let mut channel: Option<u32> = None;
    let (mut cols, mut rows) = (120u32, 36u32);
    let mut settle_at: Option<Instant> = None;
    let mut chunk = [0u8; 16_384];
    let timeout_outcome = |st: PasteStage| {
        PasteOutcome::failed(format!(
            "paste[{}]: pasteTextNoEnter 超时（{timeout_ms}ms）",
            st.as_str()
        ))
    };

    loop {
        if Instant::now() >= deadline {
            return timeout_outcome(stage);
        }
        if stage == PasteStage::Settle
            && let Some(at) = settle_at
            && Instant::now() >= at
        {
            if let Some(ch) = channel {
                let _ = stream.write_all(&herdr::encode_frame(ch, KIND_CLOSE, &[]));
            }
            let _ = stream.shutdown(std::net::Shutdown::Write);
            stage = PasteStage::Closing;
        }
        match stream.read(&mut chunk) {
            Ok(0) => {
                if stage == PasteStage::Closing {
                    return PasteOutcome {
                        ok: true,
                        skipped: false,
                        reason: None,
                        error: None,
                        bytes: paste_bytes,
                        cols,
                        rows,
                    };
                }
                return PasteOutcome::failed(format!(
                    "paste[{}]: herdr-core socket 已关闭",
                    stage.as_str()
                ));
            }
            Ok(n) => {
                let data = chunk[..n].to_vec();
                if stage == PasteStage::Hello {
                    hello_buf.extend_from_slice(&data);
                    let Some(nl) = hello_buf.iter().position(|&b| b == b'\n') else {
                        continue;
                    };
                    let line = String::from_utf8_lossy(&hello_buf[..nl]).trim().to_string();
                    let rest: Vec<u8> = hello_buf[nl + 1..].to_vec();
                    hello_buf.clear();
                    let msg: Value = match serde_json::from_str(&line) {
                        Ok(v) => v,
                        Err(_) => {
                            return PasteOutcome::failed("paste[hello]: 响应非 JSON".to_string());
                        }
                    };
                    if let Some(err) = msg.get("error").filter(|e| !e.is_null()) {
                        let m = err
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("rpc error");
                        return PasteOutcome::failed(format!("paste[hello]: {m}"));
                    }
                    if msg.pointer("/result/framed").and_then(Value::as_bool) != Some(true) {
                        return PasteOutcome::failed(
                            "paste[hello]: herdr-core 未启用 framed 协议".to_string(),
                        );
                    }
                    stage = PasteStage::Get;
                    let req = serde_json::json!({
                        "jsonrpc": "2.0", "id": 1, "method": "terminal.get",
                        "params": { "terminal": term },
                    });
                    if let Err(e) = stream.write_all(&herdr::encode_frame(
                        0,
                        KIND_DATA,
                        format!("{req}").as_bytes(),
                    )) {
                        return PasteOutcome::failed(format!("paste[terminal.get]: {e}"));
                    }
                    if !rest.is_empty() {
                        let frames = match parser.feed(&rest) {
                            Ok(fr) => fr,
                            Err(e) => {
                                return PasteOutcome::failed(format!(
                                    "paste[{}]: {e}",
                                    stage.as_str()
                                ));
                            }
                        };
                        for fr in frames {
                            if fr.channel == 0
                                && fr.kind == KIND_DATA
                                && let Some(outcome) = handle_paste_frame(
                                    &mut stream,
                                    &fr,
                                    &mut stage,
                                    term,
                                    &clean,
                                    settle_ms,
                                    &mut cols,
                                    &mut rows,
                                    &mut channel,
                                    &mut settle_at,
                                )
                            {
                                return outcome;
                            }
                        }
                    }
                    continue;
                }
                let frames = match parser.feed(&data) {
                    Ok(fr) => fr,
                    Err(e) => {
                        return PasteOutcome::failed(format!("paste[{}]: {e}", stage.as_str()));
                    }
                };
                for fr in frames {
                    if fr.channel == 0
                        && fr.kind == KIND_DATA
                        && let Some(outcome) = handle_paste_frame(
                            &mut stream,
                            &fr,
                            &mut stage,
                            term,
                            &clean,
                            settle_ms,
                            &mut cols,
                            &mut rows,
                            &mut channel,
                            &mut settle_at,
                        )
                    {
                        return outcome;
                    }
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(e) => return PasteOutcome::failed(format!("paste[{}]: {e}", stage.as_str())),
        }
    }
}

/// Async bracketed paste (JS `pasteTextNoEnter`): blocking socket loop on
/// the blocking pool. `paste_fn` injection stays on the sync core.
pub async fn paste_text_no_enter(
    term: &str,
    text: &str,
    socket_path: Option<PathBuf>,
    timeout_ms: u64,
    settle_ms: u64,
) -> PasteOutcome {
    let term = term.to_string();
    let text = text.to_string();
    tokio::task::spawn_blocking(move || {
        paste_text_no_enter_sync(
            &term,
            &text,
            &PasteOpts {
                socket_path: socket_path.as_deref(),
                timeout_ms,
                settle_ms,
                paste_fn: None,
            },
        )
    })
    .await
    .unwrap_or_else(|e| PasteOutcome::failed(format!("paste task failed: {e}")))
}

#[derive(PartialEq, Clone, Copy)]
enum PasteStage {
    Hello,
    Get,
    Attach,
    Settle,
    Closing,
}

impl PasteStage {
    fn as_str(self) -> &'static str {
        match self {
            Self::Hello => "hello",
            Self::Get => "terminal.get",
            Self::Attach => "terminal.attach",
            Self::Settle => "settle",
            Self::Closing => "closing",
        }
    }
}

/// Handles one channel-0 RPC frame during paste; `Some(outcome)` finishes
/// early with failure (JS `onDataFrame`).
#[allow(clippy::too_many_arguments)]
fn handle_paste_frame(
    stream: &mut UnixStream,
    frame: &herdr::Frame,
    stage: &mut PasteStage,
    term: &str,
    clean: &str,
    settle_ms: u64,
    cols: &mut u32,
    rows: &mut u32,
    channel: &mut Option<u32>,
    settle_at: &mut Option<Instant>,
) -> Option<PasteOutcome> {
    let text = String::from_utf8_lossy(&frame.payload).into_owned();
    let label = stage.as_str();
    let msg: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(_) => return Some(PasteOutcome::failed(format!("paste[{label}]: 响应非 JSON"))),
    };
    if let Some(err) = msg.get("error").filter(|e| !e.is_null()) {
        let m = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("rpc error");
        return Some(PasteOutcome::failed(format!("paste[{label}]: {m}")));
    }
    if *stage == PasteStage::Get {
        let r = msg.get("result").cloned().unwrap_or(Value::Null);
        let num = |v: Option<&Value>| {
            v.and_then(Value::as_f64)
                .filter(|n| n.is_finite() && *n >= 1.0 && *n <= 0xffff as f64)
        };
        if let Some(c) = num(r.get("cols").or_else(|| r.pointer("/size/cols"))) {
            *cols = c.floor() as u32;
        }
        if let Some(w) = num(r.get("rows").or_else(|| r.pointer("/size/rows"))) {
            *rows = w.floor() as u32;
        }
        *stage = PasteStage::Attach;
        let req = serde_json::json!({
            "jsonrpc": "2.0", "id": 2, "method": "terminal.attach",
            "params": {
                "terminal": term, "observe": false, "history": 0,
                "resize_notifications": false, "cols": *cols, "rows": *rows,
            },
        });
        if let Err(e) = stream.write_all(&herdr::encode_frame(
            0,
            KIND_DATA,
            format!("{req}").as_bytes(),
        )) {
            return Some(PasteOutcome::failed(format!("paste[terminal.attach]: {e}")));
        }
        return None;
    }
    if *stage == PasteStage::Attach {
        let ch = msg
            .pointer("/result/channel")
            .and_then(Value::as_i64)
            .filter(|c| *c >= 0);
        let Some(ch) = ch else {
            return Some(PasteOutcome::failed(
                "paste[terminal.attach]: 响应缺少 channel".to_string(),
            ));
        };
        *channel = Some(ch as u32);
        let payload = format!("\u{1b}[200~{clean}\u{1b}[201~");
        if let Err(e) = stream.write_all(&herdr::encode_frame(
            ch as u32,
            KIND_DATA,
            payload.as_bytes(),
        )) {
            return Some(PasteOutcome::failed(format!("paste[settle]: {e}")));
        }
        *stage = PasteStage::Settle;
        *settle_at = Some(Instant::now() + Duration::from_millis(settle_ms));
    }
    None
}
