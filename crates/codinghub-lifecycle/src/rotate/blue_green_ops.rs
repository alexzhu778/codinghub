//! Stage 206-S1 (r3): Shared idempotent cutover completion, guarded terminal
//! ownership cleanup, subcli `parentTerm` rebind, `pty_lock`-guarded draft
//! restore and `agy` watch re-arm, and dead-worker reconciliation.

use super::blue_green::{
    SEAT_SESSION_LABELS, get_term_obs, is_blocking_modal_screen, read_screen_and_pair,
    send_text_and_enter, set_term_label_best_effort, verify_green_healthy_now,
};
use super::surgery::{
    ResolvedProfile, patch_latest_new_session_id, resolve_agy_actual_home,
    resolve_pane_launcher_default, rewrite_run_session_script,
};
use super::*;
use codinghub_mail::pty_lock::{
    PTY_LOCK_AT_LABEL, PTY_LOCK_DEFAULT_TTL_MS, PTY_LOCK_LABEL, PTY_LOCK_MSG_LABEL,
    PTY_LOCK_TTL_LABEL, parse_pty_lock_from_labels,
};
use codinghub_mail::steps::screen::{ScreenTransport, paste_draft_verified};
use codinghub_mail::steps::stash::{delete_stash_files, list_stashes};
use codinghub_project::roster::{ParseRosterOptions, parse_roster_with_options_with_env};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

pub const ROTATE_RUN_LABEL: &str = "codinghub.rotate_run";
pub const ROTATE_STAGING_LABEL: &str = "codinghub.rotate_staging";

pub fn str_field<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
}

pub(crate) fn is_term_explicitly_missing(deps: &RotateDeps, term: &str, obs: &RotateTermObs) -> bool {
    if !obs.error || term.trim().is_empty() { return false; }
    if obs.error_text.as_deref() == Some("hc_get_failed") { return matches!(deps.terminal_io.get_terminal(term), Ok(None)); }
    let t = obs.error_text.as_deref().unwrap_or("").to_ascii_lowercase();
    let missing = ["not_found", "not found", "no such terminal", "不存在", "找不到终端"].iter().any(|k| t.contains(k));
    let transient = ["timeout", "timed out", "connection refused", "econnrefused", "daemon", "socket", "unreachable", "不可达", "broken pipe", "parse", "json", "connection reset", "epipe", "invalid payload"].iter().any(|k| t.contains(k));
    missing && !transient
}
pub(crate) fn is_term_exited(obs: &RotateTermObs) -> bool { !obs.error && matches!(obs.state.as_deref(), Some("exited" | "dead" | "stopped" | "closed" | "finished")) }

pub fn make_rotate_run_tag(role: &str, rotate_id: &str) -> String {
    format!("{}:{}", role.trim(), rotate_id.trim())
}

fn term_matches_any(cand: &str, set: &HashSet<String>) -> bool {
    let c = cand.trim();
    !c.is_empty() && set.contains(c)
}

/// Collect all terminal names/addresses in `ledger/roster.md` (`## 成员` + `## subcli`).
/// Fails closed (`Err`) if roster is unreadable.
pub fn collect_all_roster_active_terms(root: &Path, deps: &RotateDeps) -> Result<HashSet<String>, String> {
    let roster = parse_roster_with_options_with_env(
        root,
        &ParseRosterOptions { include_human: true, ..Default::default() },
        &deps.env,
    )
    .map_err(|e| format!("roster_parse_failed: {e}"))?;
    let mut all = HashSet::new();
    for t in roster.members.iter().filter_map(|m| m.hc_term.as_deref()).chain(roster.subclis.iter().map(|s| s.name.as_str())) {
        let t = t.trim();
        if !t.is_empty() && t != "—" {
            all.insert(t.to_string());
        }
    }
    if let Ok(snaps) = deps.terminal_io.list_terminals(root) {
        let mut extra = Vec::new();
        for s in snaps {
            let ids: Vec<String> = [s.address.as_deref(), s.name.as_deref(), Some(s.hc_term.as_str())]
                .into_iter().flatten().map(str::trim).filter(|x| !x.is_empty()).map(str::to_string).collect();
            if ids.iter().any(|id| all.contains(id)) {
                extra.extend(ids);
            }
        }
        all.extend(extra);
    }
    Ok(all)
}

pub fn roster_active_term_for_role(root: &Path, role: &str, deps: &RotateDeps) -> Result<Option<String>, String> {
    let roster = parse_roster_with_options_with_env(
        root,
        &ParseRosterOptions { include_human: true, ..Default::default() },
        &deps.env,
    )
    .map_err(|e| format!("roster_parse_failed: {e}"))?;
    Ok(roster.members.into_iter().find(|m| m.name == role).and_then(|m| m.hc_term).map(|s| s.trim().to_string()).filter(|s| !s.is_empty() && s != "—"))
}

/// Compare two terminal identifiers across both `name` and `address`.
pub fn terms_refer_to_same(deps: &RotateDeps, t_a: &str, t_b: &str) -> bool {
    let (a, b) = (t_a.trim(), t_b.trim());
    if a.is_empty() || b.is_empty() { return false; }
    if a == b { return true; }
    for (probe, other) in [(a, b), (b, a)] {
        if let Ok(Some(snap)) = deps.terminal_io.get_terminal(probe)
            && (snap.address.as_deref().map(str::trim) == Some(other)
                || snap.name.as_deref().map(str::trim) == Some(other)
                || snap.hc_term.trim() == other)
        {
            return true;
        }
    }
    false
}

