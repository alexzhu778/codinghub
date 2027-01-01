//! C1507 anti-leak sweep: every AI-facing rendered text that used to
//! teach `node .../*.mjs` commands must now render `codinghub ...`
//! commands and must never mention a retired script name.
//!
//! Covers all 31 system-prompt specs, the rotate first sentence, the
//! rotate write instructions (auto + force), the hard-fallback
//! handoff body, and the subcli completion card (write + read roles).

use codinghub_lifecycle::rotate::handoff::{
    AssembleOpts, FirstSentenceOpts, assemble_handoff_markdown, build_first_sentence,
    build_rotate_write_instruction_with,
};
use codinghub_project::system_prompts::{
    PromptCatalog, PromptCatalogConfig, PromptLoadOptions, RenderOptions, system_prompt_specs,
};
use codinghub_rpc_types::subcli::{SubcliJobMeta, SubcliRole};
use codinghub_subcli::card::format_card_markdown;
use std::collections::BTreeMap;

const RETIRED_SCRIPT_NAMES: &[&str] = &[
    "rotate.mjs",
    "subcli.mjs",
    "send.mjs",
    "revive.mjs",
    "watchdog.mjs",
    "watchdog-start.mjs",
    "watchdog-stop.mjs",
    "mail-admin.mjs",
    "decision.mjs",
    "courier.mjs",
    "stop-agent.mjs",
    "plugin-watchdog-hook.mjs",
    "redact-secrets.mjs",
    "rotate-config.mjs",
];

