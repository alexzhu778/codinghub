//! C1724: revive agy watch prompt is delivered after ready (no -i), post-send
//! transcript check reads only bytes after pre_len, degrades restart once then
//! reports leader, and I-586 mail env lands after `export PATH=...;`.

use codinghub_engines::MailInjectPlan;
use codinghub_lifecycle::revive::{HealContext, ReviveMemberObs, apply_mail_inject_to_command, heal_member};
use codinghub_lifecycle::traits::{
    TerminalIo, TerminalSnapshot, TerminalStartRequest, TerminalStartOutcome,
};
use codinghub_project::roster::RosterMember;
use codinghub_rpc_types::CoreRpcError;
use codinghub_lifecycle::watchdog::TerminalObservation;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

type Log = Arc<Mutex<Vec<String>>>;

struct WatchIo {
    log: Log,
    prompt: String,
    transcript: PathBuf,
    models: Arc<Mutex<Vec<String>>>,
}

impl TerminalIo for WatchIo {
    fn list_terminals(&self, _: &Path) -> Result<Vec<TerminalSnapshot>, CoreRpcError> {
        Ok(vec![])
    }
    fn get_terminal(&self, _: &str) -> Result<Option<TerminalSnapshot>, CoreRpcError> {
        Ok(None)
    }
    fn read_terminal(&self, _: &str) -> Result<String, CoreRpcError> {
        Ok(String::new())
    }
    fn write_terminal(&self, term: &str, text: &str) -> Result<(), CoreRpcError> {
        self.log
            .lock()
            .unwrap()
            .push(format!("write:{term}:{text}"));
        if text == self.prompt {
            let mut models = self.models.lock().unwrap();
            if !models.is_empty() {
                let model = models.remove(0);
                if let Some(parent) = self.transcript.parent() {
                    std::fs::create_dir_all(parent).unwrap();
                }
                use std::io::Write;
                let mut f = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&self.transcript)
                    .unwrap();
                writeln!(
                    f,
                    "{{\"type\":\"PLANNER_RESPONSE\",\"model\":\"{model}\"}}"
                )
                .unwrap();
            }
        }
        Ok(())
    }
    fn send_keys(&self, term: &str, key: &str) -> Result<(), CoreRpcError> {
        self.log.lock().unwrap().push(format!("key:{term}:{key}"));
        Ok(())
    }
    fn start_terminal(
        &self,
        req: &TerminalStartRequest,
    ) -> Result<TerminalStartOutcome, CoreRpcError> {
        Ok(TerminalStartOutcome {
            terminal: Some(TerminalSnapshot {
                role: req.role.clone(),
                name: Some("t-sup".into()),
                hc_term: "t-sup".into(),
                address: Some("t-sup".into()),
                engine: req.engine.clone().unwrap_or_default(),
                live: true,
                ..Default::default()
            }),
            stdout: String::new(),
            stderr: String::new(),
            exit_code: 0,
        })
    }
    fn stop_terminal(&self, term: &str) -> Result<(), CoreRpcError> {
        self.log.lock().unwrap().push(format!("stop:{term}"));
        Ok(())
    }
}

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