/// True iff `ledger/roster.md` already points `role` at `stagingTerm` or `hcTerm != oldTerm`.
pub fn is_roster_cutover_committed(root: &Path, role: &str, lock_value: &Value, deps: &RotateDeps) -> bool {
    let Ok(Some(active)) = roster_active_term_for_role(root, role, deps) else { return false };
    if let Some(st) = str_field(lock_value, "stagingTerm") && terms_refer_to_same(deps, &active, st) {
        return true;
    }
    if let (Some(hc), Some(old)) = (str_field(lock_value, "hcTerm"), str_field(lock_value, "oldTerm"))
        && !terms_refer_to_same(deps, hc, old)
        && terms_refer_to_same(deps, &active, hc)
    {
        return true;
    }
    false
}

/// Blocker #4: Fail-closed guarded terminal stop checking roster (`## 成员` + `## subcli`),
/// `name`+`address`, `get_terminal` health, and `codinghub.rotate_run` / `rotate_staging` ownership.
pub fn stop_terminal_guarded_checked(
    root: &Path,
    role: &str,
    candidate: &str,
    expected_run: Option<&str>,
    mode: &str,
    deps: &RotateDeps,
    on_log: &LogFn,
) -> bool {
    let cand = candidate.trim();
    if cand.is_empty() { return false; }
    let all_active = match collect_all_roster_active_terms(root, deps) {
        Ok(set) => set,
        Err(e) => {
            let msg = format!("{mode}: 无法读取花名册({e})，拒关 {cand}");
            let _ = lock::append_rotate_log(root, role, "refuse_stop_roster_unreadable", &msg);
            on_log("拒关终端（花名册不可读）", &msg);
            return false;
        }
    };
    let snap = match deps.terminal_io.get_terminal(cand) {
        Ok(Some(s)) => s,
        Ok(None) => return true,
        Err(e) => {
            let msg = format!("{mode}: get_terminal({cand}) 失败({e})，拒关");
            let _ = lock::append_rotate_log(root, role, "refuse_stop_get_failed", &msg);
            on_log("拒关终端（查询失败）", &msg);
            return false;
        }
    };
    let cand_ids: Vec<&str> = [Some(cand), snap.address.as_deref(), snap.name.as_deref(), Some(snap.hc_term.as_str())]
        .into_iter().flatten().map(str::trim).filter(|s| !s.is_empty()).collect();
    if cand_ids.iter().any(|id| term_matches_any(id, &all_active)) {
        let msg = format!("{mode}: {cand} 仍在花名册成员或 subcli 在岗名单中，拒绝停用");
        let _ = lock::append_rotate_log(root, role, "refuse_stop_active_term", &msg);
        on_log("拒绝停用花名册在岗终端", &msg);
        return false;
    }
    let mut labels = snap.labels.clone();
    if deps.hc.is_some() && !labels.contains_key(ROTATE_RUN_LABEL) && !labels.contains_key(ROTATE_STAGING_LABEL) {
        for (k, v) in deps.hc_get_obs(cand).labels {
            labels.entry(k).or_insert(v);
        }
    }
    let run_label = labels.get(ROTATE_RUN_LABEL).map(String::as_str).map(str::trim).unwrap_or("");
    let staging_label = labels.get(ROTATE_STAGING_LABEL).map(String::as_str).map(str::trim).unwrap_or("");
    let role_label = labels.get("codinghub.role").or_else(|| labels.get("codinghub.seat")).map(String::as_str).map(str::trim).unwrap_or("");
    let owner_ok = match expected_run.map(str::trim).filter(|s| !s.is_empty()) {
        Some(exp) => run_label == exp || staging_label == role,
        None => staging_label == role || (!run_label.is_empty() && run_label.starts_with(&format!("{role}:"))) || role_label == role,
    };
    if !owner_ok {
        let msg = format!("{mode}: {cand} 归属标签不匹配 (rotate_run={run_label:?} staging={staging_label:?} role={role_label:?} expected={expected_run:?})，拒关");
        let _ = lock::append_rotate_log(root, role, "refuse_stop_ownership_mismatch", &msg);
        on_log("拒绝停用归属不符终端", &msg);
        return false;
    }
    match deps.terminal_io.stop_terminal(cand) {
        Ok(()) => true,
        Err(e) => {
            let msg = format!("{mode}: stop_terminal({cand}) 失败: {e}");
            let _ = lock::append_rotate_log(root, role, "stop_terminal_failed", &msg);
            on_log("停用终端失败（已记账）", &msg);
            false
        }
    }
}

/// Blocker #4: Scan `list_terminals` for untracked staging terminals (K1 crash).
pub fn cleanup_untracked_staging_terminals(
    root: &Path,
    role: &str,
    expected_run: Option<&str>,
    mode: &str,
    deps: &RotateDeps,
    on_log: &LogFn,
) {
    let Ok(snaps) = deps.terminal_io.list_terminals(root) else { return };
    for snap in snaps {
        if !snap.live && snap.state.as_deref() == Some("exited") { continue; }
        let staging = snap.labels.get(ROTATE_STAGING_LABEL).map(String::as_str).map(str::trim).unwrap_or("");
        let run = snap.labels.get(ROTATE_RUN_LABEL).map(String::as_str).map(str::trim).unwrap_or("");
        let matches = staging == role || expected_run.map(str::trim).filter(|s| !s.is_empty()).is_some_and(|exp| run == exp);
        if !matches { continue; }
        let target = snap.address.as_deref().map(str::trim).filter(|s| !s.is_empty())
            .or_else(|| snap.name.as_deref().map(str::trim).filter(|s| !s.is_empty()))
            .unwrap_or(snap.hc_term.trim());
        if !target.is_empty() {
            let _ = stop_terminal_guarded_checked(root, role, target, expected_run, mode, deps, on_log);
        }
    }
}

