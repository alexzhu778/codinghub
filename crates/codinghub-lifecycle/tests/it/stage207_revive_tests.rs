//! Stage 207-S2 (T892 + R2) integration tests: k01-k08, real CLI samples 1/3,
//! separate seat-session-presence.json atomic/corrupt/sticky invariants,
//! pane-first env probe priority, trust-prompt false-positive guards, and
//! end-to-end `heal_member` 0-turn cold-start tests for claude and codex.

use codinghub_lifecycle::revive::{
    HealContext, NativeProbe, NeedsHealOptions, ReviveMemberObs, RuntimeOverride, heal_member,
    needs_heal, resume_argv_tokens,
};
use codinghub_lifecycle::revive_probe::{
    BLOCKED_DIR_TRUST_REASON, MissingNativeDisposition, PRESENCE_REL_PATH, build_native_probe,
    classify_missing_native_session, claude_session_has_prompted_at, is_trust_block_observation,
    is_trust_block_status, presence_file_path, read_presence_map, record_seat_presence,
    strip_resume_args_for_cold_start,
};
mod s210_s2;
use codinghub_lifecycle::roster::{self, RosterMember};
use codinghub_lifecycle::traits::{
    TerminalIo, TerminalSnapshot, TerminalStartOutcome, TerminalStartRequest,
};
use codinghub_lifecycle::watchdog::TerminalObservation;
use codinghub_rpc_types::CoreRpcError;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

// Verbatim JSON from Sample 1: claude-0turn-vs-1turn.txt
const CLAUDE_SAMPLE_SID: &str = "fb566631-eff3-41d6-9113-93a8dc412dd6";
const CLAUDE_SAMPLE_0TURN_JSON: &str = r#"{"pid":104709,"sessionId":"fb566631-eff3-41d6-9113-93a8dc412dd6","cwd":"/home/user/tmp/codinghub-test/s207-samples/claude-dir-1798448091-104685","startedAt":1798448092112,"procStart":"13828140","version":"2.1.354","peerProtocol":1,"peerFeatures":["notify_idle","reply_across_default_dirs","artifact_yield"],"kind":"interactive","entrypoint":"cli","pidDomain":"linux:490622badfce463fbee5ad34cf1e600e:pid:[4026531836]","asksForConvertedSkills":null,"messagingSocketPath":"/home/user/tmp/codinghub-test/s207-samples/run/cc-socks/104709.sock","name":"claude-dir-1798448091-104685-8d","nameSource":"derived","nameSince":1798448092112,"status":"idle","updatedAt":1798448092065,"statusUpdatedAt":1798448092065}"#;
const CLAUDE_SAMPLE_1TURN_JSON: &str = r#"{"pid":104709,"sessionId":"fb566631-eff3-41d6-9113-93a8dc412dd6","cwd":"/home/user/tmp/codinghub-test/s207-samples/claude-dir-1798448091-104685","startedAt":1798448092112,"procStart":"13828140","version":"2.1.354","peerProtocol":1,"peerFeatures":["notify_idle","reply_across_default_dirs","artifact_yield"],"kind":"interactive","entrypoint":"cli","pidDomain":"linux:490622badfce463fbee5ad34cf1e600e:pid:[4026531836]","asksForConvertedSkills":null,"messagingSocketPath":"/home/user/tmp/codinghub-test/s207-samples/run/cc-socks/104709.sock","name":"claude-dir-1798448091-104685-8d","nameSource":"derived","nameSince":1798448092112,"status":"idle","updatedAt":1798448103653,"statusUpdatedAt":1798448103653,"promptedAt":1798448095005}"#;

// Verbatim screen text from Sample 3: agy-untrusted-screen.txt
const AGY_UNTRUSTED_SCREEN: &str = "\
Accessing workspace:

/home/user/tmp/codinghub-test/s207-samples/agy-untrusted-1798448091-104685

Do you trust the contents of this project?

Antigravity CLI requires permission to read, edit, and execute files here.

> Yes, I trust this folder
  No, exit

  ↑/↓ Navigate · enter Confirm";

fn probe_with_claude_dir(cfg: &Path, home: &Path) -> NativeProbe {
    NativeProbe { claude_config_dir: Some(cfg.to_path_buf()), host_home: Some(home.to_path_buf()), home: Some(home.to_string_lossy().to_string()), ..Default::default() }
}

fn write_claude_session_json(cfg_dir: &Path, pid: &str, json: &str) {
    let dir = cfg_dir.join("sessions"); fs::create_dir_all(&dir).unwrap(); fs::write(dir.join(format!("{pid}.json")), json).unwrap();
}

fn write_proc_environ(proc_root: &Path, pid: i64, content: &[u8]) {
    let dir = proc_root.join(pid.to_string()); fs::create_dir_all(&dir).unwrap(); fs::write(dir.join("environ"), content).unwrap();
}

