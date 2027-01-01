//! Stage 206-S1 (r3): Same-engine Blue-Green session rotation.
pub use super::blue_green_ops::{
    ROTATE_RUN_LABEL, ROTATE_STAGING_LABEL, cleanup_orphan_rotate_terminals,
    finish_committed_cutover_if_needed, is_roster_cutover_committed, make_rotate_run_tag,
    rebind_seat_term_references, reconcile_dead_worker_rotate_lock, recover_stale_rotate_lock,
    restore_old_term_identity_labels, restore_stashed_draft_after_complete,
    stop_terminal_guarded_checked, verify_iso_script_updated_before_delete_old,
};
use super::blue_green_ops::{PostCutoverParams, execute_committed_cutover_tail, str_field};
use super::surgery::{
    BuildRelaunchParams, ExecSurgeryOutcome, InstanceScript, ResolvedProfile,
    build_relaunch_command, capture_new_native_id, clear_active_surgery_state, get_engine_spec,
    is_target_engine_running, mark_active_session_mutated,
    record_seat_runtime_best_effort, resolve_instance_script, resolve_pane_launcher_default,
    resolve_session_transcript_path_default, rewrite_run_session_script_with_launch_prompt,
    worker_signal_abort_outcome, wrap_shell_reset_command,
};
use super::*;
use crate::traits::{TerminalIo, TerminalStartRequest};
use codinghub_mail::hc::HcResult as MailHcResult;
use codinghub_mail::pty_lock::PasteOutcome as MailPasteOutcome;
use codinghub_mail::steps::screen::{ScreenPair, ScreenTransport, read_plain_text, read_screen_pair};
use codinghub_mail::steps::stash::{stash_draft, update_stash_meta};
use codinghub_project::roster_cutover::{RosterCutoverParams, commit_roster_cutover_with_env};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const INHERITED_SPACE_TAB_LABELS: &[&str] = &[
    "herdr.space", "ovis.workspace", "herdr.tab", "ovis.tab", "codinghub.dir", "codinghub.project",
    "codinghub.engine", "codinghub.agy_home", "agent_panel.managed", "agent_panel.profile_id",
    "agent_panel.profile_name", "agent_panel.agent", "agent_panel.account_home", "agent_panel.instance_dir",
];
pub(crate) const SEAT_SESSION_LABELS: &[&str] = &[
    "codinghub.seat", "seat", "codinghub.role", "agent_panel.seat", "agent_panel.session_id", "codinghub.nativeId",
];

pub struct BlueGreenCtx<'a> {
    pub root: &'a Path, pub role: &'a str, pub old_term: &'a str, pub engine: &'a str, pub launch_engine: &'a str,
    pub explicit_agent_choice: bool, pub old_native_id: Option<&'a str>, pub prior_native_id: Option<&'a str>,
    pub g0: &'a RotateTermObs, pub extra_args: &'a [String], pub full_access: bool, pub disable_native: bool,
    pub first_sentence: &'a str, pub rotate_id: &'a str, pub handoff_dir: &'a Path, pub switch_start_ms: i64,
    pub pre_existing_ids: Option<&'a HashSet<String>>, pub target_profile_id: &'a str,
    pub resolved_profile: Option<&'a ResolvedProfile>, pub deps: &'a RotateDeps, pub on_log: &'a LogFn,
}

pub fn build_staging_term_name(role: &str, rotate_id: &str) -> String {
    let (mut slug, mut prev_dash) = (String::new(), false);
    for ch in role.trim().to_ascii_lowercase().chars() {
        if ch.is_ascii_alphanumeric() { slug.push(ch); prev_dash = false; }
        else if !prev_dash && !slug.is_empty() { slug.push('-'); prev_dash = true; }
    }
    while slug.ends_with('-') { slug.pop(); }
    if slug.is_empty() { slug.push_str("seat"); }
    let hex: String = rotate_id.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_lowercase()).collect();
    let suffix = if hex.len() >= 6 { hex[hex.len() - 6..].to_string() } else { format!("{:0>6}", hex) };
    let mut clipped: String = slug.chars().take(31usize.saturating_sub(2 + suffix.len())).collect();
    while clipped.ends_with('-') { clipped.pop(); }
    if clipped.is_empty() { clipped.push_str("seat"); }
    format!("{clipped}-r{suffix}")
}

fn screen_tail_lines(screen: &str, max_lines: usize) -> String {
    let plain = strip_ansi(screen);
    let lines: Vec<&str> = plain.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    lines[lines.len().saturating_sub(max_lines)..].join(" | ")
}

pub fn is_trust_prompt_screen(screen: &str) -> bool {
    let lower = strip_ansi(screen).to_ascii_lowercase();
    ["do you trust", "trust this folder", "trust this workspace", "yes, i trust this folder", "quick safety check", "is this a project you created or one you trust"].iter().any(|p| lower.contains(p))
}

pub fn is_quota_exhausted_screen(screen: &str) -> bool {
    let plain = strip_ansi(screen).replace('\u{2019}', "'");
    let lines: Vec<&str> = plain.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let tail = lines[lines.len().saturating_sub(10)..].join("\n").to_lowercase();
    ["you've hit your usage limit", "you've hit your limit", "you have exhausted your quota", "quota reached", "prepaid balance is insufficient", "insufficient_quota", "usage limit reached"].iter().any(|p| tail.contains(p))
}

pub fn is_api_error_text(text: &str) -> bool {
    let lower = strip_ansi(text).replace('\u{2019}', "'").to_lowercase();
    [
        "api error:", "authentication_error", "invalid_api_key", "invalid api key",
        "401 unauthorized", "status 401", "http 401", "403 forbidden", "rate_limit_error",
        "overloaded_error", "model_not_found", "model is not supported", "not_found_error",
        "insufficient_quota", "billing_not_active", "credit balance is too low",
        "you've hit your usage limit", "you've hit your limit", "quota reached",
        "error: 401", "error: 429", "error: 500", "error: 529",
    ]
    .iter()
    .any(|p| lower.contains(p))
}

pub fn is_blocking_modal_screen(screen: &str) -> bool {
    let plain = strip_ansi(screen);
    let lines: Vec<&str> = plain.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let tail_lines = &lines[lines.len().saturating_sub(18)..];
    let tail = tail_lines.join("\n").to_lowercase();
    if ["try new model", "model deprecated", "has been deprecated", "模型已退役", "press enter to confirm", "press enter to continue", "enter to confirm", "use arrow keys"].iter().any(|p| tail.contains(p)) { return true; }
    let has_item = |n: &str| tail_lines.iter().any(|l| { let s = l.trim_start_matches(|c: char| c.is_whitespace() || "│┃┊┆›>❯●•▸".contains(c)); s.starts_with(&format!("{n}.")) || s.starts_with(&format!("{n})")) });
    let has_menu = has_item("1") && has_item("2");
    has_menu && ["press enter to confirm", "enter to confirm", "select an option", "select one", "choose an option", "press enter", "deprecated", "retired", "upgrade now", "allow once", "allow always", "always allow", "overwrite this file", "make this edit", "do you want to allow", "do you want to proceed", "↑/↓", "请选择", "按回车"].iter().any(|p| tail.contains(p))
}