pub fn cleanup_orphan_rotate_terminals(root: &Path, role: &str, deps: &RotateDeps, lock_value: Option<&Value>, mode: &str, on_log: &LogFn) {
    let run_tag = lock_value.and_then(|l| str_field(l, "rotateRun").map(str::to_string).or_else(|| str_field(l, "rotateId").map(|id| make_rotate_run_tag(role, id))));
    if let Some(l) = lock_value {
        let (hc_term, key) = (str_field(l, "hcTerm").unwrap_or(""), match mode { "cancel" | "force" => "stagingTerm", "complete" => "oldTerm", _ => "" });
        if !key.is_empty()
            && let Some(orphan) = str_field(l, key).filter(|s| *s != hc_term)
            && stop_terminal_guarded_checked(root, role, orphan, run_tag.as_deref(), mode, deps, on_log)
        {
            on_log("清理新生残留终端", &format!("{mode}: {orphan}"));
        }
    }
    if matches!(mode, "cancel" | "force") {
        cleanup_untracked_staging_terminals(root, role, run_tag.as_deref(), mode, deps, on_log);
    }
}

/// Restore all 6 `SEAT_SESSION_LABELS` on `old_term` when aborting pre-cutover.
pub fn restore_old_term_identity_labels(deps: &RotateDeps, old_term: &str, role: &str, old_native_id: Option<&str>) {
    for (k, v) in [("codinghub.seat", role), ("seat", role), ("codinghub.role", role), ("agent_panel.seat", role)] {
        set_term_label_best_effort(deps, old_term, k, v);
    }
    if let Some(oid) = old_native_id.map(str::trim).filter(|s| !s.is_empty()) {
        for k in ["codinghub.nativeId", "agent_panel.session_id"] {
            set_term_label_best_effort(deps, old_term, k, oid);
        }
    }
}

fn rebind_json_dir_field(dir: &Path, field: &str, old_terms: &[String], new_term: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for p in entries.flatten().map(|e| e.path()).filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json")) {
        let Some(mut v) = std::fs::read_to_string(&p).ok().and_then(|r| serde_json::from_str::<Value>(&r).ok()) else { continue };
        if v.get(field).and_then(Value::as_str).is_some_and(|cur| old_terms.iter().any(|o| o == cur))
            && let Some(obj) = v.as_object_mut()
        {
            obj.insert(field.into(), Value::String(new_term.into()));
            if let Ok(s) = serde_json::to_string_pretty(&v) { let _ = lock::atomic_write_text(&p, &s); }
        }
    }
}

/// Blocker #8: Rebind `parentTerm` & `parentNativeId` in `work/subcli/jobs/*/meta.json` atomically for `parentName == role`.
pub fn rebind_subcli_jobs_parent_term(root: &Path, role: &str, old_terms: &[String], new_term: &str, new_native_id: Option<&str>) {
    let Ok(entries) = std::fs::read_dir(root.join("work").join("subcli").join("jobs")) else { return };
    let new_nid = new_native_id.map(str::trim).filter(|s| !s.is_empty());
    for entry in entries.flatten() {
        let meta_path = entry.path().join("meta.json");
        if !meta_path.is_file() { continue; }
        let raw = match std::fs::read_to_string(&meta_path) {
            Ok(r) => r,
            Err(e) => { let _ = lock::append_rotate_log(root, role, "rebind_subcli_meta_read_error", &format!("{}: {e}", meta_path.display())); continue; }
        };
        let mut v: Value = match serde_json::from_str(&raw) {
            Ok(val) => val,
            Err(e) => { let _ = lock::append_rotate_log(root, role, "rebind_subcli_meta_corrupt", &format!("{}: {e}", meta_path.display())); continue; }
        };
        if v.get("parentName").and_then(Value::as_str).map(str::trim) == Some(role)
            && v.get("parentTerm").and_then(Value::as_str).is_some_and(|cur| old_terms.iter().any(|o| o == cur))
            && let Some(obj) = v.as_object_mut()
        {
            obj.insert("parentTerm".into(), Value::String(new_term.into()));
            if let Some(nid) = new_nid { obj.insert("parentNativeId".into(), Value::String(nid.into())); }
            if let Ok(s) = serde_json::to_string_pretty(&v) { let _ = lock::atomic_write_text(&meta_path, &s); }
        }
    }
}

pub fn rebind_seat_term_references(root: &Path, role: &str, old_term: &str, old_aliases: &[&str], new_term: &str) {
    rebind_seat_term_references_with_native(root, role, old_term, old_aliases, new_term, None);
}