fn vars(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[test]
fn c1507_rendered_texts_never_mention_retired_scripts() {
    let dir = tempfile::tempdir().expect("tempdir");
    // Isolate every default-catalog render below from the host user's
    // real ~/.config/codinghub/system-prompts.md: point the env
    // override at a nonexistent file inside the tempdir so built-in
    // defaults render. This test binary contains only this test, so
    // setting the process env cannot race another test here.
    let absent = dir.path().join("absent-system-prompts.md");
    // SAFETY: this test binary contains only this one test, so no
    // other test thread can concurrently read the environment while
    // it is mutated here.
    unsafe { std::env::set_var("CODINGHUB_SYSTEM_PROMPTS_FILE", &absent) };

    let mut rendered: Vec<String> = Vec::new();

    // All 32 system-prompt specs, rendered through an isolated catalog.
    let specs = system_prompt_specs();
    assert_eq!(specs.len(), 32);
    let catalog = PromptCatalog::new(specs.clone(), PromptCatalogConfig::default());
    let opts = RenderOptions {
        load: PromptLoadOptions {
            env: None,
            file_path: Some(absent.clone()),
        },
        ..Default::default()
    };
    let all_vars = vars(&[
        ("seat", "leader"),
        ("metric", "16 MB"),
        ("metric_note", "（测试注记）"),
        ("old_id8", "abcd1234"),
        ("fallback_line", ""),
        ("rotate_cmd", "codinghub rotate leader --complete"),
        ("transcript_file", "t.md"),
        ("read_cmd", "codinghub mail read imperial"),
        ("marker", "M1"),
        ("id", "M1"),
        ("orig_to", "leader"),
        ("reason", "expired"),
        ("when", "已满 60 分钟"),
        ("ids", "M1"),
        ("term", "term-1"),
        ("seat_note", "（leader）"),
        ("failures", "5"),
        ("limit_min", "3"),
        ("pending_file", ".pending-handoff.md"),
    ]);
    for spec in &specs {
        let text = catalog
            .render(spec.code, &all_vars, &opts)
            .unwrap_or_else(|e| panic!("render {}: {e}", spec.code));
        rendered.push(text);
    }

    // Rotate first sentence (hard-fallback variant included).
    rendered.push(
        build_first_sentence(
            "leader",
            dir.path(),
            "abcd1234",
            true,
            Some("t.md"),
            &FirstSentenceOpts::default(),
        )
        .expect("first sentence"),
    );

    // Rotate write instructions, auto + force.
    rendered.push(
        build_rotate_write_instruction_with("leader", "auto", None, Some(3))
            .expect("auto write instruction"),
    );
    rendered.push(
        build_rotate_write_instruction_with("leader", "force", Some(2.0), Some(3))
            .expect("force write instruction"),
    );

    // Hard-fallback handoff body (assemble_handoff_markdown).
    let hard = assemble_handoff_markdown(&AssembleOpts {
        role: "leader".to_string(),
        hard_fallback: true,
        transcript_file: Some("t.md".to_string()),
        ..Default::default()
    });
    assert!(
        hard.contains("codinghub rotate leader --complete"),
        "{hard}"
    );
    rendered.push(hard);

    // Subcli completion cards. The legacy script path is still passed
    // by old callers on purpose: the card must ignore it entirely.
    let write_meta = SubcliJobMeta {
        job: "subcliDemo-20261225-000000-ab12".to_string(),
        subcli: "subcliDemo".to_string(),
        parent_name: "supervisor".to_string(),
        cli: "pi".to_string(),
        model: "demo".to_string(),
        title: "测试任务".to_string(),
        status: "done".to_string(),
        role: SubcliRole::Write,
        ..Default::default()
    };
    let write_card = format_card_markdown(
        &write_meta,
        dir.path(),
        "完成结论。",
        "scripts/subcli.mjs",
    );
    assert!(write_card.contains("codinghub subcli merge"), "{write_card}");
    assert!(
        write_card.contains("codinghub subcli discard"),
        "{write_card}"
    );
    rendered.push(write_card);

    let mut read_meta = write_meta.clone();
    read_meta.role = SubcliRole::Read;
    let read_card = format_card_markdown(&read_meta, dir.path(), "完成结论。", "scripts/subcli.mjs");
    assert!(read_card.contains("codinghub subcli status"), "{read_card}");
    rendered.push(read_card);

    let joined = rendered.join("\n");
    for name in RETIRED_SCRIPT_NAMES {
        assert!(
            !joined.contains(name),
            "rendered text still mentions retired {name}:\n{joined}"
        );
    }
    // Positive anchors: the replacement commands really are rendered.
    assert!(joined.contains("codinghub rotate leader --complete"), "{joined}");
    assert!(joined.contains("codinghub rotate leader --exec"), "{joined}");
    assert!(joined.contains("codinghub revive leader --recycle"), "{joined}");
    assert!(joined.contains("codinghub mail retry|recall"), "{joined}");
}

#[test]
fn s221_t933_roster_cas_conflict_accumulates_and_gates_alert_on_send() {
    use codinghub_lifecycle::traits::{MailSendError, OutboundMailRequest, OutboundMailResult, ReadMailRequest, ReadMailResult, TerminalSnapshot, TerminalStartOutcome, TerminalStartRequest};
    use codinghub_lifecycle::watchdog::{HealOutcome, WatchdogDeps, WatchdogTickContext, watchdog_tick};
    use codinghub_lifecycle::{MailSender, SeatStateSource, TerminalIo};
    use std::{collections::HashMap, path::Path, sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}}};
    use {codinghub_rpc_types::CoreRpcError, serde_json::Value};

    struct StubMail;
    impl MailSender for StubMail {
        fn send_mail(&self, _: &OutboundMailRequest) -> Result<OutboundMailResult, MailSendError> { Ok(OutboundMailResult { mail_id: "m".into() }) }
        fn read_mail(&self, _: &ReadMailRequest) -> Result<ReadMailResult, MailSendError> { Ok(ReadMailResult::default()) }
        fn kick_mail(&self, _: &Path, _: &str) -> Result<(), MailSendError> { Ok(()) }
    }
    struct StubSeat;
    impl SeatStateSource for StubSeat {
        fn list_seat_states(&self, _: &Path) -> Result<Vec<Value>, CoreRpcError> { Ok(Vec::new()) }
        fn get_seat_state(&self, _: &Path, _: &str) -> Result<Option<Value>, CoreRpcError> { Ok(None) }
    }
    struct StubTerm(Mutex<Vec<TerminalSnapshot>>);
    impl TerminalIo for StubTerm {
        fn list_terminals(&self, _: &Path) -> Result<Vec<TerminalSnapshot>, CoreRpcError> { Ok(self.0.lock().unwrap().clone()) }
        fn get_terminal(&self, t: &str) -> Result<Option<TerminalSnapshot>, CoreRpcError> { Ok(self.0.lock().unwrap().iter().find(|s| s.hc_term == t || s.role == t).cloned()) }
        fn read_terminal(&self, _: &str) -> Result<String, CoreRpcError> { Ok(String::new()) }
        fn write_terminal(&self, _: &str, _: &str) -> Result<(), CoreRpcError> { Ok(()) }
        fn send_keys(&self, _: &str, _: &str) -> Result<(), CoreRpcError> { Ok(()) }
        fn set_label(&self, _: &str, _: &str, _: &str) -> Result<(), CoreRpcError> { Ok(()) }
        fn start_terminal(&self, _: &TerminalStartRequest) -> Result<TerminalStartOutcome, CoreRpcError> { Ok(TerminalStartOutcome { terminal: None, stdout: String::new(), stderr: String::new(), exit_code: 0 }) }
        fn stop_terminal(&self, _: &str) -> Result<(), CoreRpcError> { Ok(()) }
    }
    let mk_snap = |r: &str, t: &str, live: bool| TerminalSnapshot { role: r.into(), name: Some(t.into()), hc_term: t.into(), address: Some(format!("a-{t}")), engine: "claude".into(), native_id: None, live, state: live.then(|| "idle".into()), status_app: None, fg_pid: None, pid: None, argv: if live { vec!["claude".into()] } else { vec![] }, fg_argv: if live { vec!["claude".into()] } else { vec![] }, cwd: None, labels: BTreeMap::new(), env: BTreeMap::new() };
    let dir = tempfile::tempdir().unwrap();
    let (root, home) = (dir.path().join("proj"), dir.path().join("proj/home"));
    for d in ["ledger", "work/status", "proc", "home"] { std::fs::create_dir_all(root.join(d)).unwrap(); }
    std::fs::write(root.join("ledger/roster.md"), format!("mode: M\nfull_access: true\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| leader | leader | claude | t-l | s-l | {} | — | local | 在岗 | |\n| dev1 | member | claude | t-d | s-d | {} | — | local | 在岗 | |\n", home.display(), home.display())).unwrap();
    let ctx = |ms: i64| WatchdogTickContext { root: root.clone(), roster: codinghub_project::roster::parse_roster(&root).unwrap(), is_s_mode: false, now_ms: ms, env: HashMap::from([("HOME".into(), home.to_string_lossy().into()), ("CODINGHUB_STATE_FOR_WATCHDOG".into(), "legacy".into())]), proc_root: root.join("proc"), rotate_settings_path: Some(root.join("rs.json")), rotate_settings_override: None, health_probe_log_path: Some(root.join("hp.log")), health_probe_port: Some("7320".into()) };
    let ok_send = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&ok_send);
    let mut deps = WatchdogDeps::new(Arc::new(StubTerm(Mutex::new(vec![mk_snap("leader", "t-l", true), mk_snap("dev1", "t-d", false)]))), Arc::new(StubMail), Arc::new(StubSeat));
    deps.heal = Some(Arc::new(|_| HealOutcome { ok: false, reason: Some("roster_cas_conflict".into()), ..Default::default() }));
    deps.send_typed_fn = Some(Arc::new(move |_, _| flag.load(Ordering::SeqCst).then(|| "m-1".into())));
    for n in 1..=3i64 {
        let out = watchdog_tick(&mut ctx(1_767_243_600_000 + n * 300_000), &deps);
        let d = &out.ledger.machine["members"]["dev1"];
        assert_eq!(d.get("rosterCasConflicts").and_then(Value::as_i64).unwrap_or(0), n);
        assert_eq!(d.get("rosterCasAlerted").and_then(Value::as_bool).unwrap_or(false), false);
    }
    ok_send.store(true, Ordering::SeqCst);
    let out4 = watchdog_tick(&mut ctx(1_767_243_600_000 + 4 * 300_000), &deps);
    assert_eq!(out4.ledger.machine["members"]["dev1"].get("rosterCasAlerted").and_then(Value::as_bool), Some(true));
    let out_live = watchdog_tick(&mut ctx(1_767_243_600_000 + 5 * 300_000), &WatchdogDeps::new(Arc::new(StubTerm(Mutex::new(vec![mk_snap("leader", "t-l", true), mk_snap("dev1", "t-d", true)]))), Arc::new(StubMail), Arc::new(StubSeat)));
    assert_eq!(out_live.ledger.machine["members"]["dev1"].get("rosterCasConflicts").and_then(Value::as_i64).unwrap_or(0), 0);
    assert_eq!(out_live.ledger.machine["members"]["dev1"].get("rosterCasAlerted").and_then(Value::as_bool).unwrap_or(false), false);
}