fn is_legacy_mock_hc_bypass(deps: &RotateDeps) -> bool { deps.first_sentence_wait_ms == Some(0) && deps.env.get("CODINGHUB_TEST").map(String::as_str) == Some("1") }
fn ok_hc(v: Value) -> MailHcResult { MailHcResult { status: 0, out: v.to_string(), err: String::new(), error: None } }
fn err_hc(e: impl Into<String>) -> MailHcResult { MailHcResult { status: 1, out: String::new(), err: e.into(), error: None } }
fn paste_via_io(io: &dyn TerminalIo, term: &str, text: &str) -> MailPasteOutcome {
    match io.write_terminal(term, text) {
        Ok(()) => MailPasteOutcome { ok: true, skipped: false, reason: None, error: None, bytes: text.len(), cols: 80, rows: 24 },
        Err(e) => MailPasteOutcome { ok: false, skipped: false, reason: Some("write_failed".into()), error: Some(e.message), bytes: 0, cols: 0, rows: 0 },
    }
}

enum FallbackTransport<'a> { Io(Arc<dyn TerminalIo>), Deps(&'a RotateDeps) }
impl ScreenTransport for FallbackTransport<'_> {
    fn run_hc(&self, args: &[String], _timeout_ms: u64) -> MailHcResult {
        let (cmd, term) = (args.first().map(String::as_str).unwrap_or(""), args.get(1).map(String::as_str).unwrap_or(""));
        let to_get = |state: Option<String>, addr: Option<String>, name: Option<String>, st: Option<Value>| ok_hc(serde_json::json!({ "state": state.unwrap_or_else(|| "live".into()), "address": addr, "name": name, "status": st.unwrap_or_else(|| serde_json::json!({ "state": "idle" })) }));
        match (self, cmd) {
            (Self::Io(io), "get") => match io.get_terminal(term) { Ok(Some(s)) => to_get(s.state.clone(), s.address.clone(), s.name.clone(), RotateTermObs::from_terminal_snapshot(&s).status), Ok(None) => err_hc("not_found"), Err(e) => err_hc(e.message) },
            (Self::Io(io), "read") => io.read_terminal(term).map(|t| ok_hc(serde_json::json!({ "text": t, "complete": true }))).unwrap_or_else(|e| err_hc(e.message)),
            (Self::Deps(d), "get") => { let o = d.hc_get_obs(term); if o.error { err_hc(o.error_text.unwrap_or_else(|| "hc_get_error".into())) } else { to_get(o.state, o.address, o.name, o.status) } }
            (Self::Deps(d), "read") => if let Some(f) = &d.hc_read { ok_hc(serde_json::json!({ "text": f(term), "complete": true })) } else { d.terminal_io.read_terminal(term).map(|t| ok_hc(serde_json::json!({ "text": t, "complete": true }))).unwrap_or_else(|e| err_hc(e.message)) },
            _ => err_hc(format!("unsupported:{cmd}")),
        }
    }
    fn is_circuit_open(&self, _term: &str) -> bool { false }
    fn sleep_ms(&self, ms: u64) { if let Self::Deps(d) = self { d.sleep_ms(ms as i64); } else if ms > 0 && std::env::var("CODINGHUB_TEST").as_deref() != Ok("1") { std::thread::sleep(std::time::Duration::from_millis(ms)); } }
    fn now_ms(&self) -> i64 { match self { Self::Deps(d) => d.now_ms(), Self::Io(_) => crate::traits::now_ms() } }
    fn paste_no_enter(&self, term: &str, text: &str) -> MailPasteOutcome {
        match self {
            Self::Io(io) => paste_via_io(io.as_ref(), term, text),
            Self::Deps(d) => d.paste_no_enter.as_ref().map(|f| { let r = f(term, text); MailPasteOutcome { ok: r.ok, skipped: r.skipped, reason: r.reason, error: r.error, bytes: text.len(), cols: 80, rows: 24 } }).unwrap_or_else(|| paste_via_io(d.terminal_io.as_ref(), term, text)),
        }
    }
}

struct CaptureReadTransport<'a> { inner: &'a dyn ScreenTransport, last_text: Mutex<String> }
impl ScreenTransport for CaptureReadTransport<'_> {
    fn run_hc(&self, args: &[String], timeout_ms: u64) -> MailHcResult {
        let r = self.inner.run_hc(args, timeout_ms);
        if args.first().map(String::as_str) == Some("read") && r.error.is_none() && r.status == 0 {
            let txt = serde_json::from_str::<Value>(&r.out).ok().and_then(|v| v.get("text").and_then(Value::as_str).map(str::to_string)).unwrap_or_else(|| r.out.clone());
            if let Ok(mut g) = self.last_text.lock() { *g = txt; }
        }
        r
    }
    fn is_circuit_open(&self, term: &str) -> bool { self.inner.is_circuit_open(term) }
    fn sleep_ms(&self, ms: u64) { self.inner.sleep_ms(ms); }
    fn now_ms(&self) -> i64 { self.inner.now_ms() }
    fn paste_no_enter(&self, term: &str, text: &str) -> MailPasteOutcome { self.inner.paste_no_enter(term, text) }
    fn is_cancelled(&self) -> bool { self.inner.is_cancelled() }
}

fn read_screen_and_pair_via(inner: &dyn ScreenTransport, term: &str, engine: &str) -> (String, ScreenPair) {
    let cap = CaptureReadTransport { inner, last_text: Mutex::new(String::new()) };
    let pair = read_screen_pair(&cap, term, engine);
    let txt = cap.last_text.lock().map(|g| g.clone()).unwrap_or_default();
    (if txt.is_empty() { pair.plain.clone() } else { txt }, pair)
}
pub(crate) fn read_screen_and_pair(deps: &RotateDeps, term: &str, engine: &str) -> (String, ScreenPair) { let fb = FallbackTransport::Deps(deps); read_screen_and_pair_via(deps.screen_transport.as_deref().unwrap_or(&fb), term, engine) }
fn read_screen_text(deps: &RotateDeps, term: &str) -> String {
    if let Some(t) = &deps.screen_transport { return read_plain_text(t.as_ref(), term).text; }
    deps.hc_read.as_ref().map(|f| f(term)).unwrap_or_else(|| deps.terminal_io.read_terminal(term).unwrap_or_default())
}

/// I-678: Skip `hc interrupt` only when all four positive signals hold.
pub(super) fn can_skip_force_interrupt(deps: &RotateDeps, term: &str, engine: &str) -> bool {
    let obs = deps.hc_get_obs(term);
    if obs.error
        || obs.state.as_deref() != Some("live")
        || !matches!(obs.status_state().as_deref(), Some("idle" | "done"))
    {
        return false;
    }
    let (full, pair) = read_screen_and_pair(deps, term, engine);
    let is_folded_draft = pair.rec.state == "draft" && super::surgery::is_folded_draft_text(&pair.rec.draft_text);
    pair.error.is_none()
        && !full.is_empty()
        && !is_blocking_modal_screen(&full)
        && matches!(pair.rec.state.as_str(), "ready" | "placeholder" | "draft")
        && !is_folded_draft
}