pub fn rebind_seat_term_references_with_native(root: &Path, role: &str, old_term: &str, old_aliases: &[&str], new_term: &str, new_native_id: Option<&str>) {
    let mut olds: Vec<String> = Vec::new();
    for t in std::iter::once(old_term).chain(old_aliases.iter().copied()).map(str::trim).filter(|s| !s.is_empty()) {
        if !olds.iter().any(|x| x == t) { olds.push(t.into()); }
    }
    let dir = lock::mail_dir(root, role);
    rebind_json_dir_field(&dir.join("queue"), "targetTerm", &olds, new_term);
    rebind_json_dir_field(&dir.join(".stash"), "term", &olds, new_term);
    let (mut ledger, mut changed) = (codinghub_mail::steps::confirm::read_stuck_ledger(root), false);
    for item in &mut ledger.reminders {
        if item.role == role && item.term.as_deref().is_some_and(|cur| olds.iter().any(|o| o == cur)) {
            item.term = Some(new_term.into());
            changed = true;
        }
    }
    if changed { let _ = codinghub_mail::steps::confirm::save_mail_stuck_ledger(root, &ledger); }
    rebind_subcli_jobs_parent_term(root, role, &olds, new_term, new_native_id);
}

struct PtyLockGuard<'a> { deps: &'a RotateDeps, term: String, owns_labels: bool }
impl<'a> PtyLockGuard<'a> {
    fn try_acquire(deps: &'a RotateDeps, term: &str, reason: &str) -> Option<Self> {
        let obs = get_term_obs(deps, term);
        if obs.error {
            let ok_via_t = deps.screen_transport.as_ref().is_some_and(|t| t.run_hc(&["get".into(), term.into()], 5_000).status == 0);
            return ok_via_t.then(|| Self { deps, term: term.to_string(), owns_labels: false });
        }
        let map: Map<String, Value> = obs.labels.iter().map(|(k, v)| (k.clone(), Value::String(v.clone()))).collect();
        if parse_pty_lock_from_labels(&map, deps.now_ms()).is_some() { return None; }
        for (k, v) in [
            (PTY_LOCK_LABEL, reason.to_string()),
            (PTY_LOCK_MSG_LABEL, reason.to_string()),
            (PTY_LOCK_AT_LABEL, deps.now_ms().to_string()),
            (PTY_LOCK_TTL_LABEL, PTY_LOCK_DEFAULT_TTL_MS.to_string()),
        ] {
            set_term_label_best_effort(deps, term, k, &v);
        }
        Some(Self { deps, term: term.to_string(), owns_labels: true })
    }
}
impl Drop for PtyLockGuard<'_> {
    fn drop(&mut self) {
        if !self.owns_labels { return; }
        for k in [PTY_LOCK_LABEL, PTY_LOCK_MSG_LABEL, PTY_LOCK_AT_LABEL, PTY_LOCK_TTL_LABEL] {
            set_term_label_best_effort(self.deps, &self.term, k, "");
        }
    }
}

/// Blocker #6: `agy` watch re-arm acquires `pty_lock`, re-reads input (`ready`|`placeholder`), sends `/watch`.
pub fn rearm_agy_watch_when_idle(root: &Path, role: &str, t_new: &str, prompt: &str, deps: &RotateDeps, on_log: &LogFn) {
    let (poll_ms, deadline) = (deps.poll_ms().max(1), deps.now_ms() + deps.agy_rearm_timeout_ms.unwrap_or(180_000) as i64);
    loop {
        let obs = get_term_obs(deps, t_new);
        let st = obs.status_state().unwrap_or_default().to_ascii_lowercase();
        let (screen, pair) = read_screen_and_pair(deps, t_new, "agy");
        if !obs.error && (st.is_empty() || matches!(st.as_str(), "idle" | "done" | "ready"))
            && !is_blocking_modal_screen(&screen) && pair.error.is_none()
            && matches!(pair.rec.state.as_str(), "ready" | "placeholder")
            && let Some(_guard) = PtyLockGuard::try_acquire(deps, t_new, "agy_watch_rearm")
        {
            let (screen2, pair2) = read_screen_and_pair(deps, t_new, "agy");
            if !is_blocking_modal_screen(&screen2) && pair2.error.is_none()
                && matches!(pair2.rec.state.as_str(), "ready" | "placeholder")
            {
                if let Err(e) = send_text_and_enter(deps, t_new, prompt) {
                    let _ = lock::append_rotate_log(root, role, "agy_watch_rearm_failed", &e);
                }
                return;
            }
        }
        if deps.now_ms() >= deadline || !deps.sleep_interruptible_ms(poll_ms) {
            let _ = lock::append_rotate_log(root, role, "agy_watch_rearm_skipped_timeout", "fallback_to_terminal_mail");
            on_log("agy 补布防等待超时，退回终端打字收信", t_new);
            return;
        }
    }
}

/// Compute per-seat `agy` watch prompt via `assemble_mail_channel_inject` (never global `deps.env`).
pub fn compute_seat_agy_watch_prompt(root: &Path, role: &str, cwd: Option<&Path>, deps: &RotateDeps) -> Option<String> {
    let opts = codinghub_engines::MailInjectOptions {
        seat_key: Some(role.into()),
        project_root: Some(root.to_path_buf()),
        cwd: Some(cwd.unwrap_or(root).to_path_buf()),
        pane_wrapped: resolve_pane_launcher_default("agy", deps).is_some(),
        ..Default::default()
    };
    let plan = codinghub_engines::assemble_mail_channel_inject("agy", "rotate", &opts).ok()?;
    codinghub_engines::mail_inject::build_agy_watch_restart_prompt(&plan.env)
}