#[test]
fn k01_presence_zero_turn_allows_cold_start_and_strips_resume() {
    let tmp = TempDir::new().unwrap();
    let cfg = tmp.path().join("claude-cfg");
    write_claude_session_json(&cfg, "104709", CLAUDE_SAMPLE_0TURN_JSON);
    let _ = record_seat_presence(tmp.path(), "lead", Some("claude"), CLAUDE_SAMPLE_SID, false, 1000).unwrap();
    let probe = probe_with_claude_dir(&cfg, tmp.path());
    assert!(!claude_session_has_prompted_at(&probe, CLAUDE_SAMPLE_SID));
    assert_eq!(
        classify_missing_native_session(tmp.path(), "lead", Some("claude"), Some(CLAUDE_SAMPLE_SID), &probe),
        MissingNativeDisposition::ColdStartZeroTurn { old_native_id: CLAUDE_SAMPLE_SID.to_string() }
    );
    let toks: Vec<String> = ["claude", "--resume", CLAUDE_SAMPLE_SID, "--model", "opus"]
        .into_iter().map(str::to_string).collect();
    assert_eq!(strip_resume_args_for_cold_start(&toks, CLAUDE_SAMPLE_SID), vec!["claude", "--model", "opus"]);
}

#[test]
fn k02_strip_resume_args_for_cold_start_covers_real_generated_engine_argvs() {
    let old_sid = "sess-old-123";
    for engine in ["claude", "codex", "agy", "pi"] {
        for full_access in [false, true] {
            let toks = resume_argv_tokens(Some(engine), Some(old_sid), full_access, false)
                .unwrap_or_else(|| panic!("{engine} full_access={full_access} missing generated tokens"));
            assert!(toks.iter().any(|t| t == old_sid), "{engine} {full_access} generator missing old sid: {toks:?}");
            let out = strip_resume_args_for_cold_start(&toks, old_sid);
            assert!(!out.iter().any(|t| t == old_sid), "{engine} {full_access} leaked old sid: {out:?}");
            for bad in ["resume", "--resume", "-r", "--session", "--session-id", "--conversation"] {
                assert!(!out.iter().any(|t| t == bad), "{engine} {full_access} leaked {bad}: {out:?}");
            }
            let expected: Vec<String> = match (engine, full_access) {
                ("claude", false) => vec!["claude"],
                ("claude", true) => vec!["claude", "--dangerously-skip-permissions"],
                ("codex", false) => vec!["codex"],
                ("codex", true) => vec!["codex", "--dangerously-bypass-approvals-and-sandbox"],
                ("agy", false) => vec!["agy"],
                ("agy", true) => vec!["agy", "--dangerously-skip-permissions"],
                ("pi", false) | ("pi", true) => vec!["pi"],
                _ => unreachable!(),
            }.into_iter().map(str::to_string).collect();
            assert_eq!(out, expected, "{engine} {full_access} stripped args mismatch");
        }
    }
}

#[test]
fn k02_claude_sample1_1turn_prompted_at_refuses_cold_start() {
    let tmp = TempDir::new().unwrap();
    let cfg = tmp.path().join("claude-cfg");
    write_claude_session_json(&cfg, "104709", CLAUDE_SAMPLE_1TURN_JSON);
    // Even if presence mistakenly says absent+unseen, promptedAt MUST fail-closed to broken.
    let _ = record_seat_presence(tmp.path(), "lead", Some("claude"), CLAUDE_SAMPLE_SID, false, 1000).unwrap();
    let probe = probe_with_claude_dir(&cfg, tmp.path());
    assert!(claude_session_has_prompted_at(&probe, CLAUDE_SAMPLE_SID));
    assert!(matches!(
        classify_missing_native_session(tmp.path(), "lead", Some("claude"), Some(CLAUDE_SAMPLE_SID), &probe),
        MissingNativeDisposition::Broken { reason: "broken", .. }
    ));
}

#[test]
fn k03_sticky_transcript_seen_never_flips_back_and_blocks_cold_start() {
    let tmp = TempDir::new().unwrap();
    let r1 = record_seat_presence(tmp.path(), "dev", Some("claude"), "sid-1", false, 100).unwrap().unwrap();
    assert!(!r1.transcript_seen && r1.checked_alive_absent);
    let r2 = record_seat_presence(tmp.path(), "dev", Some("claude"), "sid-1", true, 200).unwrap().unwrap();
    assert!(r2.transcript_seen);
    // Subsequent absent observation MUST keep transcript_seen = true (sticky).
    let r3 = record_seat_presence(tmp.path(), "dev", Some("claude"), "sid-1", false, 300).unwrap().unwrap();
    assert!(r3.transcript_seen);
    let probe = NativeProbe::default();
    assert!(matches!(
        classify_missing_native_session(tmp.path(), "dev", Some("claude"), Some("sid-1"), &probe),
        MissingNativeDisposition::Broken { reason: "broken", .. }
    ));
}