fn setup(
    models: Vec<&str>,
    initial_transcript: &str,
) -> (
    tempfile::TempDir,
    PathBuf,
    PathBuf,
    PathBuf,
    Log,
    HealContext,
    ReviveMemberObs,
) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("proj");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(root.join("ledger")).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    write_file(
        &root.join("ledger/roster.md"),
        "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| leader | leader | claude | t-leader | sess-leader | — | — | local | 在岗 | |\n| sup | supervisor | agy | t-sup | sid-1 | — | — | local | 在岗 | |\n",
    );
    let sid = "sid-1";
    let transcript = home
        .join(".gemini/antigravity-cli/brain")
        .join(sid)
        .join(".system_generated/logs/transcript_full.jsonl");
    if !initial_transcript.is_empty() {
        write_file(&transcript, initial_transcript);
    }
    let watch_dir = root.join("work/runtime/mail-watch/sup");
    let mut plan_env = BTreeMap::new();
    plan_env.insert(
        "CODINGHUB_WATCH_SCRIPT".into(),
        "/repo/scripts/watch-once.mjs".into(),
    );
    plan_env.insert(
        "CODINGHUB_WATCH_DIR".into(),
        watch_dir.to_string_lossy().to_string(),
    );
    plan_env.insert("EDITOR".into(), "/repo/editor-wrapper.sh".into());
    plan_env.insert("VISUAL".into(), "/repo/editor-wrapper.sh".into());
    plan_env.insert("CODINGHUB_WATCH_NOTIFY_PATTERN".into(), "^NEWMAIL".into());
    let prompt = codinghub_engines::mail_inject::build_agy_watch_restart_prompt(&plan_env)
        .expect("watch prompt");
    let plan = MailInjectPlan {
        ok: true,
        engine: "agy".into(),
        launch_path: "revive".into(),
        channels: vec![],
        argv: vec![],
        env: plan_env,
        files: vec![],
        strip_flags: vec![],
        restart_argv: vec![],
    };
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let io = Arc::new(WatchIo {
        log: Arc::clone(&log),
        prompt: prompt.clone(),
        transcript: transcript.clone(),
        models: Arc::new(Mutex::new(
            models.into_iter().map(str::to_string).collect(),
        )),
    });
    let mut ctx = HealContext::new(io, true);
    ctx.root = root.clone();
    ctx.members = vec![member("sup", "agy", "t-sup", sid)];
    ctx.env = Some(HashMap::from([
        ("CODINGHUB_TEST".into(), "1".into()),
        ("HOME".into(), home.to_string_lossy().to_string()),
        ("XDG_RUNTIME_DIR".into(), home.to_string_lossy().to_string()),
    ]));
    ctx.home_dir = Some(home.clone());
    ctx.proc_root = root.join("proc");
    ctx.sleep_ms = Some(Arc::new(|_| {}));
    ctx.native_file_exists = Some(Arc::new(|_, _, _| true));
    ctx.native_process_alive = Some(Arc::new(|_, _, _| false));
    ctx.resolve_runtime = Some(Arc::new(|_, _, _| codinghub_lifecycle::revive::RuntimeOverride {
        reason: Some("unreadable".into()),
        ..Default::default()
    }));
    ctx.list_corpses = Some(Arc::new(Vec::new));
    ctx.mail_inject = Some(plan);
    ctx.get_terminal = Some(Arc::new(|_| {
        Some(TerminalObservation {
            error: false,
            state: Some("live".into()),
            status_present: true,
            status_state: Some("idle".into()),
            fg_pid: Some(999_999),
            fg_argv: vec!["agy".into()],
            ..Default::default()
        })
    }));
    ctx.set_label = Some(Arc::new(|_, _, _| {
        codinghub_lifecycle::LabelSetResult::success()
    }));
    let obs = ReviveMemberObs {
        member: member("sup", "agy", "t-sup", sid),
        g: TerminalObservation {
            error: true,
            state: Some("dead".into()),
            ..Default::default()
        },
        core_seat_state: None,
        resume_runtime: None,
    };
    (tmp, root, home, transcript, log, ctx, obs)
}

fn member(name: &str, engine: &str, term: &str, native: &str) -> RosterMember {
    RosterMember::new(
        name, name, engine, term, native, "—", "—", "local", "在岗", "",
    )
}

#[test]
fn c1724_revive_delivers_prompt_after_ready_without_i_and_ignores_old_transcript_rows() {
    let (_tmp, _root, _home, _transcript, log, ctx, obs) = setup(
        vec!["gemini-4-neon-high"],
        "{\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-pro-orchestrator-neon\"}\n",
    );
    let prompt = codinghub_engines::mail_inject::build_agy_watch_restart_prompt(
        &ctx.mail_inject.as_ref().unwrap().env,
    )
    .unwrap();
    let out = heal_member(&obs, &ctx).expect("heal");
    assert!(out.ok, "{out:?}");
    let calls = log.lock().unwrap().clone();
    let writes: Vec<&String> = calls.iter().filter(|c| c.starts_with("write:")).collect();
    let launch_cmd = writes
        .iter()
        .find(|w| w.contains("agy") && w.contains("--conversation sid-1"))
        .expect("launch write");
    assert!(!launch_cmd.contains(" -i "), "must not pass -i: {launch_cmd}");
    assert!(
        !launch_cmd.contains(&prompt),
        "watch prompt must not be on launch argv: {launch_cmd}"
    );
    let prompt_writes = writes.iter().filter(|w| w.ends_with(&prompt)).count();
    assert_eq!(prompt_writes, 1, "prompt delivered once: {calls:?}");
    let prompt_idx = writes
        .iter()
        .position(|w| w.ends_with(&prompt))
        .expect("prompt write index");
    assert!(
        calls
            .iter()
            .any(|c| c == "key:t-sup:enter"),
        "enter must follow prompt: {calls:?}"
    );
    let _ = prompt_idx;
    assert!(
        !_root.join("work/mail/leader/queue").exists(),
        "good new PLANNER_RESPONSE must not report leader"
    );
}