fn paste_stashed_once(
    root: &Path, role: &str, term: &str, engine: &str, joined: &str,
    ids: &[String], deps: &RotateDeps, t_ref: &dyn ScreenTransport, on_log: &LogFn, bg: bool,
) -> Option<bool> {
    let _guard = PtyLockGuard::try_acquire(deps, term, "rotate_draft_restore")?;
    let (screen, pair) = read_screen_and_pair(deps, term, engine);
    if is_blocking_modal_screen(&screen) || pair.error.is_some() || !matches!(pair.rec.state.as_str(), "ready" | "placeholder") {
        return None;
    }
    let res = paste_draft_verified(t_ref, term, engine, &codinghub_mail::input::lib::get_input_spec(engine), joined);
    if res.ok {
        let via = res.verified_via.as_deref().unwrap_or("exact");
        for id in ids { delete_stash_files(root, role, id); }
        let msg = format!("via={via} chars={}", joined.chars().count());
        let _ = lock::append_rotate_log(root, role, if bg { "draft_restored_verified_bg" } else { "draft_restored_verified" }, &msg);
        on_log("已无回车还回草稿（paste_draft_verified）", &msg);
        Some(true)
    } else {
        let detail = format!("reason={} phase={}", res.reason.as_deref().unwrap_or("paste_failed"), res.phase.as_deref().unwrap_or("unknown"));
        let _ = lock::append_rotate_log(root, role, "draft_restore_failed", &detail);
        on_log("草稿粘贴回新终端失败（暂存文件已保留）", &detail);
        Some(false)
    }
}

/// Blocker #6 + Extra #1: `pty_lock`-guarded draft restore after `--complete`.
/// Cross-engine keeps `df7c21a9` behavior; same-engine deletes `.stash` on `res.ok` (incl. `collapsed`)
/// and offloads to a bounded background thread when `t_new` is busy or `pty_lock` is held.
pub fn restore_stashed_draft_after_complete(
    root: &Path, role: &str, term: &str, engine: &str, cross_engine: bool, deps: &RotateDeps, on_log: &LogFn,
) -> handoff::RestoreDraftOutcome {
    if cross_engine { return handoff::restore_stashed_draft_if_any(root, role, term, deps, on_log, Some(engine)); }
    let Some(transport) = &deps.screen_transport else {
        return handoff::restore_stashed_draft_if_any(root, role, term, deps, on_log, Some(engine));
    };
    let stashes: Vec<_> = list_stashes(root, role).into_iter().filter(|s| s.meta.state == "pending_restore" || s.meta.state == "manual_clear").collect();
    if stashes.is_empty() { return handoff::restore_stashed_draft_if_any(root, role, term, deps, on_log, Some(engine)); }
    let joined = stashes.iter().map(|s| s.text.as_str()).collect::<Vec<_>>().join("\n");
    let ids: Vec<String> = stashes.iter().map(|s| s.meta.stash_id.clone()).collect();
    if let Some(ok) = paste_stashed_once(root, role, term, engine, &joined, &ids, deps, transport.as_ref(), on_log, false) {
        return handoff::RestoreDraftOutcome { restored: ok };
    }
    let (r_bg, role_bg, term_bg, eng_bg, deps_bg) = (root.to_path_buf(), role.to_string(), term.to_string(), engine.to_string(), deps.clone());
    let timeout_ms = deps.env.get("ROTATE_DRAFT_RESTORE_TIMEOUT_MS").and_then(|v| v.trim().parse::<i64>().ok()).filter(|v| *v > 0).unwrap_or(60_000);
    let _ = lock::append_rotate_log(root, role, "draft_restore_deferred_bg", term);
    std::thread::spawn(move || {
        let Some(t_bg) = &deps_bg.screen_transport else { return };
        let (deadline, poll) = (deps_bg.now_ms() + timeout_ms, deps_bg.poll_ms().max(20));
        while deps_bg.now_ms() < deadline {
            let cur: Vec<_> = list_stashes(&r_bg, &role_bg).into_iter().filter(|s| s.meta.state == "pending_restore" || s.meta.state == "manual_clear").collect();
            if cur.is_empty() { return; }
            let (cur_joined, cur_ids) = (cur.iter().map(|s| s.text.as_str()).collect::<Vec<_>>().join("\n"), cur.iter().map(|s| s.meta.stash_id.clone()).collect::<Vec<String>>());
            if paste_stashed_once(&r_bg, &role_bg, &term_bg, &eng_bg, &cur_joined, &cur_ids, &deps_bg, t_bg.as_ref(), &noop_log(), true).is_some() { return; }
            if !deps_bg.sleep_interruptible_ms(poll) { return; }
        }
    });
    handoff::RestoreDraftOutcome { restored: false }
}

pub struct PostCutoverParams<'a> {
    pub root: &'a Path, pub role: &'a str, pub old_term: &'a str, pub old_aliases: Vec<String>,
    pub t_new: &'a str, pub new_id: &'a str, pub engine: &'a str, pub launch_engine: &'a str,
    pub rotate_id: &'a str, pub iso_script_path: Option<PathBuf>, pub staging_script_path: Option<PathBuf>,
    pub launch_script_path: Option<PathBuf>, pub extra_args: &'a [String], pub disable_native: bool,
    pub target_profile_id: &'a str, pub resolved_profile: Option<&'a ResolvedProfile>,
    pub explicit_agent_choice: bool, pub cwd: Option<PathBuf>, pub spawn_agy_bg: bool,
}