#[test]
fn k04_mismatched_or_invalid_native_id_refuses_cold_start() {
    let tmp = TempDir::new().unwrap();
    let _ = record_seat_presence(tmp.path(), "dev", Some("claude"), "sid-old", false, 100).unwrap();
    assert!(record_seat_presence(tmp.path(), "dev", Some("claude"), "—", false, 101).unwrap().is_none());
    assert!(record_seat_presence(tmp.path(), "dev", Some("claude"), "?", false, 102).unwrap().is_none());
    let probe = NativeProbe::default();
    for bad in [None, Some(""), Some("?"), Some("—"), Some("sid-different")] {
        assert!(matches!(
            classify_missing_native_session(tmp.path(), "dev", Some("claude"), bad, &probe),
            MissingNativeDisposition::Broken { reason: "broken", .. }
        ));
    }
}

#[test]
fn k06_agy_sample3_untrusted_directory_fast_fails_via_screen_or_status() {
    // agy tail fallback matches Sample 3 when both question and option are in the last 14 lines.
    assert!(is_trust_block_observation(Some("agy"), None, AGY_UNTRUSTED_SCREEN));
    // Non-agy engines MUST NOT trigger screen-text fallback (prevents history false-positives).
    assert!(!is_trust_block_observation(Some("claude"), None, AGY_UNTRUSTED_SCREEN));
    assert!(!is_trust_block_observation(Some("codex"), None, "user: do you trust this repo?"));
    // agy requires BOTH trust question AND option within last 14 non-empty lines.
    assert!(!is_trust_block_observation(Some("agy"), None, "user: do you trust this code?"));
    let buried = format!("{AGY_UNTRUSTED_SCREEN}\n{}", (0..15).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n"));
    assert!(!is_trust_block_observation(Some("agy"), None, &buried));
    // hc get metadata works for any engine.
    let blocked_obs = TerminalObservation {
        state: Some("live".into()),
        status_present: true,
        status_state: Some("blocked".into()),
        status_msg: "Trust this folder?".into(),
        ..Default::default()
    };
    assert!(is_trust_block_status(blocked_obs.status_state.as_deref(), &blocked_obs.status_msg));
    assert!(is_trust_block_observation(Some("claude"), Some(&blocked_obs), ""));
    assert_eq!(BLOCKED_DIR_TRUST_REASON, "blocked_directory_trust");
    let normal_obs = TerminalObservation {
        state: Some("live".into()),
        status_present: true,
        status_state: Some("idle".into()),
        status_msg: String::new(),
        ..Default::default()
    };
    assert!(!is_trust_block_observation(Some("agy"), Some(&normal_obs), "ready >"));
}

#[test]
fn k07_legacy_seat_without_presence_record_is_broken_no_cold_start() {
    let tmp = TempDir::new().unwrap();
    let probe = NativeProbe { host_home: Some(tmp.path().to_path_buf()), ..Default::default() };
    assert!(!presence_file_path(tmp.path()).exists());
    assert!(matches!(
        classify_missing_native_session(tmp.path(), "legacy", Some("claude"), Some("legacy-sid-1"), &probe),
        MissingNativeDisposition::Broken { reason: "broken", .. }
    ));
}

#[test]
fn k08_wrong_isolated_home_lookup_dir_never_cold_starts() {
    let tmp = TempDir::new().unwrap();
    let wrong_home = tmp.path().join("wrong-home");
    let real_home = tmp.path().join("real-home");
    fs::create_dir_all(&wrong_home).unwrap();
    write_claude_session_json(&real_home.join(".claude"), "104709", CLAUDE_SAMPLE_1TURN_JSON);
    let _ = record_seat_presence(tmp.path(), "lead", Some("claude"), CLAUDE_SAMPLE_SID, true, 500).unwrap();
    let wrong_probe = probe_with_claude_dir(&wrong_home.join(".claude"), &wrong_home);
    assert!(matches!(
        classify_missing_native_session(tmp.path(), "lead", Some("claude"), Some(CLAUDE_SAMPLE_SID), &wrong_probe),
        MissingNativeDisposition::Broken { reason: "broken", .. }
    ));
}

#[test]
fn corrupt_presence_file_fails_closed_and_atomic_write_recovers() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join(PRESENCE_REL_PATH);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, "{not valid json").unwrap();
    assert!(read_presence_map(tmp.path()).is_empty());
    let probe = NativeProbe::default();
    assert!(matches!(
        classify_missing_native_session(tmp.path(), "s1", Some("claude"), Some("nid-1"), &probe),
        MissingNativeDisposition::Broken { reason: "broken", .. }
    ));
    let _ = record_seat_presence(tmp.path(), "s1", Some("claude"), "nid-1", false, 999).unwrap();
    let map = read_presence_map(tmp.path());
    assert_eq!(map.get("s1").map(|r| r.native_id.as_str()), Some("nid-1"));
}