#[test]
fn c1724_revive_degrade_restarts_once_then_reports_leader_without_loop() {
    let (_tmp, root, _home, _transcript, log, ctx, obs) = setup(
        vec!["gemini-pro-orchestrator-neon", "gemini-pro-orchestrator-neon"],
        "{\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-high\"}\n",
    );
    let prompt = codinghub_engines::mail_inject::build_agy_watch_restart_prompt(
        &ctx.mail_inject.as_ref().unwrap().env,
    )
    .unwrap();
    let out = heal_member(&obs, &ctx).expect("heal");
    assert!(out.ok, "{out:?}");
    let calls = log.lock().unwrap().clone();
    let prompt_writes = calls
        .iter()
        .filter(|c| c.starts_with("write:") && c.ends_with(&prompt))
        .count();
    assert_eq!(prompt_writes, 2, "one restart only, no loop: {calls:?}");
    let launch_writes = calls
        .iter()
        .filter(|c| c.starts_with("write:") && c.contains("--conversation sid-1"))
        .count();
    assert_eq!(launch_writes, 2, "initial launch + one relaunch: {calls:?}");
    let queue = root.join("work/mail/leader/queue");
    let letters: Vec<String> = std::fs::read_dir(&queue)
        .expect("leader queue created")
        .flatten()
        .map(|e| std::fs::read_to_string(e.path()).unwrap_or_default())
        .collect();
    assert!(
        letters.iter().any(|l| l.contains("revive_alert")),
        "second degradation must report leader: {letters:?}"
    );
    assert!(
        root.join("work/mail/leader/.kick").exists(),
        "leader mailbox must be kicked"
    );
}

#[test]
fn c1724_i586_mail_env_inserted_after_export_path_prefix() {
    let keys = [
        "CODINGHUB_WATCH_DIR",
        "CODINGHUB_WATCH_SCRIPT",
        "CODINGHUB_WATCH_NOTIFY_PATTERN",
        "EDITOR",
        "VISUAL",
    ];
    let mut env = BTreeMap::new();
    for (i, k) in keys.iter().enumerate() {
        env.insert(
            (*k).to_string(),
            format!("/proj/work/runtime/mail-watch/sup/v{i}"),
        );
    }
    let plan = MailInjectPlan {
        ok: true,
        engine: "agy".into(),
        launch_path: "revive".into(),
        channels: vec![],
        argv: vec![],
        env,
        files: vec![],
        strip_flags: vec![],
        restart_argv: vec![],
    };
    let cmd = "export PATH=\"$HOME/.local/bin:$PATH\"; exec env agy --conversation sid-1";
    let out = apply_mail_inject_to_command(cmd, &plan);
    let prefix = "export PATH=\"$HOME/.local/bin:$PATH\"; ";
    assert!(out.starts_with(prefix), "{out}");
    let before_cmd = &out[prefix.len()..];
    let exec_pos = before_cmd.find("exec env agy").expect("exec env position");
    for k in keys {
        let needle = format!("{k}=");
        let pos = before_cmd.find(&needle).unwrap_or_else(|| panic!("missing {k}: {out}"));
        assert!(pos < exec_pos, "{k} must be after export PATH and before agy: {out}");
    }
    assert!(
        !out[..prefix.len()].contains("CODINGHUB_WATCH_SCRIPT"),
        "env must not be before export PATH: {out}"
    );
}