/// Blocker #5: Shared idempotent post-cutover tail for normal cutover and crash resume.
pub fn execute_committed_cutover_tail(p: &PostCutoverParams<'_>, deps: &RotateDeps, on_log: &LogFn) {
    let run_tag = make_rotate_run_tag(p.role, p.rotate_id);
    for sp in [&p.staging_script_path, &p.launch_script_path].into_iter().flatten() { let _ = std::fs::remove_file(sp); }
    let mut pending_iso_rewrite: Option<Value> = None;
    if let Some(iso_path) = &p.iso_script_path && iso_path.is_file() {
        let launcher = resolve_pane_launcher_default(p.engine, deps);
        let mut rw = rewrite_run_session_script(p.engine, iso_path, Some(p.new_id), p.extra_args, p.disable_native, launcher.as_deref());
        if !rw.ok { rw = rewrite_run_session_script(p.engine, iso_path, Some(p.new_id), p.extra_args, p.disable_native, launcher.as_deref()); }
        if !rw.ok {
            let r = rw.reason.unwrap_or_else(|| "iso_script_rewrite_failed".into());
            let _ = lock::append_rotate_log(p.root, p.role, "iso_script_rewrite_failed_after_cutover", &r);
            on_log("切流后更新 run-session.sh 失败（已登记待补救）", &r);
            pending_iso_rewrite = Some(serde_json::json!({ "scriptPath": iso_path.to_string_lossy(), "engine": p.engine, "newId": p.new_id, "disableNative": p.disable_native }));
        }
    }
    if !p.old_term.is_empty() && p.old_term != p.t_new {
        for key in SEAT_SESSION_LABELS { set_term_label_best_effort(deps, p.old_term, key, ""); }
        set_term_label_best_effort(deps, p.old_term, LIFECYCLE_LABEL, "");
        set_term_label_best_effort(deps, p.old_term, ROTATE_RUN_LABEL, &run_tag);
    }
    for (k, v) in [
        ("codinghub.seat", p.role), ("seat", p.role), ("codinghub.role", p.role), ("agent_panel.seat", p.role),
        ("agent_panel.session_id", p.new_id), ("codinghub.nativeId", p.new_id), ("agent_panel.agent", p.launch_engine),
        ("codinghub.engine", p.launch_engine), (LIFECYCLE_LABEL, "rotating"), (ROTATE_STAGING_LABEL, ""),
    ] {
        if !v.is_empty() || k == ROTATE_STAGING_LABEL { set_term_label_best_effort(deps, p.t_new, k, v); }
    }
    if let Some(prof) = p.resolved_profile.filter(|pr| pr.ok && !pr.kind.is_empty()) {
        if prof.kind == "native" {
            for k in ["agent_panel.profile_id", "agent_panel.profile_name", "agent_panel.account_home", "agent_panel.instance_dir", "codinghub.agy_home"] {
                set_term_label_best_effort(deps, p.t_new, k, "");
            }
        } else {
            let (acct, inst) = (prof.account_home.as_deref().unwrap_or(""), prof.instance_dir.as_deref().unwrap_or(""));
            for (k, v) in [("agent_panel.profile_id", p.target_profile_id), ("agent_panel.account_home", acct), ("agent_panel.instance_dir", inst), ("codinghub.agy_home", if p.launch_engine == "agy" { acct } else { "" })] {
                set_term_label_best_effort(deps, p.t_new, k, v);
            }
        }
    } else if p.launch_engine == "agy" && p.explicit_agent_choice {
        set_term_label_best_effort(deps, p.t_new, "codinghub.agy_home", &resolve_agy_actual_home(p.t_new, deps).to_string_lossy());
    }
    let alias_refs: Vec<&str> = p.old_aliases.iter().map(String::as_str).collect();
    if !p.old_term.is_empty() { rebind_seat_term_references_with_native(p.root, p.role, p.old_term, &alias_refs, p.t_new, Some(p.new_id)); }
    let handoff_dir = p.root.join("work").join("handoffs").join(lock::sanitize_role(p.role));
    if handoff_dir.join("LATEST.md").exists() && !p.new_id.is_empty() { let _ = patch_latest_new_session_id(&handoff_dir, p.new_id, deps); }
    let mut lock_patch = serde_json::json!({
        "phase": "awaiting_new", "phaseStartedAt": deps.now_ms(), "hcTerm": p.t_new,
        "oldTerm": p.old_term, "stagingTerm": Value::Null, "newNativeId": p.new_id,
        "rotateRun": run_tag, "heartbeatAt": deps.now_ms(),
    });
    if let Some(pend) = pending_iso_rewrite && let Some(m) = lock_patch.as_object_mut() { m.insert("isoScriptPendingRewrite".into(), pend); }
    let _ = lock::write_rotate_lock(p.root, p.role, &lock_patch);
    if let Ok(pending) = handoff::pending_handoff_path(p.root, p.role) { let _ = std::fs::remove_file(pending); }
    if !p.old_term.is_empty() && !terms_refer_to_same(deps, p.old_term, p.t_new) {
        let verify_home = p.resolved_profile.and_then(|pr| pr.account_home.as_deref()).filter(|s| !s.is_empty()).map(PathBuf::from).unwrap_or_else(|| deps.home_dir_path());
        if let Err(reason) = verify_green_healthy_now(deps, p.t_new, p.launch_engine, Some(p.new_id), Some(&verify_home), p.cwd.as_deref()) {
            let _ = lock::append_rotate_log(p.root, p.role, "green_unhealthy_before_stop_old", &reason);
            on_log("关旧终端前复核新终端异常（暂保留旧终端）", &reason);
        } else {
            stop_terminal_guarded_checked(p.root, p.role, p.old_term, Some(&run_tag), "cutover_stop_old", deps, on_log);
        }
    }
    if p.launch_engine == "agy" && let Some(prompt) = compute_seat_agy_watch_prompt(p.root, p.role, p.cwd.as_deref(), deps) {
        if p.spawn_agy_bg {
            let (r_bg, role_bg, t_bg, deps_bg) = (p.root.to_path_buf(), p.role.to_string(), p.t_new.to_string(), deps.clone());
            std::thread::spawn(move || rearm_agy_watch_when_idle(&r_bg, &role_bg, &t_bg, &prompt, &deps_bg, &noop_log()));
        } else {
            rearm_agy_watch_when_idle(p.root, p.role, p.t_new, &prompt, deps, on_log);
        }
    }
}