#[test]
fn build_native_probe_prefers_proc_environ_then_env_and_keeps_both_homes() {
    let tmp = TempDir::new().unwrap();
    let proc_root = tmp.path().join("proc");
    write_proc_environ(
        &proc_root,
        42,
        b"HOME=/proc-home\0CLAUDE_CONFIG_DIR=/proc-claude\0CODEX_HOME=/proc-codex\0",
    );
    let mut env = HashMap::new();
    env.insert("HOME".to_string(), "/daemon-home".to_string());
    env.insert("CLAUDE_CONFIG_DIR".to_string(), "/env-claude".to_string());
    let p = build_native_probe(
        Some("claude"), &env, Some(42), Some("/acct-home"),
        None, None, None, Path::new("/fallback"), &proc_root,
    );
    // Pane environ takes precedence over daemon env; daemon HOME stays as fallback host_home.
    assert_eq!(p.claude_config_dir, Some(PathBuf::from("/proc-claude")));
    assert_eq!(p.home, Some("/proc-home".to_string()));
    assert_eq!(p.host_home, Some(PathBuf::from("/daemon-home")));

    // When pane environ is missing, falls back to daemon env.
    let p_fallback = build_native_probe(
        Some("claude"), &env, Some(99), Some("/acct-home"),
        None, None, None, Path::new("/fallback"), &proc_root,
    );
    assert_eq!(p_fallback.claude_config_dir, Some(PathBuf::from("/env-claude")));
    assert_eq!(p_fallback.home, Some("/daemon-home".to_string()));
}

#[test]
fn observe_presence_finds_transcript_under_pane_home_when_daemon_home_differs() {
    let tmp = TempDir::new().unwrap();
    let daemon_home = tmp.path().join("daemon-home");
    let pane_home = tmp.path().join("pane-home");
    let proj = pane_home.join(".claude").join("projects").join("proj-a");
    fs::create_dir_all(&proj).unwrap();
    fs::write(proj.join("pane-sid-1.jsonl"), "{}\n").unwrap();
    let proc_root = tmp.path().join("proc");
    write_proc_environ(&proc_root, 77, format!("HOME={}\0", pane_home.to_string_lossy()).as_bytes());
    let obs = ReviveMemberObs {
        member: RosterMember {
            role: "dev".into(),
            engine: Some("claude".into()),
            native_id: Some("pane-sid-1".into()),
            ..Default::default()
        },
        g: TerminalObservation {
            state: Some("live".into()),
            status_present: true,
            status_state: Some("idle".into()),
            pid: Some(77),
            ..Default::default()
        },
        ..Default::default()
    };
    let opts = NeedsHealOptions {
        now_ms: Some(2000),
        env: Some(HashMap::from([("HOME".into(), daemon_home.to_string_lossy().to_string())])),
        proc_root: Some(proc_root),
        ..Default::default()
    };
    assert!(!needs_heal(&obs, Some(tmp.path()), &opts));
    let rec = read_presence_map(tmp.path()).remove("dev").expect("presence recorded");
    assert_eq!(rec.native_id, "pane-sid-1");
    assert!(rec.transcript_seen);
}

#[test]
fn observe_presence_skips_absent_when_pane_env_unreadable_and_short_circuits_seen() {
    let tmp = TempDir::new().unwrap();
    let proc_root = tmp.path().join("proc");
    let obs = ReviveMemberObs {
        member: RosterMember {
            role: "dev".into(),
            engine: Some("claude".into()),
            native_id: Some("sid-no-env".into()),
            ..Default::default()
        },
        g: TerminalObservation {
            state: Some("live".into()),
            status_present: true,
            status_state: Some("idle".into()),
            pid: Some(88),
            ..Default::default()
        },
        ..Default::default()
    };
    let opts = NeedsHealOptions {
        now_ms: Some(3000),
        env: Some(HashMap::from([("HOME".into(), tmp.path().to_string_lossy().to_string())])),
        proc_root: Some(proc_root.clone()),
        ..Default::default()
    };
    assert!(!needs_heal(&obs, Some(tmp.path()), &opts));
    assert!(read_presence_map(tmp.path()).is_empty());

    // Already-seen session ID short-circuits without rewriting presence file.
    let _ = record_seat_presence(tmp.path(), "dev", Some("claude"), "sid-no-env", true, 4000).unwrap();
    let path = presence_file_path(tmp.path());
    let before = fs::read_to_string(&path).unwrap();
    let opts2 = NeedsHealOptions { now_ms: Some(9999), ..opts };
    assert!(!needs_heal(&obs, Some(tmp.path()), &opts2));
    assert_eq!(fs::read_to_string(&path).unwrap(), before);
}

