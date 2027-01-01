//! Stage 209 S2 (C1998 / T899 / I-626): TDD tests for rotated-instance address rebinding.
use super::*;
use crate::db::Db;
use crate::herdr::HerdrTerminal;
use crate::models::{AgentKind, StoredInstanceRecord};
use std::collections::BTreeMap;

fn temp_db(label: &str) -> (PathBuf, Db) {
    let dir = std::env::temp_dir().join(format!(
        "s209-rebind-{label}-{}-{}",
        std::process::id(),
        Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("create test dir");
    let db = Db::open(&dir.join("panel.db")).expect("open db");
    (dir, db)
}

fn make_record(
    name: &str,
    addr: Option<&str>,
    agent: AgentKind,
    profile_id: &str,
    cwd: &str,
    profile_dir: &str,
) -> StoredInstanceRecord {
    StoredInstanceRecord {
        name: name.to_string(),
        herdr_address: addr.map(str::to_string),
        agent,
        profile_id: profile_id.to_string(),
        profile_name: "Official".to_string(),
        cwd: cwd.to_string(),
        profile_dir: profile_dir.to_string(),
        extra_args: Vec::new(),
        created_at: "2026-12-28T00:00:00Z".to_string(),
    }
}

fn make_term(addr: &str, name: &str, cwd: &str, labels: &[(&str, &str)]) -> HerdrTerminal {
    let mut map = BTreeMap::new();
    for (k, v) in labels {
        map.insert((*k).to_string(), (*v).to_string());
    }
    HerdrTerminal {
        address: addr.to_string(),
        name: Some(name.to_string()),
        labels: map,
        argv: Vec::new(),
        agent: None,
        cwd: cwd.to_string(),
        state: "live".to_string(),
        status: None,
        turn: None,
        created_ms: None,
        pid: None,
        foreground: None,
    }
}

#[test]
fn erratum3_cross_project_official_card_same_seat_never_rebinds() {
    let (dir, db) = temp_db("cross-project-official");
    let rec_a = make_record(
        "leader",
        Some("old-a"),
        AgentKind::Claude,
        "official-claude",
        "/work/project-a/",
        "",
    );
    db.upsert_instance(&rec_a).unwrap();

    // Project B has a live terminal with the exact same seat name & official profile_id.
    let term_b = make_term(
        "live-b",
        "leader",
        "/work/project-b",
        &[
            ("agent_panel.profile_id", "official-claude"),
            ("agent_panel.agent", "claude"),
            ("codinghub.seat", "leader"),
        ],
    );
    let rebound = reconcile_rotated_instances(&db, &[term_b]);
    assert_eq!(rebound, 0, "must NOT rebind Project A record to Project B terminal");
    assert_eq!(
        db.get_instance("leader").unwrap().unwrap().herdr_address.as_deref(),
        Some("old-a")
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn erratum3_cross_project_instance_dir_never_rebinds() {
    let (dir, db) = temp_db("cross-project-dir");
    let rec_a = make_record(
        "leader-a",
        Some("old-a"),
        AgentKind::Codex,
        "prof-1",
        "/work/project-a",
        "/profiles/shared-dir/",
    );
    db.upsert_instance(&rec_a).unwrap();

    let term_b = make_term(
        "live-b",
        "leader-b",
        "/work/project-b",
        &[
            ("agent_panel.instance_dir", "/profiles/shared-dir"),
            ("agent_panel.agent", "codex"),
        ],
    );
    assert_eq!(reconcile_rotated_instances(&db, &[term_b]), 0);
    assert_eq!(
        db.get_instance("leader-a").unwrap().unwrap().herdr_address.as_deref(),
        Some("old-a")
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn missing_cwd_fails_closed() {
    let (dir, db) = temp_db("missing-cwd");
    let rec_empty_cwd = make_record(
        "leader",
        Some("old-1"),
        AgentKind::Claude,
        "official-claude",
        "",
        "/profiles/dir-1",
    );
    db.upsert_instance(&rec_empty_cwd).unwrap();

    let term = make_term(
        "new-1",
        "leader",
        "/work/project-a",
        &[
            ("agent_panel.instance_dir", "/profiles/dir-1"),
            ("agent_panel.profile_id", "official-claude"),
            ("agent_panel.agent", "claude"),
        ],
    );
    assert_eq!(reconcile_rotated_instances(&db, &[term]), 0);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn multi_candidate_fails_closed() {
    let (dir, db) = temp_db("multi-candidate");
    let rec = make_record(
        "leader",
        Some("old-1"),
        AgentKind::Claude,
        "official-claude",
        "/work/project-a",
        "/profiles/dir-1",
    );
    db.upsert_instance(&rec).unwrap();

    let t1 = make_term(
        "new-1",
        "leader",
        "/work/project-a",
        &[("agent_panel.instance_dir", "/profiles/dir-1")],
    );
    let t2 = make_term(
        "new-2",
        "leader",
        "/work/project-a",
        &[("agent_panel.instance_dir", "/profiles/dir-1")],
    );
    assert_eq!(reconcile_rotated_instances(&db, &[t1, t2]), 0);
    assert_eq!(
        db.get_instance("leader").unwrap().unwrap().herdr_address.as_deref(),
        Some("old-1")
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn rebinds_claude_codex_agy_and_preserves_launch_override() {
    let (dir, db) = temp_db("three-engines");
    let claude = make_record(
        "c-leader",
        Some("old-c"),
        AgentKind::Claude,
        "official-claude",
        "/work/proj/",
        "",
    );
    let codex = make_record(
        "x-worker",
        Some("old-x"),
        AgentKind::Codex,
        "prof-codex",
        "/work/proj",
        "/profiles/codex-1/",
    );
    let agy = make_record(
        "a-rev",
        Some("old-a"),
        AgentKind::Antigravity,
        "official-agy",
        "/work/proj",
        "",
    );
    db.upsert_instance_with_launch_override(&claude, Some("claude-opus-4-6"), Some("high"))
        .unwrap();
    db.upsert_instance_with_launch_override(&codex, Some("gpt-5.4"), Some("medium"))
        .unwrap();
    db.upsert_instance_with_launch_override(&agy, Some("gemini-3-pro"), Some("low"))
        .unwrap();

    let terms = vec![
        make_term(
            "new-c",
            "c-leader",
            "/work/proj",
            &[
                ("agent_panel.profile_id", "official-claude"),
                ("agent_panel.agent", "claude"),
            ],
        ),
        make_term(
            "new-x",
            "x-other-name",
            "/work/proj/",
            &[
                ("agent_panel.instance_dir", "/profiles/codex-1"),
                ("agent_panel.agent", "codex"),
            ],
        ),
        make_term(
            "new-a",
            "a-rev",
            "/work/proj",
            &[
                ("agent_panel.profile_id", "official-agy"),
                ("agent_panel.agent", "agy"),
            ],
        ),
    ];

    assert_eq!(reconcile_rotated_instances(&db, &terms), 3);
    assert_eq!(db.get_instance("c-leader").unwrap().unwrap().herdr_address.as_deref(), Some("new-c"));
    assert_eq!(db.get_instance("x-worker").unwrap().unwrap().herdr_address.as_deref(), Some("new-x"));
    assert_eq!(db.get_instance("a-rev").unwrap().unwrap().herdr_address.as_deref(), Some("new-a"));

    assert_eq!(
        db.get_instance_launch_override("c-leader").unwrap(),
        Some((Some("claude-opus-4-6".into()), Some("high".into())))
    );
    assert_eq!(
        db.get_instance_launch_override("x-worker").unwrap(),
        Some((Some("gpt-5.4".into()), Some("medium".into())))
    );
    assert_eq!(
        db.get_instance_launch_override("a-rev").unwrap(),
        Some((Some("gemini-3-pro".into()), Some("low".into())))
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn official_fallback_rebinds_unique_dead_record_to_unique_seat_terminal() {
    let (dir, db) = temp_db("official-fallback-pos");
    let rec = make_record(
        "claude-1",
        Some("t3mv"),
        AgentKind::Claude,
        "builtin-host-claude",
        "/work/proj",
        "",
    );
    db.upsert_instance(&rec).unwrap();

    let term = make_term(
        "t3rq",
        "leader-ra603b4",
        "/work/proj",
        &[
            ("agent_panel.seat", "leader"),
            ("agent_panel.profile_id", "builtin-host-claude"),
            ("agent_panel.agent", "claude"),
        ],
    );
    assert_eq!(reconcile_rotated_instances(&db, &[term]), 1);
    assert_eq!(
        db.get_instance("claude-1").unwrap().unwrap().herdr_address.as_deref(),
        Some("t3rq")
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn official_fallback_multiple_dead_records_fails_closed() {
    let (dir, db) = temp_db("official-fallback-two-dead");
    let rec1 = make_record(
        "claude-1",
        Some("t3mv"),
        AgentKind::Claude,
        "builtin-host-claude",
        "/work/proj",
        "",
    );
    let rec2 = make_record(
        "claude-2",
        Some("t3mw"),
        AgentKind::Claude,
        "builtin-host-claude",
        "/work/proj",
        "",
    );
    db.upsert_instance(&rec1).unwrap();
    db.upsert_instance(&rec2).unwrap();

    let term = make_term(
        "t3rq",
        "leader-ra603b4",
        "/work/proj",
        &[
            ("agent_panel.seat", "leader"),
            ("agent_panel.profile_id", "builtin-host-claude"),
            ("agent_panel.agent", "claude"),
        ],
    );
    assert_eq!(reconcile_rotated_instances(&db, &[term]), 0);
    assert_eq!(
        db.get_instance("claude-1").unwrap().unwrap().herdr_address.as_deref(),
        Some("t3mv")
    );
    assert_eq!(
        db.get_instance("claude-2").unwrap().unwrap().herdr_address.as_deref(),
        Some("t3mw")
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn official_fallback_multiple_live_seat_terms_fails_closed() {
    let (dir, db) = temp_db("official-fallback-two-terms");
    let rec = make_record(
        "claude-1",
        Some("t3mv"),
        AgentKind::Claude,
        "builtin-host-claude",
        "/work/proj",
        "",
    );
    db.upsert_instance(&rec).unwrap();

    let t1 = make_term(
        "t3rq",
        "leader-ra603b4",
        "/work/proj",
        &[
            ("agent_panel.seat", "leader"),
            ("agent_panel.profile_id", "builtin-host-claude"),
            ("agent_panel.agent", "claude"),
        ],
    );
    let t2 = make_term(
        "t3rr",
        "worker-rb704c5",
        "/work/proj",
        &[
            ("agent_panel.seat", "worker"),
            ("agent_panel.profile_id", "builtin-host-claude"),
            ("agent_panel.agent", "claude"),
        ],
    );
    assert_eq!(reconcile_rotated_instances(&db, &[t1, t2]), 0);
    assert_eq!(
        db.get_instance("claude-1").unwrap().unwrap().herdr_address.as_deref(),
        Some("t3mv")
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn official_fallback_explicit_seat_name_rejects_different_seat() {
    let (dir, db) = temp_db("official-fallback-seat-mismatch");
    let rec = make_record("leader", Some("t3mv"), AgentKind::Claude, "builtin-host-claude", "/work/proj", "");
    db.upsert_instance(&rec).unwrap();
    let term = make_term("t3rq", "supervisor-ra603b4", "/work/proj", &[
        ("agent_panel.seat", "supervisor"),
        ("agent_panel.profile_id", "builtin-host-claude"),
        ("agent_panel.agent", "claude"),
    ]);
    assert_eq!(reconcile_rotated_instances(&db, &[term]), 0);
    assert_eq!(db.get_instance("leader").unwrap().unwrap().herdr_address.as_deref(), Some("t3mv"));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn official_fallback_explicit_seat_name_allows_same_seat() {
    let (dir, db) = temp_db("official-fallback-seat-match");
    let rec = make_record("leader", Some("t3mv"), AgentKind::Claude, "builtin-host-claude", "/work/proj", "");
    db.upsert_instance(&rec).unwrap();
    let term = make_term("t3rq", "leader-ra603b4", "/work/proj", &[
        ("agent_panel.seat", "Leader"),
        ("agent_panel.profile_id", "builtin-host-claude"),
        ("agent_panel.agent", "claude"),
    ]);
    assert_eq!(reconcile_rotated_instances(&db, &[term]), 1);
    assert_eq!(db.get_instance("leader").unwrap().unwrap().herdr_address.as_deref(), Some("t3rq"));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn official_fallback_auto_name_claude_dash_1_remains_compatible() {
    let (dir, db) = temp_db("official-fallback-auto-name");
    let rec = make_record("claude-1", Some("t3mv"), AgentKind::Claude, "builtin-host-claude", "/work/proj", "");
    db.upsert_instance(&rec).unwrap();
    let term = make_term("t3rq", "supervisor-rb704c5", "/work/proj", &[
        ("agent_panel.seat", "supervisor"),
        ("agent_panel.profile_id", "builtin-host-claude"),
        ("agent_panel.agent", "claude"),
    ]);
    assert_eq!(reconcile_rotated_instances(&db, &[term]), 1);
    assert_eq!(db.get_instance("claude-1").unwrap().unwrap().herdr_address.as_deref(), Some("t3rq"));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn s215_i667_non_numeric_engine_prefix_requires_exact_seat_label() {
    let (dir, db) = temp_db("s215-i667-non-numeric");
    let rec = make_record("claude-architect", Some("t-old"), AgentKind::Claude, "builtin-host-claude", "/work/proj", "");
    db.upsert_instance(&rec).unwrap();

    let wrong = make_term("t-wrong", "dev-r1", "/work/proj", &[
        ("agent_panel.seat", "dev"),
        ("agent_panel.profile_id", "builtin-host-claude"),
        ("agent_panel.agent", "claude"),
    ]);
    assert_eq!(reconcile_rotated_instances(&db, &[wrong]), 0, "mismatched seat label must not rebind claude-architect");

    let unlabeled = make_term("t-nolabel", "other-r1", "/work/proj", &[
        ("agent_panel.profile_id", "builtin-host-claude"),
        ("agent_panel.agent", "claude"),
    ]);
    assert_eq!(reconcile_rotated_instances(&db, &[unlabeled]), 0, "missing explicit seat label must not rebind claude-architect");

    let exact = make_term("t-ok", "x-r2", "/work/proj", &[
        ("agent_panel.seat", "Claude-Architect"),
        ("agent_panel.profile_id", "builtin-host-claude"),
        ("agent_panel.agent", "claude"),
    ]);
    assert_eq!(reconcile_rotated_instances(&db, &[exact]), 1, "matching explicit seat label must rebind claude-architect");
    assert_eq!(db.get_instance("claude-architect").unwrap().unwrap().herdr_address.as_deref(), Some("t-ok"));
    let _ = std::fs::remove_dir_all(dir);
}