/// Blocker #7: ONLY triggers when `phase == "cutover_roster"` (never on normal `awaiting_new` `--complete`).
pub fn finish_committed_cutover_if_needed(root: &Path, role: &str, lock_value: &Value, deps: &RotateDeps, on_log: &LogFn) -> bool {
    if str_field(lock_value, "phase") != Some("cutover_roster") || !is_roster_cutover_committed(root, role, lock_value, deps) {
        return false;
    }
    let Some(t_new) = str_field(lock_value, "stagingTerm").or_else(|| str_field(lock_value, "hcTerm")) else { return false };
    let old_term = str_field(lock_value, "oldTerm").unwrap_or("");
    let new_id = str_field(lock_value, "newNativeId").unwrap_or("");
    let engine = str_field(lock_value, "engine").unwrap_or("");
    let rotate_id = str_field(lock_value, "rotateId").unwrap_or("resume");
    let old_aliases: Vec<String> = lock_value.get("oldAliases").and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default();
    execute_committed_cutover_tail(
        &PostCutoverParams {
            root, role, old_term, old_aliases, t_new, new_id, engine, launch_engine: engine, rotate_id,
            iso_script_path: str_field(lock_value, "isoScriptPath").map(PathBuf::from),
            staging_script_path: str_field(lock_value, "stagingScriptPath").map(PathBuf::from),
            launch_script_path: str_field(lock_value, "launchScriptPath").map(PathBuf::from),
            extra_args: &[], disable_native: lock_value.get("disableNative").and_then(Value::as_bool).unwrap_or(false),
            target_profile_id: "", resolved_profile: None, explicit_agent_choice: false, cwd: Some(root.to_path_buf()), spawn_agy_bg: true,
        },
        deps, on_log,
    );
    let _ = lock::append_rotate_log(root, role, "blue_green_cutover_resumed", &format!("{old_term} -> {t_new}"));
    on_log("蓝绿切流断点续完", &format!("{old_term} → {t_new}"));
    true
}

/// Blocker #3: Reconcile a dead worker's `.rotate.lock` (watchdog, SIGTERM abort, startup recovery).
/// Returns `true` if roster already cut over (kept at `awaiting_new`), `false` if rolled back & unlocked.
pub fn reconcile_dead_worker_rotate_lock(root: &Path, role: &str, lock_value: &Value, deps: &RotateDeps, on_log: &LogFn) -> bool {
    if is_roster_cutover_committed(root, role, lock_value, deps) {
        let _ = finish_committed_cutover_if_needed(root, role, lock_value, deps, on_log);
        return true;
    }
    let run_tag = str_field(lock_value, "rotateRun").map(str::to_string)
        .or_else(|| str_field(lock_value, "rotateId").map(|rid| make_rotate_run_tag(role, rid)));
    if let Some(st) = str_field(lock_value, "stagingTerm") {
        let _ = stop_terminal_guarded_checked(root, role, st, run_tag.as_deref(), "reconcile_dead_worker", deps, on_log);
    }
    cleanup_untracked_staging_terminals(root, role, run_tag.as_deref(), "reconcile_dead_worker_scan", deps, on_log);
    for k in ["stagingScriptPath", "launchScriptPath"] {
        if let Some(sp) = str_field(lock_value, k) { let _ = std::fs::remove_file(sp); }
    }
    let old_term = str_field(lock_value, "oldTerm").map(str::to_string)
        .or_else(|| roster_active_term_for_role(root, role, deps).ok().flatten());
    if let Some(ot) = old_term.as_deref().filter(|s| !s.is_empty()) {
        if str_field(lock_value, "oldTerm").is_some() { restore_old_term_identity_labels(deps, ot, role, str_field(lock_value, "oldNativeId")); }
        let _ = lock::set_hc_lifecycle_deps(deps, ot, Some(""));
    }
    let _ = lock::delete_rotate_lock(root, role);
    false
}

/// Startup stale-lock recovery: returns `true` if lock deleted/unlocked, `false` if cutover resumed.
pub fn recover_stale_rotate_lock(root: &Path, role: &str, lock_value: &Value, deps: &RotateDeps, on_log: &LogFn) -> bool {
    !reconcile_dead_worker_rotate_lock(root, role, lock_value, deps, on_log)
}