/// Section II: fail-closed draft stash treating BOTH `ready` and `placeholder` as empty.
pub fn stash_old_draft_with_transport(transport: &dyn ScreenTransport, root: &Path, role: &str, old_term: &str, engine: &str) -> Result<Option<String>, String> {
    let mut last_reason = String::from("unknown");
    for attempt in 0..3 {
        let (full, pair) = read_screen_and_pair_via(transport, old_term, engine);
        let modal = !full.is_empty() && is_blocking_modal_screen(&full);
        if pair.error.is_none() && !modal {
            if matches!(pair.rec.state.as_str(), "ready" | "placeholder") { return Ok(None); }
            if pair.rec.state == "draft" && !pair.rec.draft_text.trim().is_empty() {
                let (now_ms, mail_id) = (transport.now_ms(), format!("rotate-{}", transport.now_ms()));
                let sid = stash_draft(root, role, Some(old_term), &pair.rec.draft_text, Some(&mail_id), Some(engine), now_ms, Some(true)).ok_or_else(|| "stash_draft_write_failed".to_string())?;
                let mut patch = serde_json::Map::new(); patch.insert("state".into(), Value::String("pending_restore".into())); patch.insert("deferredBy".into(), Value::String("rotate".into()));
                if !update_stash_meta(root, role, &sid, &patch) { return Err("stash_meta_update_failed".into()); }
                return Ok(Some(pair.rec.draft_text));
            }
        }
        last_reason = if modal { "blocking_modal_covering_input".into() } else if let Some(e) = pair.error { e } else { pair.rec.state };
        if attempt < 2 { transport.sleep_ms(1_000); }
    }
    Err(format!("old_input_unrecognized_after_3_retries: {last_reason}"))
}

pub fn default_stash_old_draft_with_transport(transport: Arc<dyn ScreenTransport>) -> StashOldDraftFn { Arc::new(move |root, role, old_term, engine| stash_old_draft_with_transport(transport.as_ref(), root, role, old_term, engine)) }
pub fn default_stash_old_draft(terminal_io: Arc<dyn TerminalIo>) -> StashOldDraftFn { default_stash_old_draft_with_transport(Arc::new(FallbackTransport::Io(terminal_io))) }

pub(crate) fn set_term_label_best_effort(deps: &RotateDeps, term: &str, key: &str, val: &str) {
    if deps.hc.is_some() { let _ = deps.hc_call(&["label".into(), term.into(), format!("{key}={val}")], 5_000); } else { let _ = deps.terminal_io.set_label(term, key, val); }
}

/// Blocker #1: Point-in-time health check on `t_new` (called before roster cutover AND before stopping `t_old`).
pub(crate) fn get_term_obs(deps: &RotateDeps, term: &str) -> RotateTermObs {
    if deps.hc_get.is_some() { return deps.hc_get_obs(term); }
    match deps.terminal_io.get_terminal(term) {
        Ok(Some(s)) => RotateTermObs::from_terminal_snapshot(&s),
        Ok(None) => RotateTermObs { error: true, error_text: Some("not_found".into()), ..Default::default() },
        Err(e) => RotateTermObs { error: true, error_text: Some(e.message), ..Default::default() },
    }
}

pub(crate) fn is_blue_green_idle_shell(g: &RotateTermObs) -> bool {
    if g.error || g.status.is_some() { return false; }
    let argv = g.fg_argv.trim();
    if argv.is_empty() { return g.pid.is_none() || g.fg_pid == g.pid; }
    let mut toks = argv.split_whitespace();
    let first = toks.next().unwrap_or("").trim_start_matches('-').rsplit('/').next().unwrap_or("");
    matches!(first, "sh" | "bash" | "zsh" | "fish" | "dash") && toks.all(|t| t.starts_with('-') && t != "-c" && (t.starts_with("--") || !t.contains('c')))
}

fn is_old_term_exited_or_idle_shell(deps: &RotateDeps, old_term: &str) -> bool {
    let obs = get_term_obs(deps, old_term);
    super::blue_green_ops::is_term_explicitly_missing(deps, old_term, &obs) || (!obs.error && (obs.state.as_deref() == Some("exited") || (is_blue_green_idle_shell(&obs) && (obs.pid.is_some() || !obs.fg_argv.trim().is_empty()))))
}

pub(crate) fn verify_green_healthy_now(deps: &RotateDeps, t_new: &str, engine: &str, new_id: Option<&str>, home: Option<&Path>, cwd: Option<&Path>) -> Result<(), String> {
    if is_legacy_mock_hc_bypass(deps) { return Ok(()); }
    let obs = get_term_obs(deps, t_new);
    if obs.error { return Err(obs.error_text.unwrap_or_else(|| "green_hc_get_error".into())); }
    if obs.state.as_deref() == Some("exited") || is_blue_green_idle_shell(&obs) { return Err("green_engine_exited_before_cutover".into()); }
    let screen = read_screen_text(deps, t_new);
    let mut record_ok = false;
    if let Some(nid) = new_id.map(str::trim).filter(|s| !s.is_empty()) {
        let (home, cfg) = (home.map(Path::to_path_buf).unwrap_or_else(|| deps.home_dir_path()), deps.env.get("CLAUDE_CONFIG_DIR").map(Path::new));
        let lctx = ListSessionsCtx { cwd: cwd.map(Path::to_path_buf), home: Some(home.clone()), ..Default::default() };
        let tpath = deps.resolve_transcript_path.as_ref().and_then(|f| f(engine, nid, &lctx)).or_else(|| resolve_session_transcript_path_default(engine, nid, Some(&home), cfg, deps));
        if let Some(p) = tpath && let Ok(raw) = std::fs::read_to_string(&p) {
            let (has_user, _, has_resp, api_err) = transcript_scan_exchange(&raw, "");
            if let Some(e) = api_err { return Err(format!("green_session_api_error: {e}")); }
            record_ok = has_user && has_resp;
        }
    }
    if is_trust_prompt_screen(&screen) { return Err("trust_prompt_detected".into()); }
    if is_blocking_modal_screen(&screen) { return Err("blocking_modal_detected".into()); }
    if !record_ok {
        if is_quota_exhausted_screen(&screen) { return Err("quota_exhausted_screen_detected".into()); }
        if is_api_error_text(&screen) { return Err("api_error_screen_detected".into()); }
    }
    Ok(())
}