#[test]
fn needs_heal_records_presence_for_live_online_seat_without_watchdog_edits() {
    let tmp = TempDir::new().unwrap();
    let proc_root = tmp.path().join("proc");
    write_proc_environ(&proc_root, 42, format!("HOME={}\0", tmp.path().to_string_lossy()).as_bytes());
    let obs = ReviveMemberObs {
        member: RosterMember {
            role: "dev".into(),
            engine: Some("claude".into()),
            native_id: Some("live-sid-123".into()),
            ..Default::default()
        },
        g: TerminalObservation {
            state: Some("live".into()),
            status_present: true,
            status_state: Some("idle".into()),
            pid: Some(42),
            labels: BTreeMap::new(),
            ..Default::default()
        },
        ..Default::default()
    };
    let opts = NeedsHealOptions {
        now_ms: Some(12345),
        env: Some(HashMap::from([("HOME".into(), tmp.path().to_string_lossy().to_string())])),
        proc_root: Some(proc_root),
        ..Default::default()
    };
    assert!(!needs_heal(&obs, Some(tmp.path()), &opts));
    let map = read_presence_map(tmp.path());
    let rec = map.get("dev").expect("presence recorded via needs_heal");
    assert_eq!(rec.native_id, "live-sid-123");
    assert!(!rec.transcript_seen && rec.checked_alive_absent);
}

struct FakeTerminalIo {
    writes: Arc<Mutex<Vec<String>>>,
    snapshots: Vec<TerminalSnapshot>,
    starts: Arc<Mutex<usize>>,
    stops: Arc<Mutex<usize>>,
}

impl FakeTerminalIo {
    fn new(writes: Arc<Mutex<Vec<String>>>, snapshots: Vec<TerminalSnapshot>) -> Self {
        Self { writes, snapshots, starts: Arc::new(Mutex::new(0)), stops: Arc::new(Mutex::new(0)) }
    }
}

impl TerminalIo for FakeTerminalIo {
    fn list_terminals(&self, _root: &Path) -> Result<Vec<TerminalSnapshot>, CoreRpcError> { Ok(self.snapshots.clone()) }
    fn get_terminal(&self, hc_term: &str) -> Result<Option<TerminalSnapshot>, CoreRpcError> {
        if let Some(snap) = self.snapshots.iter().find(|s| s.hc_term == hc_term || s.address.as_deref() == Some(hc_term) || s.name.as_deref() == Some(hc_term)) { return Ok(Some(snap.clone())); }
        if hc_term == "t-new" || hc_term == "dev" {
            return Ok(Some(TerminalSnapshot { role: "dev".to_string(), name: Some("dev".to_string()), hc_term: "t-new".to_string(), address: Some("t-new".to_string()), live: true, fg_argv: vec!["bash".to_string()], pid: Some(500), fg_pid: Some(500), ..Default::default() }));
        }
        Ok(None)
    }
    fn start_terminal(&self, req: &TerminalStartRequest) -> Result<TerminalStartOutcome, CoreRpcError> {
        *self.starts.lock().unwrap() += 1;
        Ok(TerminalStartOutcome { terminal: Some(TerminalSnapshot { role: req.role.clone(), name: Some("dev".to_string()), hc_term: "t-new".to_string(), address: Some("t-new".to_string()), engine: req.engine.clone().unwrap_or_default(), live: true, ..Default::default() }), stdout: String::new(), stderr: String::new(), exit_code: 0 })
    }
    fn stop_terminal(&self, _hc_term: &str) -> Result<(), CoreRpcError> { *self.stops.lock().unwrap() += 1; Ok(()) }
    fn write_terminal(&self, _hc_term: &str, text: &str) -> Result<(), CoreRpcError> { self.writes.lock().unwrap().push(text.to_string()); Ok(()) }
    fn read_terminal(&self, _hc_term: &str) -> Result<String, CoreRpcError> { Ok(String::new()) }
}