/// Blocker #5: Verify isolated `run-session.sh` no longer points to `old_id` before deleting `old_id`.
pub fn verify_iso_script_updated_before_delete_old(
    root: &Path, role: &str, engine: &str, old_id: &str, new_id: Option<&str>,
    g_labels: &BTreeMap<String, String>, lock_value: Option<&Value>, deps: &RotateDeps, on_log: &LogFn,
) -> bool {
    let script_path = lock_value.and_then(|l| l.pointer("/isoScriptPendingRewrite/scriptPath")).and_then(Value::as_str).map(PathBuf::from)
        .or_else(|| lock_value.and_then(|l| str_field(l, "isoScriptPath")).map(PathBuf::from))
        .or_else(|| g_labels.get("agent_panel.instance_dir").map(|s| s.trim()).filter(|s| !s.is_empty()).map(|d| PathBuf::from(d).join("run-session.sh")));
    let Some(sp) = script_path.filter(|p| p.is_file()) else { return true };
    let contains_old = |p: &Path| std::fs::read_to_string(p).map(|t| !old_id.is_empty() && t.contains(old_id)).unwrap_or(true);
    if !contains_old(&sp) { return true; }
    if let Some(nid) = new_id.filter(|s| !s.is_empty()) {
        let disable_native = lock_value.and_then(|l| l.pointer("/isoScriptPendingRewrite/disableNative").or_else(|| l.get("disableNative"))).and_then(Value::as_bool).unwrap_or(false);
        let launcher = resolve_pane_launcher_default(engine, deps);
        let rw = rewrite_run_session_script(engine, &sp, Some(nid), &[], disable_native, launcher.as_deref());
        if rw.ok && !contains_old(&sp) { return true; }
    }
    let msg = format!("run-session.sh ({}) 仍指向旧会话 {old_id}，保留旧会话不删", sp.display());
    let _ = lock::append_rotate_log(root, role, "skip_delete_old_session_iso_script_stale", &msg);
    on_log("跳过删除老会话（run-session.sh 未更新）", &msg);
    false
}

/// Blocker #2 helper for `cmd_cancel` / `cmd_force`: if roster cutover already committed,
/// resume cutover and return the friendly awaiting-complete outcome without deleting lock.
pub fn try_resume_committed_outcome(
    root: &Path, role: &str, prev_lock: &Value, mode: &str, deps: &RotateDeps, on_log: &LogFn,
) -> Result<Option<super::prepare::CmdActionOutcome>, RotateCliError> {
    if !is_roster_cutover_committed(root, role, prev_lock, deps) { return Ok(None); }
    let t_new = str_field(prev_lock, "hcTerm").or_else(|| str_field(prev_lock, "stagingTerm")).unwrap_or("");
    let obs = get_term_obs(deps, t_new);
    if obs.error && !is_term_explicitly_missing(deps, t_new, &obs) { return Err(fail_cli(7, format!("✗ {role} 终端 {t_new} 查询失败（{}），未改动锁与花名册，请稍后重试", obs.error_display()))); }
    let phase = str_field(prev_lock, "phase").unwrap_or("");
    let (lock_blocked, label_blocked) = (prev_lock.get("blocked") == Some(&Value::Bool(true)) || phase == "rotate_failed", !obs.error && obs.labels.get(LIFECYCLE_LABEL).map(String::as_str) == Some("rotating_blocked"));
    let stuck_or_dead = lock_blocked || label_blocked || is_term_exited(&obs) || is_term_explicitly_missing(deps, t_new, &obs);
    let resumed = finish_committed_cutover_if_needed(root, role, prev_lock, deps, on_log);
    if stuck_or_dead { return Ok(None); }
    let msg = if !resumed { format!("ℹ {role} 未改动（新会话健康且等待 --complete，已保护未覆盖/未解封）") } else if mode == "force" {
        format!("✓ {role} 已切流到新终端，已续完切流收尾（未启动二次轮换），请等待新会话执行 --complete")
    } else {
        format!("✓ {role} 花名册已切流到新终端，无法回滚；已续完切流收尾并保留 awaiting_new 锁，请等待新会话执行 --complete")
    };
    Ok(Some(super::prepare::CmdActionOutcome { started: false, pid: None, exit_code: 0, stdout: Some(msg), new_native_id: None }))
}

/// Blocker #3 helper for `watchdog.rs`: reconcile a dead blue-green worker without core restart.
pub fn try_reconcile_dead_worker_from_watchdog(
    root: &Path, role: &str, proc_root: &Path, env: &HashMap<String, String>,
    terminal_io: Arc<dyn crate::traits::TerminalIo>, mail_sender: Arc<dyn crate::traits::MailSender>,
) -> bool {
    let Some(bg_lock) = lock::read_rotate_lock(root, role) else { return false };
    let is_bg = str_field(&bg_lock, "stagingTerm").is_some() || str_field(&bg_lock, "phase") == Some("cutover_roster");
    if !is_bg { return false; }
    let pid = bg_lock.get("pid").and_then(Value::as_i64).unwrap_or(0);
    if crate::revive::is_pid_alive(pid, proc_root) && lock::lock_pid_start_matches(&bg_lock, proc_root) { return false; }
    let mut rdeps = RotateDeps::new(terminal_io, mail_sender);
    rdeps.env = env.clone();
    rdeps.proc_root = Some(proc_root.to_path_buf());
    let _ = reconcile_dead_worker_rotate_lock(root, role, &bg_lock, &rdeps, &noop_log());
    true
}