pub fn spawn_green_terminal(ctx: &BlueGreenCtx<'_>) -> Result<String, String> {
    let (staging_name, run_tag) = (build_staging_term_name(ctx.role, ctx.rotate_id), make_rotate_run_tag(ctx.role, ctx.rotate_id));
    let mut labels = BTreeMap::new();
    for key in INHERITED_SPACE_TAB_LABELS { if let Some(v) = ctx.g0.labels.get(*key).map(|s| s.trim()).filter(|s| !s.is_empty()) { labels.insert((*key).to_string(), v.to_string()); } }
    labels.insert(LIFECYCLE_LABEL.into(), "rotating".into());
    labels.insert(ROTATE_STAGING_LABEL.into(), ctx.role.into());
    labels.insert(ROTATE_RUN_LABEL.into(), run_tag.clone());
    for forbidden in SEAT_SESSION_LABELS { labels.remove(*forbidden); }
    let cwd = ctx.g0.cwd.as_deref().filter(|s| !s.trim().is_empty()).map(PathBuf::from).or_else(|| Some(ctx.root.to_path_buf()));
    let req = TerminalStartRequest { project_root: ctx.root.to_path_buf(), role: ctx.role.into(), hc_term: Some(staging_name.clone()), cwd, labels, keep: true, ..Default::default() };
    let outcome = ctx.deps.terminal_io.start_terminal(&req).map_err(|e| format!("start_terminal_failed: {e}"))?;
    if outcome.exit_code != 0 { return Err(format!("start_terminal_nonzero: {}", if !outcome.stderr.trim().is_empty() { outcome.stderr.trim().to_string() } else { format!("exit_code={}", outcome.exit_code) })); }
    let t_new = outcome.terminal.as_ref().and_then(|t| t.address.as_deref().map(str::trim).filter(|s| !s.is_empty()).or_else(|| { let h = t.hc_term.trim(); (!h.is_empty()).then_some(h) })).map(str::to_string).unwrap_or(staging_name);
    let old_aliases: Vec<String> = [ctx.g0.address.as_deref(), ctx.g0.name.as_deref()].into_iter().flatten().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect();
    let _ = lock::write_rotate_lock(ctx.root, ctx.role, &serde_json::json!({
        "stagingTerm": t_new, "oldTerm": ctx.old_term, "oldAliases": old_aliases,
        "rotateRun": run_tag, "disableNative": ctx.disable_native, "heartbeatAt": ctx.deps.now_ms()
    }));
    Ok(t_new)
}

#[derive(Clone)]
pub(crate) struct HandoffSnapshot {
    handoff_dir: PathBuf,
    latest: Option<Vec<u8>>,
    index: Option<Vec<u8>>,
    archive_files: HashSet<PathBuf>,
}

impl HandoffSnapshot {
    pub(crate) fn capture(handoff_dir: &Path) -> Self {
        let arch = handoff_dir.join("archive");
        let archive_files = std::fs::read_dir(&arch).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.is_file()).collect();
        Self { handoff_dir: handoff_dir.to_path_buf(), latest: std::fs::read(handoff_dir.join("LATEST.md")).ok(), index: std::fs::read(arch.join("INDEX.md")).ok(), archive_files }
    }
    pub(crate) fn restore(&self) {
        let arch = self.handoff_dir.join("archive");
        let put = |p: &Path, prev: &Option<Vec<u8>>| match prev {
            Some(bytes) => {
                if let Some(par) = p.parent() { let _ = std::fs::create_dir_all(par); }
                let tmp = p.with_extension("tmp.rb");
                if std::fs::write(&tmp, bytes).is_ok() { let _ = std::fs::rename(&tmp, p); }
            }
            None => { let _ = std::fs::remove_file(p); }
        };
        for e in std::fs::read_dir(&arch).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_file() && p.file_name().is_some_and(|n| n != "INDEX.md") && !self.archive_files.contains(&p) { let _ = std::fs::remove_file(p); }
        }
        put(&arch.join("INDEX.md"), &self.index);
        put(&self.handoff_dir.join("LATEST.md"), &self.latest);
    }
}

pub fn abort_green_before_cutover(
    root: &Path, role: &str, old_term: &str, new_term: Option<&str>,
    staging_script: Option<&Path>, launch_script: Option<&Path>, run_tag: Option<&str>,
    reason: &str, deps: &RotateDeps, on_log: &LogFn,
) -> ExecSurgeryOutcome {
    if let Some(t_new) = new_term.filter(|s| !s.is_empty()) { stop_terminal_guarded_checked(root, role, t_new, run_tag, "abort", deps, on_log); }
    for p in [staging_script, launch_script].into_iter().flatten() { let _ = std::fs::remove_file(p); }
    let _ = lock::delete_rotate_lock(root, role); let _ = lock::set_hc_lifecycle_deps(deps, old_term, Some(""));
    let _ = lock::kick_mail_file(root, role); let _ = lock::append_rotate_log(root, role, "blue_green_aborted_before_cutover", reason);
    on_log("切流前中止（老终端保持在线）", reason); clear_active_surgery_state(&root.to_string_lossy(), role);
    ExecSurgeryOutcome { ok: false, exit_code: 7, reason: Some(reason.to_string()), ..Default::default() }
}

fn send_enter_only(deps: &RotateDeps, term: &str) -> Result<(), String> {
    if deps.hc.is_some() {
        let k = deps.hc_call(&["keys".into(), term.into(), "enter".into()], 10_000);
        if k.status != 0 && k.err.contains("does not support send_keys") { let _ = deps.terminal_io.write_terminal(term, "\r"); }
        return Ok(());
    }
    match deps.terminal_io.send_keys(term, "enter") {
        Ok(()) => Ok(()),
        Err(e) if e.to_string().contains("does not support send_keys") => deps.terminal_io.write_terminal(term, "\r").map_err(|e2| format!("enter_write_failed: {e2}")),
        Err(e) => Err(format!("send_keys_failed: {e}")),
    }
}

pub(crate) fn send_text_and_enter(deps: &RotateDeps, term: &str, text: &str) -> Result<(), String> {
    if deps.hc.is_some() {
        let r = deps.hc_call(&["send".into(), term.into(), text.into()], 30_000);
        if r.status != 0 { return Err(if r.err.is_empty() { format!("hc_send_status={}", r.status) } else { r.err }); }
    } else { deps.terminal_io.write_terminal(term, text).map_err(|e| format!("write_failed: {e}"))?; }
    send_enter_only(deps, term)
}

fn bounded_wait_ms(deps: &RotateDeps, env_key: &str, default_ms: i64, max_ms: i64) -> i64 {
    deps.env.get(env_key).and_then(|v| v.trim().parse::<i64>().ok()).filter(|v| *v > 0).unwrap_or(default_ms).min(max_ms)
}