fn run_e2e_cold_start_test(engine: &str, old_sid: &str, model: &str) {
    let tmp = TempDir::new().unwrap();
    let roster_dir = tmp.path().join("ledger");
    fs::create_dir_all(&roster_dir).unwrap();
    let roster_text = format!(
        "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| dev | dev | {engine} | t-old | {old_sid} | — | — | local | 在岗 | |\n"
    );
    fs::write(roster_dir.join("roster.md"), &roster_text).unwrap();
    let _ = record_seat_presence(tmp.path(), "dev", Some(engine), old_sid, false, 1000).unwrap();

    let writes = Arc::new(Mutex::new(Vec::new()));
    let io = Arc::new(FakeTerminalIo::new(writes.clone(), Vec::new()));
    let env = HashMap::from([
        ("HOME".to_string(), tmp.path().to_string_lossy().to_string()),
        ("CODINGHUB_TEST".to_string(), "1".to_string()),
        ("REVIVE_STARTUP_POLLS".to_string(), "1".to_string()),
        ("REVIVE_STARTUP_POLL_MS".to_string(), "0".to_string()),
    ]);
    let mut ctx = HealContext::new(io, false);
    ctx.root = tmp.path().to_path_buf();
    ctx.env = Some(env.clone());
    ctx.proc_root = tmp.path().join("proc");
    ctx.sleep_ms = Some(Arc::new(|_| {}));
    ctx.get_terminal = Some(Arc::new(|_term| {
        Some(TerminalObservation {
            state: Some("live".into()),
            status_present: true,
            status_state: Some("idle".into()),
            fg_argv: vec!["bash".into()],
            pid: Some(500),
            fg_pid: Some(500),
            ..Default::default()
        })
    }));
    ctx.set_label = Some(Arc::new(|_, _, _| codinghub_lifecycle::LabelSetResult::success()));
    ctx.native_file_exists = Some(Arc::new(|_, _, _| false));
    ctx.native_process_alive = Some(Arc::new(|_, _, _| false));
    ctx.pane_launcher_resolver = Some(Arc::new(|_| None));
    ctx.resume_runtime = Some(RuntimeOverride {
        model: Some(model.to_string()),
        extra_args: vec!["--model".to_string(), model.to_string()],
        ..Default::default()
    });
    ctx.on_respawn_notify = Some(Arc::new(|_, _, _| {}));

    let obs = ReviveMemberObs {
        member: RosterMember::new("dev", "dev", engine, "t-old", old_sid, "—", "—", "local", "在岗", ""),
        g: TerminalObservation {
            error: true,
            state: Some("dead".into()),
            ..Default::default()
        },
        ..Default::default()
    };

    let out = heal_member(&obs, &ctx).expect("heal_member");
    assert!(out.ok, "{engine} heal_member failed: {out:?}");
    let cmds = writes.lock().unwrap();
    assert!(!cmds.is_empty(), "{engine} expected launch command write");
    let cmd = &cmds[0];
    assert!(!cmd.contains("--resume"), "{engine} cmd leaked --resume: {cmd}");
    assert!(!cmd.contains(old_sid), "{engine} cmd leaked old sid: {cmd}");
    assert!(cmd.contains("--model") && cmd.contains(model), "{engine} cmd missing --model {model}: {cmd}");

    let updated_text = fs::read_to_string(roster_dir.join("roster.md")).expect("read roster.md");
    let updated = roster::parse_roster_content_with_env(&updated_text, &roster::ParseRosterOptions::default(), &env);
    let dev = updated.members.iter().find(|m| m.role == "dev").expect("dev in roster");
    assert_eq!(dev.native_id.as_deref(), Some("?"), "{engine} roster native_id must reset to '?'");
    drop(cmds);
    run_e2e_healed_reuse_test(engine, old_sid, model);
}

fn reuse_roster_text(engine: &str, old_sid: &str) -> String {
    format!(
        "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| dev | dev | {engine} | t-old | {old_sid} | — | — | local | 在岗 | |\n\n## 席位环境\n\n| 名字 | 引擎 | 原生会话id | 账号目录 | 实例目录 |\n|---|---|---|---|---|\n| dev | {engine} | {old_sid} | ~/acc-old | — |\n"
    )
}

fn old_terminal_snapshot(root: &Path) -> TerminalSnapshot {
    TerminalSnapshot {
        role: "dev".to_string(),
        name: Some("t-old".to_string()),
        hc_term: "t-old".to_string(),
        address: Some("t-old".to_string()),
        live: true,
        fg_argv: vec!["bash".to_string()],
        pid: Some(500),
        fg_pid: Some(500),
        cwd: Some(root.to_path_buf()),
        ..Default::default()
    }
}

fn reuse_env(root: &Path) -> HashMap<String, String> {
    HashMap::from([
        ("HOME".to_string(), root.to_string_lossy().to_string()),
        ("CODINGHUB_TEST".to_string(), "1".to_string()),
        ("REVIVE_STARTUP_POLLS".to_string(), "1".to_string()),
        ("REVIVE_STARTUP_POLL_MS".to_string(), "0".to_string()),
    ])
}

