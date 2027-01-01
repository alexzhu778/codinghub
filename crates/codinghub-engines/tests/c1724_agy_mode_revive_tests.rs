//! C1724: agy settings-only model args + mid-session mode priority + watch prompt API.

use codinghub_engines::mail_inject::build_agy_watch_restart_prompt;
use codinghub_engines::{
    build_agy_watch_restart_args, build_model_effort_args, resolve_resume_runtime_config,
    ResumeRuntimeProbe,
};
use std::collections::BTreeMap;
use std::path::Path;

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

#[test]
fn c1724_watch_prompt_has_no_i_flag() {
    let mut env = BTreeMap::new();
    env.insert("CODINGHUB_WATCH_SCRIPT".into(), "/repo/scripts/watch-once.mjs".into());
    env.insert(
        "CODINGHUB_WATCH_DIR".into(),
        "/proj/work/runtime/mail-watch/leader".into(),
    );
    let args = build_agy_watch_restart_args(&env);
    assert_eq!(args.len(), 1);
    assert!(!args.iter().any(|a| a == "-i"));
    assert!(args[0].contains("$CODINGHUB_WATCH_SCRIPT"));
    let prompt = build_agy_watch_restart_prompt(&env).expect("prompt");
    assert_eq!(prompt, args[0]);
}

#[test]
fn c1724_agy_model_args_always_settings_and_orchestrator_only_model_field() {
    let args = build_model_effort_args("agy", Some("gemini-pro-orchestrator-neon"), Some("high"));
    assert_eq!(
        args,
        vec![
            "--settings".to_string(),
            "{\"model\":\"Orchestrator (Neon)\"}".to_string()
        ]
    );
    assert!(!args[1].contains("orchestrator"));
    assert!(!args[1].contains("planner"));
    assert!(!args[1].contains("executor"));
    assert_eq!(
        build_model_effort_args("agy", Some("Orchestrator (Neon)"), Some("medium")),
        vec![
            "--settings".to_string(),
            "{\"model\":\"Orchestrator (Neon)\"}".to_string()
        ]
    );
    assert_eq!(
        build_model_effort_args("agy", Some("gemini-4-neon"), None),
        vec![
            "--settings".to_string(),
            "{\"model\":\"Gemini 4 Neon\"}".to_string()
        ]
    );
    assert_eq!(
        build_model_effort_args("agy", Some("unknown-model"), Some("high")),
        vec![
            "--settings".to_string(),
            "{\"model\":\"unknown-model\"}".to_string()
        ]
    );
}

#[test]
fn c1724_agy_mid_session_mode_priority_transcript_settings_beat_fg() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("proj");
    let home = tmp.path().join("home");
    let sid = "sid-c1724";
    let tr = home
        .join(".gemini/antigravity-cli/brain")
        .join(sid)
        .join(".system_generated/logs/transcript_full.jsonl");
    write_file(
        &tr,
        "{\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-helium-low\"}\n",
    );
    write_file(
        &home.join(".gemini/antigravity-cli/settings.json"),
        "{\"model\":\"Gemini 4 Pro\",\"effortByBase\":{\"gemini-4-pro\":\"high\"}}",
    );
    let probe = |screen: Option<&str>, fg: Vec<&str>| ResumeRuntimeProbe {
        home: Some(home.clone()),
        cwd: Some(root.clone()),
        session_id: Some(sid.into()),
        jsonl_path: Some(tr.clone()),
        screen_text: screen.map(str::to_string),
        fg_argv: fg.into_iter().map(str::to_string).collect(),
        read_settings: true,
        env: Some(BTreeMap::new()),
        ..Default::default()
    };

    // transcript > settings > old fg launch argv
    let r = resolve_resume_runtime_config(
        "agy",
        &probe(None, vec!["agy", "--model", "gemini-4-neon", "--effort", "max"]),
    );
    assert_eq!(
        (r.model.as_deref(), r.effort.as_deref()),
        (Some("gemini-helium"), Some("low"))
    );
    assert_eq!(
        r.extra_args,
        vec![
            "--settings".to_string(),
            "{\"model\":\"Gemini Helium (Low)\"}".to_string()
        ]
    );

    // settings > old fg launch argv when no transcript model exists
    let tr_other = home
        .join(".gemini/antigravity-cli/brain/sid-empty/.system_generated/logs/transcript_full.jsonl");
    write_file(&tr_other, "");
    let mut p2 = probe(None, vec!["agy", "--model", "gemini-4-neon", "--effort", "max"]);
    p2.session_id = Some("sid-empty".into());
    p2.jsonl_path = Some(tr_other);
    let r2 = resolve_resume_runtime_config("agy", &p2);
    assert_eq!(
        (r2.model.as_deref(), r2.effort.as_deref()),
        (Some("gemini-4-pro"), Some("high"))
    );

    // screen beats transcript/fg
    let r3 = resolve_resume_runtime_config(
        "agy",
        &probe(
            Some("auto · Gemini 4 Flash · max · 1 task(s) · /tasks"),
            vec!["agy", "--model", "gemini-4-neon"],
        ),
    );
    assert_eq!(
        (r3.model.as_deref(), r3.effort.as_deref()),
        (Some("gemini-4-flash"), Some("max"))
    );

    // cached seat-runtime beats transcript/fg
    write_file(
        &root.join("work/runtime/seat-runtime.json"),
        &format!(
            "{{\"members\":{{\"sup\":{{\"nativeId\":\"{sid}\",\"screenModel\":\"gemini-pro-orchestrator\"}}}}}}"
        ),
    );
    let r4 = resolve_resume_runtime_config(
        "agy",
        &probe(
            Some("user@host:~$ "),
            vec!["agy", "--model", "gemini-4-neon"],
        ),
    );
    assert_eq!(
        (r4.model.as_deref(), r4.effort),
        (Some("gemini-pro-orchestrator"), None)
    );
}