/// Scan transcript JSONL for: (has_user_row, matched_user_msg, has_valid_assistant_or_tool_after, api_error_seen).
fn transcript_scan_exchange(raw: &str, needle: &str) -> (bool, bool, bool, Option<String>) {
    let (mut has_user_row, mut matched_user, mut has_response, mut api_err) = (false, false, false, None);
    for line in raw.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let Ok(obj) = serde_json::from_str::<Value>(line) else { continue };
        let ty = obj.get("type").and_then(Value::as_str).unwrap_or("");
        if !matched_user {
            let is_user_event = (ty == "event_msg" && obj.pointer("/payload/type").and_then(Value::as_str) == Some("user_message"))
                || (ty == "response_item" && obj.pointer("/payload/type").and_then(Value::as_str) == Some("message") && obj.pointer("/payload/role").and_then(Value::as_str) == Some("user"))
                || ty == "USER_INPUT"
                || ((ty == "user" || obj.get("role").and_then(Value::as_str) == Some("user") || obj.get("author").and_then(Value::as_str) == Some("user") || obj.pointer("/message/role").and_then(Value::as_str) == Some("user")) && obj.get("isMeta") != Some(&Value::Bool(true)));
            if is_user_event {
                has_user_row = true;
                if needle.is_empty() || line.contains(needle) { matched_user = true; }
            }
            continue;
        }
        // After matched user message: check for API/model error rows FIRST (fail closed).
        if obj.get("isApiErrorMessage") == Some(&Value::Bool(true)) || ty == "error" || ty == "turn.failed" || obj.pointer("/payload/type").and_then(Value::as_str) == Some("error") || (ty == "event_msg" && matches!(obj.pointer("/payload/type").and_then(Value::as_str), Some("error" | "stream_error" | "turn_aborted"))) {
            api_err = Some(line.chars().take(160).collect());
            continue;
        }
        if obj.get("source").and_then(Value::as_str) == Some("MODEL") {
            let err = obj.get("error").and_then(Value::as_str).unwrap_or("");
            if ty == "PLANNER_RESPONSE" { if obj.get("status").and_then(Value::as_str) == Some("ERROR") || !err.trim().is_empty() { api_err = Some(line.chars().take(160).collect()); } else { has_response = true; } }
            else if ty == "GENERIC" && obj.get("status").and_then(Value::as_str) == Some("ERROR") && !err.trim().is_empty() && (is_api_error_text(err) || { let l = err.to_lowercase(); l.contains("resource_exhausted") || l.contains("quota") }) { api_err = Some(line.chars().take(160).collect()); }
        }
        let is_assistant_or_tool = matches!(ty, "assistant" | "ASSISTANT_RESPONSE" | "TOOL_CALL" | "tool_use" | "function_call")
            || obj.get("role").and_then(Value::as_str) == Some("assistant")
            || obj.pointer("/message/role").and_then(Value::as_str) == Some("assistant")
            || (ty == "response_item" && matches!(obj.pointer("/payload/type").and_then(Value::as_str), Some("message" | "function_call" | "custom_tool_call")) && obj.pointer("/payload/role").and_then(Value::as_str).is_none_or(|r| r == "assistant"))
            || (ty == "event_msg" && matches!(obj.pointer("/payload/type").and_then(Value::as_str), Some("agent_message" | "agent_reasoning" | "tool_call")));
        if is_assistant_or_tool { has_response = true; }
    }
    (has_user_row, matched_user, has_response, api_err)
}

/// Blocker #1: Two-stage Gate 4b:
/// Stage 1 (max 30s): first sentence in transcript user message (or fallback screen+working when no transcript).
/// Stage 2 (max 60s): real assistant response / tool call AFTER user message, rejecting API/quota/401/model errors.
fn verify_first_sentence_and_response(ctx: &BlueGreenCtx<'_>, t_new: &str, new_id: &str) -> Result<(), String> {
    if is_legacy_mock_hc_bypass(ctx.deps) && ctx.deps.hc_get_obs(t_new).status_state().is_none_or(|s| !s.eq_ignore_ascii_case("working")) { return Ok(()); }
    let needle: String = ctx.first_sentence.trim().lines().next().unwrap_or("").trim().chars().take(24).collect();
    if needle.is_empty() { return Err("first_sentence_empty_not_delivered".into()); }
    let home = ctx.resolved_profile.and_then(|p| p.account_home.as_deref()).filter(|s| !s.is_empty()).map(PathBuf::from).unwrap_or_else(|| ctx.deps.home_dir_path());
    let lctx = ListSessionsCtx { cwd: ctx.g0.cwd.as_deref().map(PathBuf::from), home: Some(home.clone()), ..Default::default() };
    let stage1_deadline = ctx.deps.now_ms() + if ctx.deps.first_sentence_wait_ms == Some(0) { 20 } else { bounded_wait_ms(ctx.deps, "ROTATE_FIRST_SENTENCE_EVIDENCE_WAIT_MS", 30_000, 30_000) };
    let stage2_wait = bounded_wait_ms(ctx.deps, "ROTATE_RESPONSE_EVIDENCE_WAIT_MS", 60_000, 60_000);
    let (mut saw_transcript, mut user_confirmed_at): (bool, Option<i64>) = (false, None);
    loop {
        if ctx.deps.worker_signal.as_ref().is_some_and(|c| c.is_stop_requested()) { return Err(WORKER_SIGNAL_ABORT_REASON.into()); }
        let obs = ctx.deps.hc_get_obs(t_new);
        if obs.state.as_deref() == Some("exited") || is_blue_green_idle_shell(&obs) { return Err("green_engine_exited_before_delivery".into()); }
        let cfg = ctx.deps.env.get("CLAUDE_CONFIG_DIR").map(Path::new);
        let tpath = ctx.deps.resolve_transcript_path.as_ref().and_then(|f| f(ctx.launch_engine, new_id, &lctx)).or_else(|| resolve_session_transcript_path_default(ctx.launch_engine, new_id, Some(&home), cfg, ctx.deps));
        let mut recognized_transcript = false;
        if let Some(p) = tpath && let Ok(raw) = std::fs::read_to_string(&p) {
            let (has_user, matched_user, has_resp, api_err) = transcript_scan_exchange(&raw, &needle);
            if has_user || matched_user { saw_transcript = true; recognized_transcript = true; }
            if let Some(e) = api_err { return Err(format!("green_session_api_error: {e}")); }
            if matched_user {
                if has_resp { return Ok(()); }
                user_confirmed_at.get_or_insert_with(|| ctx.deps.now_ms());
            }
        }
        if !recognized_transcript && !saw_transcript {
            let (screen, pair) = read_screen_and_pair(ctx.deps, t_new, ctx.launch_engine);
            if is_api_error_text(&screen) { return Err(format!("green_session_api_error: {}", screen_tail_lines(&screen, 4))); }
            let (plain, st) = (strip_ansi(&screen), obs.status_state().unwrap_or_default().to_ascii_lowercase());
            let working = matches!(st.as_str(), "working" | "running" | "thinking" | "busy" | "streaming") || ["esc to interrupt", "esc to cancel", "ctrl+c to interrupt", "thinking", "working", "reading"].iter().any(|k| plain.to_lowercase().contains(k));
            if !is_trust_prompt_screen(&screen) && !is_quota_exhausted_screen(&screen) && !is_blocking_modal_screen(&screen) && pair.rec.state != "draft" && plain.contains(&needle) && working { return Ok(()); }
        }
        let now = ctx.deps.now_ms();
        let timed_out = match user_confirmed_at {
            None => now >= stage1_deadline,
            Some(t0) => now >= t0 + stage2_wait,
        };
        if timed_out || !ctx.deps.sleep_interruptible_ms(ctx.deps.poll_ms()) {
            let code = if user_confirmed_at.is_some() { "green_no_assistant_response" } else if saw_transcript { "transcript_missing_user_message" } else { "first_sentence_delivery_unverified" };
            return Err(format!("{code}: {}", screen_tail_lines(&read_screen_text(ctx.deps, t_new), 6)));
        }
    }
}