fn reuse_obs(engine: &str, old_sid: &str) -> ReviveMemberObs {
    ReviveMemberObs {
        member: RosterMember::new("dev", "dev", engine, "t-old", old_sid, "—", "—", "local", "在岗", ""),
        g: TerminalObservation {
            error: true,
            state: Some("dead".into()),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn idle_shell_obs() -> TerminalObservation {
    TerminalObservation {
        state: Some("live".into()),
        status_present: true,
        status_state: Some("idle".into()),
        fg_argv: vec!["bash".into()],
        pid: Some(500),
        fg_pid: Some(500),
        ..Default::default()
    }
}

fn run_e2e_healed_reuse_test(engine: &str, old_sid: &str, model: &str) {
    let tmp = TempDir::new().unwrap();
    let roster_dir = tmp.path().join("ledger");
    fs::create_dir_all(&roster_dir).unwrap();
    fs::write(roster_dir.join("roster.md"), reuse_roster_text(engine, old_sid)).unwrap();
    fs::create_dir_all(tmp.path().join("acc-old")).unwrap();
    let _ = record_seat_presence(tmp.path(), "dev", Some(engine), old_sid, false, 1000).unwrap();

    let writes = Arc::new(Mutex::new(Vec::new()));
    let io = Arc::new(FakeTerminalIo::new(writes.clone(), vec![old_terminal_snapshot(tmp.path())]));
    let env = reuse_env(tmp.path());
    let mut ctx = HealContext::new(io.clone(), false);
    ctx.root = tmp.path().to_path_buf();
    ctx.env = Some(env.clone());
    ctx.proc_root = tmp.path().join("proc");
    ctx.sleep_ms = Some(Arc::new(|_| {}));
    ctx.seat_env_sync = Some(true);
    ctx.get_terminal = Some(Arc::new(|_| Some(idle_shell_obs())));
    ctx.set_label = Some(Arc::new(|_, _, _| codinghub_lifecycle::LabelSetResult::success()));
    ctx.native_file_exists = Some(Arc::new(|_, _, _| false));
    ctx.native_process_alive = Some(Arc::new(|_, _, _| false));
    ctx.pane_launcher_resolver = Some(Arc::new(|_| None));
    ctx.resume_runtime = Some(RuntimeOverride {
        model: Some(model.to_string()),
        extra_args: vec!["--model".to_string(), model.to_string()],
        ..Default::default()
    });
    ctx.on_respawn_notify = Some(Arc::new(|_, _, _| {}));

    let out = heal_member(&reuse_obs(engine, old_sid), &ctx).expect("heal_member reuse");
    assert!(out.ok, "{engine} healed_reuse failed: {out:?}");
    assert_eq!(out.reason, "healed_reuse", "{engine} {out:?}");
    assert_eq!(out.term.as_deref(), Some("t-old"), "{engine} reuse must keep original terminal");
    assert_eq!(*io.starts.lock().unwrap(), 0, "{engine} reuse must not start a new terminal");
    let cmds = writes.lock().unwrap();
    assert_eq!(cmds.len(), 1, "{engine} reuse should send one launch command");
    assert!(!cmds[0].contains("--resume"), "{engine} reuse cmd leaked --resume: {}", cmds[0]);
    assert!(!cmds[0].contains(old_sid), "{engine} reuse cmd leaked old sid: {}", cmds[0]);

    let updated_text = fs::read_to_string(roster_dir.join("roster.md")).expect("read roster.md");
    let updated = roster::parse_roster_content_with_env(&updated_text, &roster::ParseRosterOptions::default(), &env);
    let dev = updated.members.iter().find(|m| m.role == "dev").expect("dev in roster");
    assert_eq!(dev.native_id.as_deref(), Some("?"), "{engine} reuse roster native_id must reset to '?'");
    let seat_env = updated.seat_envs.iter().find(|s| s.name == "dev").expect("dev in seat env");
    assert_eq!(seat_env.native_id, "?", "{engine} reuse seat env native_id must be '?' not dead old sid");
    assert!(!updated_text.contains(old_sid), "{engine} old sid must not remain in roster: {updated_text}");
}

type ReuseHeal = (codinghub_lifecycle::revive::HealOutcome, Arc<FakeTerminalIo>, Arc<Mutex<Vec<String>>>, Arc<Mutex<usize>>, Arc<Mutex<usize>>);

fn run_reuse_heal<F: Fn(usize) -> TerminalObservation + Send + Sync + 'static>(engine: &str, old_sid: &str, polls: &str, poll_ms: &str, model: &str, after_write: F) -> ReuseHeal {
    let tmp = TempDir::new().unwrap(); let ledger = tmp.path().join("ledger"); fs::create_dir_all(&ledger).unwrap();
    fs::write(ledger.join("roster.md"), reuse_roster_text(engine, old_sid)).unwrap(); fs::create_dir_all(tmp.path().join("acc-old")).unwrap();
    let _ = record_seat_presence(tmp.path(), "dev", Some(engine), old_sid, false, 1000).unwrap();
    let writes = Arc::new(Mutex::new(Vec::new())); let io = Arc::new(FakeTerminalIo::new(writes.clone(), vec![old_terminal_snapshot(tmp.path())]));
    let mut ctx = HealContext::new(io.clone(), false); ctx.root = tmp.path().to_path_buf(); ctx.proc_root = tmp.path().join("proc"); ctx.sleep_ms = Some(Arc::new(|_| {}));
    ctx.env = Some(HashMap::from([("HOME".into(), tmp.path().to_string_lossy().to_string()), ("CODINGHUB_TEST".into(), "1".into()), ("REVIVE_STARTUP_POLLS".into(), polls.into()), ("REVIVE_STARTUP_POLL_MS".into(), poll_ms.into())]));
    let polls_seen = Arc::new(Mutex::new(0usize)); let writes_get = writes.clone(); let polls_get = polls_seen.clone();
    ctx.get_terminal = Some(Arc::new(move |_| if writes_get.lock().unwrap().is_empty() { Some(idle_shell_obs()) } else { let mut n = polls_get.lock().unwrap(); let call = *n; *n += 1; Some(after_write(call)) }));
    ctx.set_label = Some(Arc::new(|_, _, _| codinghub_lifecycle::LabelSetResult::success()));
    ctx.native_file_exists = Some(Arc::new(|_, _, _| false)); ctx.native_process_alive = Some(Arc::new(|_, _, _| false));
    ctx.pane_launcher_resolver = Some(Arc::new(|_| None));
    ctx.resume_runtime = Some(RuntimeOverride { model: Some(model.to_string()), extra_args: vec!["--model".to_string(), model.to_string()], ..Default::default() });
    let notifies = Arc::new(Mutex::new(0usize)); let notifies_cb = notifies.clone();
    ctx.on_respawn_notify = Some(Arc::new(move |_, _, _| *notifies_cb.lock().unwrap() += 1));
    let out = heal_member(&reuse_obs(engine, old_sid), &ctx).expect("heal_member reuse");
    (out, io, writes, polls_seen, notifies)
}

fn live_obs(status_present: bool, status_state: Option<&str>, status_msg: &str, fg: &str) -> TerminalObservation {
    TerminalObservation { state: Some("live".into()), status_present, status_state: status_state.map(str::to_string), status_msg: status_msg.into(), fg_argv: vec![fg.into()], pid: Some(600), fg_pid: Some(600), ..Default::default() }
}

#[test]
fn reuse_blocked_directory_trust_launches_once_without_stop_or_second_terminal() {
    let (out, io, writes, _polls, _notifies) = run_reuse_heal("claude", "old-claude-sid-blocked", "1", "0", "claude-opus-4-6", |_| live_obs(true, Some("blocked"), "Trust this folder?", "claude"));
    assert!(!out.ok, "{out:?}");
    assert_eq!(out.reason, BLOCKED_DIR_TRUST_REASON, "{out:?}");
    assert_eq!(out.term.as_deref(), Some("t-old"), "{out:?}");
    assert!(out.detail.contains("卡在未信任目录确认画面"), "{out:?}");
    assert_eq!(*io.stops.lock().unwrap(), 0, "must not stop original terminal");
    assert_eq!(*io.starts.lock().unwrap(), 0, "must not start a second terminal");
    assert_eq!(writes.lock().unwrap().len(), 1, "only one launch command in reused shell");
}

#[test]
fn k05_agy_delayed_trust_prompt_fails_closed_without_watch_prompt_or_notify() {
    let (out, io, writes, _polls, notifies) = run_reuse_heal("agy", "old-agy-sid-wait", "5", "0", "gemini-pro", |poll| {
        if poll < 2 { live_obs(false, None, "", "agy") } else { live_obs(true, Some("blocked"), "Trust this folder?", "agy") }
    });
    assert!(!out.ok, "{out:?}");
    assert_eq!(out.reason, BLOCKED_DIR_TRUST_REASON, "{out:?}");
    assert_eq!(*io.stops.lock().unwrap(), 0, "must not stop original terminal");
    assert_eq!(*io.starts.lock().unwrap(), 0, "must not start a second terminal");
    assert_eq!(writes.lock().unwrap().len(), 1, "no watch prompt or enter after trust block");
    assert_eq!(*notifies.lock().unwrap(), 0, "no respawn notify on trust block");
}

#[test]
fn k05_agy_fg_without_status_waits_5s_then_falls_back_ok() {
    let (out, io, writes, polls, _notifies) = run_reuse_heal("agy", "old-agy-sid-nostatus", "40", "250", "gemini-pro", |_| live_obs(false, None, "", "agy"));
    assert!(out.ok, "{out:?}");
    assert_eq!(out.reason, "healed_reuse", "{out:?}");
    assert!(*polls.lock().unwrap() >= 20, "agy fg must wait 5s before fallback Ok: polls={}", *polls.lock().unwrap());
    assert_eq!(*io.stops.lock().unwrap(), 0, "must not stop original terminal");
    assert_eq!(*io.starts.lock().unwrap(), 0, "must not start a second terminal");
    assert_eq!(writes.lock().unwrap().len(), 1, "only one launch command in reused shell");
}

#[test]
fn e2e_heal_member_cold_start_claude_strips_resume_keeps_model_and_resets_roster() {
    run_e2e_cold_start_test("claude", "old-claude-sid-0turn", "claude-opus-4-6");
}

#[test]
fn e2e_heal_member_cold_start_codex_strips_resume_keeps_model_and_resets_roster() {
    run_e2e_cold_start_test("codex", "old-codex-sid-0turn", "gpt-5.4");
}