#[test]
fn c1733_agy_annotation_plan_execute_and_planner_distinguish_neon_carbon_and_switch() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("acct");
    let sid = "sid-c1733-1";
    let ann = home.join(".gemini/antigravity-cli/annotations").join(format!("{sid}.pbtxt"));
    let tr = home.join(".gemini/antigravity-cli/brain").join(sid).join(".system_generated/logs/transcript_full.jsonl");
    std::fs::create_dir_all(ann.parent().unwrap()).unwrap();
    std::fs::create_dir_all(tr.parent().unwrap()).unwrap();

    // 1) plan_execute:true + trailing Executor model (hydrogen-medium) must resolve to Orchestrator (Neon), never downgrade to Hydrogen.
    std::fs::write(&ann, "title:\"t\"  plan_execute:true\n").unwrap();
    std::fs::write(&tr, concat!(
        "{\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-medium\",\"tool_calls\":[{\"name\":\"exit_plan_mode\"}]}\n",
        "{\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-hydrogen-medium\",\"tool_calls\":[{\"name\":\"write_file\"}]}\n"
    )).unwrap();
    let probe = ResumeRuntimeProbe { home: Some(home.clone()), session_id: Some(sid.into()), jsonl_path: Some(tr.clone()), read_settings: true, env: Some(BTreeMap::new()), ..Default::default() };
    let r1 = resolve_resume_runtime_config("agy", &probe);
    assert_eq!(r1.model.as_deref(), Some("gemini-pro-orchestrator-neon"));
    assert_eq!(r1.extra_args, vec!["--settings", "{\"model\":\"Orchestrator (Neon)\"}"]);

    // 2) Carbon planner under plan_execute:true resolves to Orchestrator (Carbon).
    std::fs::write(&tr, concat!(
        "{\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-carbon-high\",\"tool_calls\":[{\"name\":\"exit_plan_mode\"}]}\n",
        "{\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-hydrogen-medium\"}\n"
    )).unwrap();
    let r2 = resolve_resume_runtime_config("agy", &probe);
    assert_eq!(r2.model.as_deref(), Some("gemini-pro-orchestrator"));
    assert_eq!(r2.extra_args, vec!["--settings", "{\"model\":\"Orchestrator (Carbon)\"}"]);

    // 3) Explicit USER_SETTINGS_CHANGE to normal model AFTER exit_plan_mode wins even if plan_execute:true remains.
    std::fs::write(&tr, concat!(
        "{\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-medium\",\"tool_calls\":[{\"name\":\"exit_plan_mode\"}]}\n",
        "{\"type\":\"USER_INPUT\",\"content\":\"<USER_SETTINGS_CHANGE>\\nThe user changed setting `Model Selection` from Orchestrator (Neon) to Gemini Hydrogen (Low).\\n</USER_SETTINGS_CHANGE>\"}\n",
        "{\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-hydrogen-low\"}\n"
    )).unwrap();
    let r3 = resolve_resume_runtime_config("agy", &probe);
    assert_eq!(r3.model.as_deref(), Some("gemini-4-hydrogen"));
    assert_eq!(r3.effort.as_deref(), Some("low"));
}

#[test]
fn c207_i631_claude_fg_beats_settings_without_transcript() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    write_file(
        &home.join(".claude/settings.json"),
        "{\"model\":\"claude-opus-4-6\",\"effortLevel\":\"high\"}",
    );
    let probe = ResumeRuntimeProbe {
        home: Some(home),
        cwd: Some(tmp.path().join("proj")),
        session_id: Some("sid-c207-none".into()),
        fg_argv: vec![
            "claude".into(),
            "--model".into(),
            "claude-haiku-4-5-20251001".into(),
            "--effort".into(),
            "medium".into(),
        ],
        read_settings: true,
        env: Some(BTreeMap::new()),
        ..Default::default()
    };
    let r = resolve_resume_runtime_config("claude", &probe);
    assert_eq!(r.model.as_deref(), Some("claude-haiku-4-5-20251001"));
    assert_eq!(r.effort.as_deref(), Some("medium"));
}

#[test]
fn c207_i631_claude_transcript_beats_fg_and_settings() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let transcript = home.join(".claude/projects/proj/sid-c207.jsonl");
    write_file(
        &transcript,
        concat!(
            "{\"message\":{\"model\":\"claude-opus-4-6\",\"effort\":\"low\"}}\n",
            "{\"message\":{\"model\":\"claude-sonnet-4-6\",\"effort\":\"high\"}}\n"
        ),
    );
    write_file(
        &home.join(".claude/settings.json"),
        "{\"model\":\"claude-opus-4-6\",\"effortLevel\":\"high\"}",
    );
    let probe = ResumeRuntimeProbe {
        home: Some(home),
        cwd: Some(tmp.path().join("proj")),
        session_id: Some("sid-c207".into()),
        jsonl_path: Some(transcript),
        fg_argv: vec![
            "claude".into(),
            "--model".into(),
            "claude-haiku-4-5-20251001".into(),
        ],
        read_settings: true,
        env: Some(BTreeMap::new()),
        ..Default::default()
    };
    let r = resolve_resume_runtime_config("claude", &probe);
    assert_eq!(r.model.as_deref(), Some("claude-sonnet-4-6"));
    assert_eq!(r.effort.as_deref(), Some("high"));
}