pub fn resolve_staging_caller_complete(root: &Path, role: &str, deps: &RotateDeps) -> Result<Option<(String, Value)>, RotateCliError> {
    let Some(caller_term) = deps.caller_hc_term.as_deref().map(str::trim).filter(|s| !s.is_empty()) else { return Ok(None); };
    if lock::read_rotate_lock(root, role).as_ref().and_then(|l| str_field(l, "stagingTerm")) != Some(caller_term) { return Ok(None); }
    let (poll_ms, deadline) = (deps.staging_poll_interval_ms.unwrap_or(200).max(1) as i64, deps.now_ms() + deps.staging_wait_timeout_ms.unwrap_or(60_000) as i64);
    loop {
        let Some(cur) = lock::read_rotate_lock(root, role) else { return Err(RotateCliError { code: 5, message: format!("✗ {role} 新生切流失败或已中止（锁已消失），无法执行 --complete"), wire_code: None }); };
        if cur.get("blocked") == Some(&Value::Bool(true)) { return Err(RotateCliError { code: 4, message: format!("✗ {role} 新生切流失败（blocked=true），无法执行 --complete"), wire_code: None }); }
        if str_field(&cur, "phase") == Some("cutover_roster") && !deps.pid_alive(cur.get("pid").and_then(Value::as_i64).unwrap_or(0), &deps.proc_root_path())
            && finish_committed_cutover_if_needed(root, role, &cur, deps, &noop_log()) && let Some(resumed) = lock::read_rotate_lock(root, role) { return Ok(Some((caller_term.into(), resumed))); }
        if str_field(&cur, "hcTerm") == Some(caller_term) && str_field(&cur, "phase") == Some("awaiting_new") { return Ok(Some((caller_term.into(), cur))); }
        if deps.now_ms() >= deadline { return Err(RotateCliError { code: 4, message: format!("✗ {role} 新生切流尚未完成，请稍后重试 --complete"), wire_code: None }); }
        deps.sleep_ms(poll_ms);
    }
}

fn wait_green_engine_foreground(deps: &RotateDeps, t_new: &str, engine: &str) -> Result<(), String> {
    let (spec, start_ms) = (get_engine_spec(engine), deps.now_ms());
    let (deadline, mut saw_non_shell, mut idle_polls) = (start_ms + deps.engine_wait_ms(), false, 0u32);
    loop {
        if deps.worker_signal.as_ref().is_some_and(|c| c.is_stop_requested()) { return Err(WORKER_SIGNAL_ABORT_REASON.into()); }
        let g = deps.hc_get_obs(t_new);
        if g.state.as_deref() == Some("exited") { return Err("green_terminal_exited".into()); }
        if is_target_engine_running(&g, spec) { break; }
        if !is_blue_green_idle_shell(&g) { saw_non_shell = true; idle_polls = 0; }
        else { idle_polls += 1; if saw_non_shell || (idle_polls >= 3 && deps.now_ms().saturating_sub(start_ms) >= 3_000) { return Err(format!("green_engine_exited_to_shell: {}", g.fg_argv.chars().take(40).collect::<String>())); } }
        if deps.now_ms() >= deadline { return Err(format!("green_fg_not_ready: {}", g.fg_argv.chars().take(40).collect::<String>())); }
        if !deps.sleep_interruptible_ms(deps.poll_ms()) { return Err(WORKER_SIGNAL_ABORT_REASON.into()); }
    }
    let g_after = deps.hc_get_obs(t_new);
    if g_after.state.as_deref() == Some("exited") || is_blue_green_idle_shell(&g_after) { return Err("green_engine_exited_to_shell".into()); }
    Ok(())
}

fn check_pre_cutover_signal(root: &Path, role: &str, old_term: &str, new_term: Option<&str>, staging_script: Option<&Path>, launch_script: Option<&Path>, run_tag: Option<&str>, deps: &RotateDeps, on_log: &LogFn) -> Option<ExecSurgeryOutcome> {
    if !deps.worker_signal.as_ref().is_some_and(|c| c.is_stop_requested()) { return None; }
    if let Some(t_new) = new_term.filter(|s| !s.is_empty()) { stop_terminal_guarded_checked(root, role, t_new, run_tag, "signal_abort", deps, on_log); }
    for p in [staging_script, launch_script].into_iter().flatten() { let _ = std::fs::remove_file(p); }
    worker_signal_abort_outcome(root, role, old_term, deps, on_log, None)
}

fn preserve_seat_runtime_model_effort(root: &Path, role: &str, engine: &str, new_id: &str, extra_args: &[String], prev_member: Option<&codinghub_rpc_types::SeatRuntimeMember>, deps: &RotateDeps) {
    let mut argv = vec![engine.to_string()]; argv.extend(extra_args.iter().cloned());
    let parsed = codinghub_engines::resume_runtime::extract_session_runtime_config(engine, &codinghub_engines::ResumeRuntimeProbe { fg_argv: argv, read_settings: false, ..Default::default() });
    let prev_model = prev_member.and_then(|m| crate::seat_runtime::member_scalar(&m.model).map(str::to_string));
    let prev_effort = prev_member.and_then(|m| crate::seat_runtime::member_scalar(&m.effort).map(str::to_string));
    let (model, effort) = if parsed.model.is_some() || parsed.effort.is_some() { (parsed.model.clone(), parsed.effort.or_else(|| (parsed.model == prev_model).then_some(prev_effort).flatten())) } else { (prev_model, prev_effort) };
    if model.is_none() && effort.is_none() { return; }
    let mut members = crate::seat_runtime::read_seat_runtime_members(root);
    let now_iso = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(deps.now_ms()).unwrap_or_default().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    members.insert(role.into(), crate::seat_runtime::runtime_member(model, effort, Some(now_iso.clone()), Some(new_id.into())));
    let _ = crate::seat_runtime::write_seat_runtime_atomic(root, &codinghub_rpc_types::SeatRuntimeFile { updated_at: Some(Some(now_iso)), members: members.into_iter().collect(), ..Default::default() });
}