#[test]
fn s224_watchdog_circuit_and_claude_capture_under_wrapper() {
    use codinghub_lifecycle::rotate::{RotateDeps, RotateTermObs, surgery::capture_new_native_id};
    use codinghub_lifecycle::traits::{MailSendError, OutboundMailRequest, OutboundMailResult, ReadMailRequest, ReadMailResult, TerminalSnapshot, TerminalStartOutcome, TerminalStartRequest};
    use codinghub_lifecycle::watchdog::{WatchdogDeps, WatchdogTickContext, watchdog_tick};
    use codinghub_lifecycle::{MailSender, SeatStateSource, TerminalIo};
    use {codinghub_rpc_types::CoreRpcError, serde_json::Value};
    use std::{collections::HashMap, path::Path, sync::Arc};

    struct NoMail;
    impl MailSender for NoMail {
        fn send_mail(&self, _: &OutboundMailRequest) -> Result<OutboundMailResult, MailSendError> { Ok(OutboundMailResult { mail_id: "m".into() }) }
        fn read_mail(&self, _: &ReadMailRequest) -> Result<ReadMailResult, MailSendError> { Ok(ReadMailResult::default()) }
        fn kick_mail(&self, _: &Path, _: &str) -> Result<(), MailSendError> { Ok(()) }
    }
    struct NoSeat;
    impl SeatStateSource for NoSeat {
        fn list_seat_states(&self, _: &Path) -> Result<Vec<Value>, CoreRpcError> { Ok(Vec::new()) }
        fn get_seat_state(&self, _: &Path, _: &str) -> Result<Option<Value>, CoreRpcError> { Ok(None) }
    }
    struct FixedTerm(Vec<TerminalSnapshot>);
    impl TerminalIo for FixedTerm {
        fn list_terminals(&self, _: &Path) -> Result<Vec<TerminalSnapshot>, CoreRpcError> { Ok(self.0.clone()) }
        fn get_terminal(&self, t: &str) -> Result<Option<TerminalSnapshot>, CoreRpcError> { Ok(self.0.iter().find(|s| s.hc_term == t || s.role == t).cloned()) }
        fn read_terminal(&self, _: &str) -> Result<String, CoreRpcError> { Ok(String::new()) }
        fn write_terminal(&self, _: &str, _: &str) -> Result<(), CoreRpcError> { Ok(()) }
        fn start_terminal(&self, _: &TerminalStartRequest) -> Result<TerminalStartOutcome, CoreRpcError> { Ok(TerminalStartOutcome::default()) }
        fn stop_terminal(&self, _: &str) -> Result<(), CoreRpcError> { Ok(()) }
    }
    let dir = tempfile::tempdir().unwrap();
    let (root, home, proc_root) = (dir.path().join("proj"), dir.path().join("proj/home"), dir.path().join("proj/proc"));
    for d in ["ledger", "work/status", "proc/100/task/100", "proc/200/task/200", "home/.claude/sessions"] { std::fs::create_dir_all(root.join(d)).unwrap(); }
    std::fs::write(proc_root.join("100/stat"), "100 (bash) S 1 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n").unwrap();
    std::fs::write(proc_root.join("100/cmdline"), b"bash\0/tmp/.rotate-launch-1.sh\0").unwrap();
    std::fs::write(proc_root.join("100/task/100/children"), "200\n").unwrap();
    std::fs::write(proc_root.join("200/stat"), "200 (claude) S 100 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n").unwrap();
    std::fs::write(proc_root.join("200/cmdline"), b"claude\0--resume\0s-d\0").unwrap();
    std::fs::write(home.join(".claude/sessions/200.json"), r#"{"sessionId":"sess-real-pid-200"}"#).unwrap();
    std::fs::write(root.join("ledger/roster.md"), format!("mode: M\nfull_access: true\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| leader | leader | claude | t-l | s-l | {} | — | local | 在岗 | |\n| dev1 | member | claude | t-d | s-d | {} | — | local | 在岗 | |\n", home.display(), home.display())).unwrap();
    let mut seed = codinghub_lifecycle::watchdog::load_ledger(&root.join("work/status/watchdog.md"));
    seed.machine = serde_json::json!({"members":{"dev1":{"st":"normal","healCircuitOpen":true,"healAttemptTs":[1,2,3]}}});
    codinghub_lifecycle::watchdog::save_ledger(&seed, &root.join("work/status/watchdog.md"), None).unwrap();
    let snap = |r: &str, t: &str, pid: i64, argv: Vec<&str>| TerminalSnapshot { role: r.into(), name: Some(t.into()), hc_term: t.into(), address: Some(format!("a-{t}")), engine: "claude".into(), native_id: None, live: true, state: Some("idle".into()), status_app: None, fg_pid: Some(pid), pid: Some(pid), argv: argv.iter().map(|s| (*s).into()).collect(), fg_argv: argv.iter().map(|s| (*s).into()).collect(), cwd: None, labels: BTreeMap::new(), env: BTreeMap::new() };
    let ctx = |ms: i64| WatchdogTickContext { root: root.clone(), roster: codinghub_project::roster::parse_roster(&root).unwrap(), is_s_mode: false, now_ms: ms, env: HashMap::from([("HOME".into(), home.to_string_lossy().into()), ("CODINGHUB_STATE_FOR_WATCHDOG".into(), "legacy".into())]), proc_root: proc_root.clone(), rotate_settings_path: Some(root.join("rs.json")), rotate_settings_override: None, health_probe_log_path: Some(root.join("hp.log")), health_probe_port: Some("7320".into()) };
    let bare_deps = WatchdogDeps::new(Arc::new(FixedTerm(vec![snap("leader", "t-l", 10, vec!["claude"]), snap("dev1", "t-d", 300, vec!["bash"])])), Arc::new(NoMail), Arc::new(NoSeat));
    assert_eq!(watchdog_tick(&mut ctx(1_767_243_600_000), &bare_deps).ledger.machine["members"]["dev1"].get("healCircuitOpen").and_then(Value::as_bool), Some(true));
    let wrap_deps = WatchdogDeps::new(Arc::new(FixedTerm(vec![snap("leader", "t-l", 10, vec!["claude"]), snap("dev1", "t-d", 100, vec!["bash", "/tmp/.rotate-launch-1.sh"])])), Arc::new(NoMail), Arc::new(NoSeat));
    assert_eq!(watchdog_tick(&mut ctx(1_767_243_900_000), &wrap_deps).ledger.machine["members"]["dev1"].get("healCircuitStablePid").and_then(Value::as_i64), Some(200));
    assert_eq!(watchdog_tick(&mut ctx(1_767_244_200_000), &wrap_deps).ledger.machine["members"]["dev1"].get("healCircuitOpen").and_then(Value::as_bool), Some(false));
    seed.machine = serde_json::json!({"members":{"dev1":{"st":"normal","healCircuitOpen":true,"healAttemptTs":[1,2,3]}}});
    codinghub_lifecycle::watchdog::save_ledger(&seed, &root.join("work/status/watchdog.md"), None).unwrap();
    let mut direct = snap("dev1", "t-d", 250, vec!["claude"]);
    direct.fg_pid = None;
    let direct_deps = WatchdogDeps::new(Arc::new(FixedTerm(vec![snap("leader", "t-l", 10, vec!["claude"]), direct])), Arc::new(NoMail), Arc::new(NoSeat));
    assert_eq!(watchdog_tick(&mut ctx(1_767_244_500_000), &direct_deps).ledger.machine["members"]["dev1"].get("healCircuitStablePid").and_then(Value::as_i64), Some(250));
    assert_eq!(watchdog_tick(&mut ctx(1_767_244_800_000), &direct_deps).ledger.machine["members"]["dev1"].get("healCircuitOpen").and_then(Value::as_bool), Some(false));
    let mut rdeps = RotateDeps::new(Arc::new(FixedTerm(Vec::new())), Arc::new(NoMail));
    std::fs::write(proc_root.join("200/cmdline"), b"claude\0").unwrap();
    rdeps.proc_root = Some(proc_root);
    rdeps.env.insert("HOME".into(), home.to_string_lossy().into());
    rdeps.env.insert("CLAUDE_CONFIG_DIR".into(), home.join(".claude").to_string_lossy().into());
    let obs = RotateTermObs { state: Some("live".into()), fg_pid: Some(100), pid: Some(100), fg_argv: "bash /tmp/.rotate-launch-1.sh".into(), cwd: Some(root.to_string_lossy().into()), ..Default::default() };
    rdeps.hc_get = Some(Arc::new(move |_| obs.clone()));
    let log: Arc<dyn Fn(&str, &str) + Send + Sync> = Arc::new(|_, _| {});
    let out = capture_new_native_id(&rdeps, "t-leader", "claude", Some("sess-old"), &root, &log, None);
    assert!(out.ok && out.id.as_deref() == Some("sess-real-pid-200"), "{out:?}");
}