fn write_ephemeral_0600_script(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() { std::fs::create_dir_all(parent).map_err(|e| format!("launch_script_mkdir_failed: {e}"))?; }
    std::fs::write(path, content).map_err(|e| format!("launch_script_write_failed: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(|e| format!("launch_script_chmod_failed: {e}"))?;
    }
    Ok(())
}

/// Section VI: Ephemeral isolated script name MUST NOT end in `run-session.sh`.
fn prepare_staging_script(ctx: &BlueGreenCtx<'_>) -> Result<(Option<InstanceScript>, Option<InstanceScript>, Option<PathBuf>), String> {
    let iso_orig = if !ctx.target_profile_id.is_empty() { None } else { resolve_instance_script(&ctx.g0.labels, &ctx.g0.fg_argv, &ctx.g0.argv) };
    let Some(iso) = &iso_orig else { return Ok((None, None, None)); };
    let safe_id: String = ctx.rotate_id.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').collect();
    let sp = iso.script_path.parent().unwrap_or(ctx.root).join(format!(".rotate-iso-{safe_id}.sh"));
    std::fs::copy(&iso.script_path, &sp).map_err(|e| format!("staging_script_copy_failed: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&sp, std::fs::Permissions::from_mode(0o600));
    }
    let lp = (!ctx.first_sentence.trim().is_empty()).then_some(ctx.first_sentence);
    let rw = rewrite_run_session_script_with_launch_prompt(ctx.engine, &sp, None, ctx.extra_args, ctx.disable_native, resolve_pane_launcher_default(ctx.engine, ctx.deps).as_deref(), lp);
    if !rw.ok { let _ = std::fs::remove_file(&sp); return Err(rw.reason.unwrap_or_else(|| "staging_script_rewrite_failed".into())); }
    let _ = lock::write_rotate_lock(ctx.root, ctx.role, &serde_json::json!({ "isoScriptPath": iso.script_path.to_string_lossy(), "stagingScriptPath": sp.to_string_lossy() }));
    Ok((iso_orig.clone(), Some(InstanceScript { script_path: sp.clone(), ..iso.clone() }), Some(sp)))
}

/// Extra #2: Pre-check old terminal input box BEFORE spawning `t_new`; abort without spawning if unreadable/modal.
fn precheck_old_input_readable(ctx: &BlueGreenCtx<'_>) -> Result<(), String> {
    if is_legacy_mock_hc_bypass(ctx.deps) { return Ok(()); }
    if is_old_term_exited_or_idle_shell(ctx.deps, ctx.old_term) { return Ok(()); }
    let Some(transport) = &ctx.deps.screen_transport else { return Ok(()); };
    let mut last_reason = String::from("unknown");
    for attempt in 0..3 {
        let (full, pair) = read_screen_and_pair_via(transport.as_ref(), ctx.old_term, ctx.engine);
        let modal = !full.is_empty() && is_blocking_modal_screen(&full);
        if pair.error.is_none() && !modal && matches!(pair.rec.state.as_str(), "ready" | "placeholder" | "draft") {
            return Ok(());
        }
        last_reason = if modal { "blocking_modal_covering_input".into() } else if let Some(e) = pair.error { e } else { pair.rec.state };
        if attempt < 2 { transport.sleep_ms(1_000); }
    }
    Err(format!("old_input_precheck_failed: {last_reason}"))
}

#[allow(clippy::too_many_lines)]
pub fn run_same_engine_blue_green(ctx: BlueGreenCtx<'_>) -> ExecSurgeryOutcome {
    let (root, role, old_term, deps, on_log) = (ctx.root, ctx.role, ctx.old_term, ctx.deps, ctx.on_log);
    let run_tag = make_rotate_run_tag(role, ctx.rotate_id);
    let handoff_snap = HandoffSnapshot::capture(ctx.handoff_dir);
    if ctx.first_sentence.trim().is_empty() {
        handoff_snap.restore();
        return abort_green_before_cutover(root, role, old_term, None, None, None, Some(&run_tag), "first_sentence_empty_not_delivered", deps, on_log);
    }
    if let Err(r) = precheck_old_input_readable(&ctx) {
        handoff_snap.restore();
        return abort_green_before_cutover(root, role, old_term, None, None, None, Some(&run_tag), &r, deps, on_log);
    }
    let prev_rt_member = crate::seat_runtime::read_seat_runtime_members(root).remove(role);
    let t_new = match spawn_green_terminal(&ctx) { Ok(t) => t, Err(r) => { handoff_snap.restore(); return abort_green_before_cutover(root, role, old_term, None, None, None, Some(&run_tag), &r, deps, on_log); } };
    on_log("新建绿终端就绪", &format!("{old_term} → {t_new}"));
    let (iso_orig, iso_for_launch, staging_script_path) = match prepare_staging_script(&ctx) { Ok(x) => x, Err(r) => { handoff_snap.restore(); return abort_green_before_cutover(root, role, old_term, Some(&t_new), None, None, Some(&run_tag), &r, deps, on_log); } };
    let (pane_launcher_path, inject_cwd) = (resolve_pane_launcher_default(ctx.launch_engine, deps), ctx.g0.cwd.clone().map(PathBuf::from).unwrap_or_else(|| root.to_path_buf()));
    let plan_ok = |plan: &codinghub_engines::MailInjectPlan| plan.files.is_empty() || crate::revive::materialize_mail_inject_files(&plan.files, &inject_cwd).is_ok_and(|w| !w.is_empty());
    let mk_opts = || codinghub_engines::MailInjectOptions { seat_key: Some(role.into()), project_root: Some(root.to_path_buf()), cwd: Some(inject_cwd.clone()), pane_wrapped: pane_launcher_path.is_some(), ..Default::default() };
    let mail_inject = match deps.mail_inject.clone() {
        Some(Some(plan)) if plan_ok(&plan) => Some(plan), Some(_) => None,
        None if iso_for_launch.is_none() && !deps.hc_bin_present() && deps.enable_mail_inject != Some(false) => codinghub_engines::assemble_mail_channel_inject(ctx.launch_engine, "rotate", &mk_opts()).ok().filter(plan_ok),
        None => None,
    };
    let launch_prompt = if iso_for_launch.is_none() { Some(ctx.first_sentence.to_string()) } else { None };
    let built = build_relaunch_command(&BuildRelaunchParams {
        engine: ctx.engine.into(), launch_engine: Some(ctx.launch_engine.into()), cross_engine: false, explicit_agent_choice: ctx.explicit_agent_choice,
        iso1: iso_for_launch, fg_argv: ctx.g0.fg_argv.clone(), labels: ctx.g0.labels.clone(), full_access: ctx.full_access,
        disable_native: ctx.disable_native, extra_args: ctx.extra_args.to_vec(), mail_inject, profile_resolved: ctx.resolved_profile.cloned(),
        pane_launcher_path, env: deps.env.clone(), launch_prompt, ..Default::default()
    });
    if !built.ok { handoff_snap.restore(); return abort_green_before_cutover(root, role, old_term, Some(&t_new), staging_script_path.as_deref(), None, Some(&run_tag), built.reason.as_deref().unwrap_or("no_launch_command"), deps, on_log); }
    let safe_id: String = ctx.rotate_id.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').collect();
    let launch_script_path = ctx.handoff_dir.join(format!(".rotate-launch-{safe_id}.sh"));
    let script_body = format!("#!/usr/bin/env bash\n{}\n", wrap_shell_reset_command(&format!(" {}", built.cmd.unwrap_or_default())));
    if let Err(r) = write_ephemeral_0600_script(&launch_script_path, &script_body) {
        handoff_snap.restore();
        return abort_green_before_cutover(root, role, old_term, Some(&t_new), staging_script_path.as_deref(), None, Some(&run_tag), &r, deps, on_log);
    }
    let _ = lock::write_rotate_lock(root, role, &serde_json::json!({ "launchScriptPath": launch_script_path.to_string_lossy() }));
    let abort = |r: &str| { handoff_snap.restore(); abort_green_before_cutover(root, role, old_term, Some(&t_new), staging_script_path.as_deref(), Some(&launch_script_path), Some(&run_tag), r, deps, on_log) };
    let short_pty_cmd = format!("bash {}", shell_single_quote(&launch_script_path.to_string_lossy()));
    if let Err(err) = send_text_and_enter(deps, &t_new, &short_pty_cmd) { return abort(&format!("green_launch_send_failed: {err}")); }
    if let Some(o) = check_pre_cutover_signal(root, role, old_term, Some(&t_new), staging_script_path.as_deref(), Some(&launch_script_path), Some(&run_tag), deps, on_log) { handoff_snap.restore(); return o; }
    if let Err(r) = wait_green_engine_foreground(deps, &t_new, ctx.launch_engine) {
        if let Some(o) = check_pre_cutover_signal(root, role, old_term, Some(&t_new), staging_script_path.as_deref(), Some(&launch_script_path), Some(&run_tag), deps, on_log) { handoff_snap.restore(); return o; }
        return abort(&r);
    }
    let _ = std::fs::remove_file(&launch_script_path);
    let screen_after_fg = read_screen_text(deps, &t_new);
    if is_trust_prompt_screen(&screen_after_fg) { return abort("trust_prompt_detected"); }
    if is_quota_exhausted_screen(&screen_after_fg) { return abort("quota_exhausted_screen_detected"); }
    let captured = capture_new_native_id(deps, &t_new, ctx.launch_engine, ctx.old_native_id, ctx.g0.cwd.as_deref().map(Path::new).unwrap_or(root), on_log, ctx.pre_existing_ids);
    let new_id = match captured.id.filter(|s: &String| !s.trim().is_empty()) { Some(id) if captured.ok => id, _ => return abort(captured.reason.as_deref().unwrap_or("capture_new_native_id_failed")) };
    if let Err(r) = verify_first_sentence_and_response(&ctx, &t_new, &new_id) { return abort(&r); }
    let stash_res = if is_old_term_exited_or_idle_shell(deps, old_term) { Ok(None) } else {
        let Some(stash_fn) = &deps.stash_old_draft_fn else { return abort("stash_old_draft_fn_not_wired"); };
        stash_fn(root, role, old_term, ctx.engine).or_else(|r| {
            if deps.screen_transport.is_none() && (deps.hc.is_some() || deps.hc_read.is_some()) && r.ends_with(": gone") {
                stash_old_draft_with_transport(&FallbackTransport::Deps(deps), root, role, old_term, ctx.engine)
            } else { Err(r) }
        })
    };
    if let Err(r) = stash_res { return abort(&format!("stash_old_draft_failed: {r}")); }
    let verify_home = ctx.resolved_profile.and_then(|p| p.account_home.as_deref()).filter(|s| !s.is_empty()).map(PathBuf::from).unwrap_or_else(|| deps.home_dir_path());
    if let Err(r) = verify_green_healthy_now(deps, &t_new, ctx.launch_engine, Some(&new_id), Some(&verify_home), ctx.g0.cwd.as_deref().map(Path::new)) { return abort(&r); }
    if let Some(o) = check_pre_cutover_signal(root, role, old_term, Some(&t_new), staging_script_path.as_deref(), Some(&launch_script_path), Some(&run_tag), deps, on_log) { handoff_snap.restore(); return o; }
    let _ = lock::write_rotate_lock(root, role, &serde_json::json!({ "phase": "cutover_roster", "stagingTerm": t_new, "oldTerm": old_term, "newNativeId": new_id, "heartbeatAt": deps.now_ms() }));
    for key in SEAT_SESSION_LABELS { set_term_label_best_effort(deps, old_term, key, ""); }
    let seat_env = ctx.resolved_profile.filter(|p| p.ok && !p.kind.is_empty()).map(|p| codinghub_project::roster::SeatEnv {
        name: role.into(), engine: ctx.launch_engine.into(), native_id: new_id.clone(),
        account_home: if p.kind == "native" { Some(p.account_home.clone().unwrap_or_else(|| deps.host_home_path().to_string_lossy().to_string())) } else { p.account_home.clone() },
        instance_dir: if p.kind == "native" { None } else { p.instance_dir.clone() },
    });
    mark_active_session_mutated(&root.to_string_lossy(), role, None);
    let cutover = commit_roster_cutover_with_env(root, &RosterCutoverParams { role: role.into(), old_term: old_term.into(), new_term: t_new.clone(), new_native_id: new_id.clone(), engine: None, seat_env, home_dir: Some(deps.home_dir_path()) }, &deps.env);
    if !matches!(&cutover, Ok(r) if r.ok) {
        restore_old_term_identity_labels(deps, old_term, role, ctx.old_native_id);
        let r = match cutover { Ok(r) => r.error.unwrap_or_else(|| "roster_cutover_failed".into()), Err(e) => e.to_string() };
        return abort(&format!("roster_cutover_failed: {r}"));
    }
    let old_aliases: Vec<String> = [ctx.g0.address.as_deref(), ctx.g0.name.as_deref()].into_iter().flatten().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect();
    execute_committed_cutover_tail(
        &PostCutoverParams {
            root, role, old_term, old_aliases, t_new: &t_new, new_id: &new_id, engine: ctx.engine,
            launch_engine: ctx.launch_engine, rotate_id: ctx.rotate_id,
            iso_script_path: iso_orig.map(|i| i.script_path), staging_script_path,
            launch_script_path: Some(launch_script_path), extra_args: ctx.extra_args,
            disable_native: ctx.disable_native, target_profile_id: ctx.target_profile_id,
            resolved_profile: ctx.resolved_profile, explicit_agent_choice: ctx.explicit_agent_choice,
            cwd: Some(inject_cwd), spawn_agy_bg: false,
        },
        deps, on_log,
    );
    let _ = lock::reset_seat_notifications_on_session_change(root, role, ctx.prior_native_id, Some(&new_id), ctx.switch_start_ms);
    record_seat_runtime_best_effort(root, deps, on_log, "起新就绪后");
    preserve_seat_runtime_model_effort(root, role, ctx.launch_engine, &new_id, ctx.extra_args, prev_rt_member.as_ref(), deps);
    clear_active_surgery_state(&root.to_string_lossy(), role);
    ExecSurgeryOutcome { ok: true, exit_code: 0, new_native_id: Some(new_id), ..Default::default() }
}
