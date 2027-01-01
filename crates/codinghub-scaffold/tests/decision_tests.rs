//! Tests for `codinghub-scaffold::decision` (T833 M3a-B).
//!
//! Covers the authorization model (incl. the `I-509` regression),
//! 8-way concurrent appends under the exclusive lock, pre-claimed
//! id ownership/monotonicity, byte-preserving amendment, and
//! stale-lock recovery.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use codinghub_scaffold::decision::{
    DecisionAmendOpts, DecisionAppendOpts, DecisionCaller, DecisionMode, amend_decision,
    append_decision, authorize_caller, authorize_from_roster, format_decision_id, next_id,
    parse_decision_args, parse_decision_number, parse_roster_members,
};
use tempfile::TempDir;

fn project_with_decisions(initial: &str) -> (TempDir, PathBuf) {
    let dir = TempDir::new().expect("tempdir");
    let root = dir.path().to_path_buf();
    let ledger = root.join("ledger");
    fs::create_dir_all(&ledger).expect("ledger dir");
    fs::write(ledger.join("decisions.md"), initial).expect("write decisions.md");
    (dir, root)
}

fn decisions_text(root: &Path) -> String {
    fs::read_to_string(root.join("ledger").join("decisions.md")).expect("read decisions.md")
}

fn append_opts(title: &str, body: &str) -> DecisionAppendOpts {
    DecisionAppendOpts {
        title: title.to_string(),
        body: body.to_string(),
        id: None,
        date: Some("2026-12-24".to_string()),
    }
}

#[test]
fn test_i509_leader_and_architect_allowed_others_denied() {
    // leader -> allowed, owner is the caller name (I-509 regression:
    // the JS bug rejected exactly this caller as `unknown`).
    let leader = DecisionCaller {
        name: Some("alice".to_string()),
        position: Some("leader".to_string()),
        in_hc_terminal: true,
        in_subcli: false,
        roster_has_architect: false,
    };
    assert_eq!(authorize_caller(&leader).expect("leader allowed"), "alice");

    // architect with on-duty architect in roster -> allowed.
    let architect = DecisionCaller::architect("bob", true);
    assert_eq!(
        authorize_caller(&architect).expect("on-duty architect allowed"),
        "bob"
    );

    // architect without on-duty architect in roster -> denied.
    let architect_off = DecisionCaller::architect("bob", false);
    let err = authorize_caller(&architect_off).expect_err("architect without roster seat denied");
    assert_eq!(err.code, "DECISION_FORBIDDEN");
    assert_eq!(err.exit_code, 2);

    // supervisor -> denied.
    let err =
        authorize_caller(&DecisionCaller::supervisor("carol")).expect_err("supervisor denied");
    assert_eq!(err.code, "DECISION_FORBIDDEN");
    assert_eq!(err.exit_code, 2);

    // verifier -> denied.
    let err = authorize_caller(&DecisionCaller::verifier("dave")).expect_err("verifier denied");
    assert_eq!(err.code, "DECISION_FORBIDDEN");
    assert_eq!(err.exit_code, 2);

    // unknown / unmapped / empty position inside hc -> denied.
    for position in ["unknown", "unmapped", ""] {
        let caller = DecisionCaller {
            name: Some("erin".to_string()),
            position: Some(position.to_string()),
            in_hc_terminal: true,
            in_subcli: false,
            roster_has_architect: true,
        };
        let err = authorize_caller(&caller).expect_err(&format!("position {position:?} denied"));
        assert_eq!(err.code, "DECISION_FORBIDDEN");
        assert_eq!(err.exit_code, 2);
    }

    // subcli caller -> SUBCLI_FORBIDDEN exit 2, even for a leader.
    let mut subcli_leader = leader.clone();
    subcli_leader.in_subcli = true;
    let err = authorize_caller(&subcli_leader).expect_err("subcli leader denied");
    assert_eq!(err.code, "SUBCLI_FORBIDDEN");
    assert_eq!(err.exit_code, 2);
    assert_eq!(err.to_rpc_error().code, "SUBCLI_FORBIDDEN");
    assert_eq!(err.to_rpc_error().exit_code, 2);

    // host human (not in hc, no restricted role) -> allowed.
    let human = DecisionCaller::human();
    assert_eq!(authorize_caller(&human).expect("human allowed"), "human");
    let host_default = DecisionCaller::default();
    assert_eq!(
        authorize_caller(&host_default).expect("host default allowed as human"),
        "human"
    );
}

#[test]
fn test_authorize_from_roster_parses_md_correctly() {
    // Real roster.md member-table shape (名字 | 职位 | ...).
    // I-509 replica: passing roster *text* must resolve the real
    // position — never collapse to `unknown`.
    let roster_md = "\
# roster\n\
\n\
| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 备注 | 状态 |\n\
|---|---|---|---|---|---|---|\n\
| alice | leader | claude | leader-t1 | sess-a | — | 在线 |\n\
| bob | architect | claude | arch-t1 | sess-b | — | 在线 |\n\
| carol | supervisor | claude | sup-t1 | sess-c | — | 在线 |\n\
| dave | verifier | claude | ver-t1 | sess-d | — | 在线 |\n\
";

    assert_eq!(
        authorize_from_roster(roster_md, Some("alice"), true, false)
            .expect("leader parsed from roster text"),
        "alice"
    );
    assert_eq!(
        authorize_from_roster(roster_md, Some("bob"), true, false)
            .expect("on-duty architect parsed from roster text"),
        "bob"
    );

    let err = authorize_from_roster(roster_md, Some("carol"), true, false)
        .expect_err("supervisor denied from roster");
    assert_eq!(err.code, "DECISION_FORBIDDEN");
    assert_eq!(err.exit_code, 2);

    let err = authorize_from_roster(roster_md, Some("dave"), true, false)
        .expect_err("verifier denied from roster");
    assert_eq!(err.code, "DECISION_FORBIDDEN");

    // Unknown seat inside hc -> unmapped denial (not silent allow).
    let err = authorize_from_roster(roster_md, Some("ghost"), true, false)
        .expect_err("unmapped seat denied");
    assert_eq!(err.code, "DECISION_FORBIDDEN");

    // Host human with no hc seat -> allowed.
    assert_eq!(
        authorize_from_roster(roster_md, None, false, false).expect("host human allowed"),
        "human"
    );

    // subcli flag beats any roster position.
    let err = authorize_from_roster(roster_md, Some("alice"), true, true)
        .expect_err("subcli denied from roster");
    assert_eq!(err.code, "SUBCLI_FORBIDDEN");
    assert_eq!(err.exit_code, 2);

    // Architect declared but off-duty (离线) -> roster_has_architect
    // is false, so the architect caller is denied.
    let off_duty_roster = "\
| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 备注 | 状态 |\n\
|---|---|---|---|---|---|---|\n\
| bob | architect | claude | arch-t1 | sess-b | — | 离线 |\n\
";
    let err = authorize_from_roster(off_duty_roster, Some("bob"), true, false)
        .expect_err("off-duty architect denied");
    assert_eq!(err.code, "DECISION_FORBIDDEN");

    // Legacy shape (first column is 职位, full legacy column set) still
    // resolves by name via the shared roster parser (C1414 #7).
    let legacy_roster = "\
| 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 状态 | 备注 |\n\
|---|---|---|---|---|---|---|---|\n\
| leader | claude | leader-t1 | sess-l | — | — | 在线 | — |\n\
";
    assert_eq!(
        authorize_from_roster(legacy_roster, Some("leader"), true, false)
            .expect("legacy leader row allowed"),
        "leader"
    );
}

#[test]
fn test_eight_concurrent_appends_no_id_collision() {
    let (_dir, root) = project_with_decisions("");
    let root_ref = &root;

    let results: Vec<_> = std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for i in 0..8 {
            let caller = DecisionCaller::leader("alice");
            let opts = DecisionAppendOpts {
                title: format!("concurrent title {i}"),
                body: format!("concurrent body {i}\nsecond line {i}"),
                id: None,
                date: Some("2026-12-24".to_string()),
            };
            handles.push(scope.spawn(move || append_decision(root_ref, &caller, &opts)));
        }
        handles
            .into_iter()
            .map(|handle| handle.join().expect("append thread panicked"))
            .collect::<Vec<_>>()
    });

    let mut ids: HashSet<String> = HashSet::new();
    let mut nums: Vec<i64> = Vec::new();
    for result in &results {
        let outcome = result.as_ref().expect("concurrent append succeeded");
        let id = outcome
            .id
            .clone()
            .expect("result id present")
            .expect("result id present");
        assert!(ids.insert(id), "duplicate id allocated concurrently");
        nums.push(outcome.num.expect("result num present"));
    }
    assert_eq!(ids.len(), 8);
    nums.sort_unstable();
    assert_eq!(
        nums,
        vec![1, 2, 3, 4, 5, 6, 7, 8],
        "ids continuous, no gaps"
    );

    let text = decisions_text(&root);
    let heading_count = text
        .lines()
        .filter(|line| line.starts_with("## D-"))
        .count();
    assert_eq!(heading_count, 8, "exactly 8 complete sections");
    for i in 0..8 {
        let marker = format!("concurrent body {i}\n");
        assert_eq!(
            text.matches(&marker).count(),
            1,
            "body {i} present exactly once, uncorrupted"
        );
    }
    assert!(text.ends_with('\n'), "file keeps trailing newline");
}

#[test]
fn test_preclaimed_next_id_ownership_and_monotonic() {
    let (_dir, root) = project_with_decisions("");
    let alice = DecisionCaller::leader("alice");
    let bob = DecisionCaller::leader("bob");

    // next-id allocates D-001 for alice and writes the claim.
    let claimed = next_id(&root, &alice).expect("next-id succeeds");
    assert_eq!(claimed.id, "D-001");
    assert_eq!(claimed.num, 1);
    let claim_path = root
        .join("ledger")
        .join(".decision-claims")
        .join("D-001.json");
    assert!(claim_path.exists(), "claim file written");

    // Same owner appends with the pre-claimed id -> succeeds.
    let append = append_decision(
        &root,
        &alice,
        &DecisionAppendOpts {
            title: "pre-claimed".to_string(),
            body: "claimed body".to_string(),
            id: Some("D-001".to_string()),
            date: Some("2026-12-24".to_string()),
        },
    )
    .expect("owner append with pre-claimed id succeeds");
    assert_eq!(append.id, Some(Some("D-001".to_string())));
    assert_eq!(append.num, Some(1));

    // Re-appending the now-existing id -> ID_TAKEN.
    let err = append_decision(
        &root,
        &alice,
        &DecisionAppendOpts {
            title: "duplicate".to_string(),
            body: "duplicate body".to_string(),
            id: Some("D-001".to_string()),
            date: Some("2026-12-24".to_string()),
        },
    )
    .expect_err("duplicate id rejected");
    assert_eq!(err.code, "ID_TAKEN");
    assert_eq!(err.exit_code, 2);
    assert_eq!(err.js_code(), "DECISION_ID_TAKEN");

    // alice pre-claims D-002; bob (different owner) is rejected.
    let claimed2 = next_id(&root, &alice).expect("second next-id");
    assert_eq!(claimed2.id, "D-002");
    let err = append_decision(
        &root,
        &bob,
        &DecisionAppendOpts {
            title: "hijack".to_string(),
            body: "hijack body".to_string(),
            id: Some("D-002".to_string()),
            date: Some("2026-12-24".to_string()),
        },
    )
    .expect_err("foreign claim rejected");
    assert_eq!(err.code, "CLAIM_MISMATCH");
    assert_eq!(err.exit_code, 2);
    assert_eq!(err.js_code(), "DECISION_CLAIM_MISMATCH");

    // Monotonicity: an explicit id below the current max (and not
    // the caller's own pre-claim) is rejected.
    let (_dir2, root2) = project_with_decisions("");
    append_decision(
        &root2,
        &alice,
        &DecisionAppendOpts {
            title: "jump".to_string(),
            body: "jump body".to_string(),
            id: Some("D-005".to_string()),
            date: Some("2026-12-24".to_string()),
        },
    )
    .expect("explicit forward id succeeds");
    let err = append_decision(
        &root2,
        &alice,
        &DecisionAppendOpts {
            title: "backwards".to_string(),
            body: "backwards body".to_string(),
            id: Some("D-003".to_string()),
            date: Some("2026-12-24".to_string()),
        },
    )
    .expect_err("non-monotonic id rejected");
    assert_eq!(err.code, "ID_NOT_MONOTONIC");
    assert_eq!(err.exit_code, 2);
}

#[test]
fn test_amend_only_appends_never_mutates_original_text() {
    let original = "\
## D-001（2026-01-01）first title\n\
\n\
body one\n\
\n\
## D-002（2026-01-02）second title\n\
\n\
body two\n";
    let (_dir, root) = project_with_decisions(original);
    let leader = DecisionCaller::leader("alice");

    // Amend D-001: the amendment block is inserted at the end of
    // the D-001 section; every original byte survives verbatim.
    let outcome = amend_decision(
        &root,
        &leader,
        &DecisionAmendOpts {
            id: "D-001".to_string(),
            body: "- **【勘误】corrected detail".to_string(),
        },
    )
    .expect("amend D-001 succeeds");
    assert_eq!(outcome.id, Some(Some("D-001".to_string())));
    assert!(outcome.inserted_at.is_some());

    let after = decisions_text(&root);
    let expected = original.replacen("## D-002", "- **【勘误】corrected detail\n\n## D-002", 1);
    assert_eq!(
        after, expected,
        "original text preserved byte-for-byte around the insertion"
    );

    // Amend the last section: block lands at EOF.
    amend_decision(
        &root,
        &leader,
        &DecisionAmendOpts {
            id: "D-002".to_string(),
            body: "- **【增补】extra detail".to_string(),
        },
    )
    .expect("amend last section succeeds");
    let after_last = decisions_text(&root);
    assert!(
        after_last.ends_with("body two\n- **【增补】extra detail\n"),
        "last-section amendment appended at EOF: {after_last:?}"
    );
    // The D-001 amendment and both original bodies are untouched.
    assert!(after_last.contains("body one\n"));
    assert!(after_last.contains("- **【勘误】corrected detail\n\n## D-002"));

    // Supervisor amendment is forbidden and leaves the file intact.
    let snapshot = decisions_text(&root);
    let err = amend_decision(
        &root,
        &DecisionCaller::supervisor("carol"),
        &DecisionAmendOpts {
            id: "D-001".to_string(),
            body: "- **【勘误】nope".to_string(),
        },
    )
    .expect_err("supervisor amend denied");
    assert_eq!(err.code, "DECISION_FORBIDDEN");
    assert_eq!(decisions_text(&root), snapshot);

    // Missing target -> NOT_FOUND (exit 2).
    let err = amend_decision(
        &root,
        &leader,
        &DecisionAmendOpts {
            id: "D-999".to_string(),
            body: "- **【勘误】nowhere".to_string(),
        },
    )
    .expect_err("missing amend target rejected");
    assert_eq!(err.code, "NOT_FOUND");
    assert_eq!(err.exit_code, 2);

    // Body without a required prefix -> AMEND_INVALID (exit 2).
    let err = amend_decision(
        &root,
        &leader,
        &DecisionAmendOpts {
            id: "D-001".to_string(),
            body: "plain text without prefix".to_string(),
        },
    )
    .expect_err("prefix-less amendment rejected");
    assert_eq!(err.code, "AMEND_INVALID");
    assert_eq!(err.exit_code, 2);
}

fn dead_pid() -> i64 {
    // Spawn a child that exits immediately and reuse its (now dead)
    // pid; fall back to a certainly-dead large pid.
    if let Ok(mut child) = Command::new("sleep").arg("0").spawn() {
        let pid = i64::from(child.id());
        let _ = child.wait();
        return pid;
    }
    999_999
}

#[test]
fn test_stale_lock_recovery() {
    let (_dir, root) = project_with_decisions("");
    let lock_path = root.join("ledger").join(".decision-id.lock");

    // Plant a stale lock: dead pid + timestamp 60 s in the past
    // (beyond the 30 s stale threshold).
    let old_ts = i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock after epoch")
            .as_millis(),
    )
    .expect("ts fits i64")
        - 60_000;
    let stale_payload = format!(
        "{{\"pid\":{},\"owner\":\"ghost\",\"ts\":{},\"createdAt\":\"2020-01-01T00:00:00.000Z\"}}\n",
        dead_pid(),
        old_ts
    );
    fs::write(&lock_path, stale_payload).expect("plant stale lock");

    // The stale lock must be recovered: append succeeds.
    let leader = DecisionCaller::leader("alice");
    let outcome = append_decision(
        &root,
        &leader,
        &append_opts("recovered", "after stale lock"),
    )
    .expect("append recovers from stale lock");
    assert_eq!(outcome.id, Some(Some("D-001".to_string())));

    // The recovered lock was released on completion.
    assert!(
        !lock_path.exists(),
        "lock file removed after the recovered operation"
    );
    assert!(decisions_text(&root).contains("after stale lock"));
}

#[test]
fn test_validation_and_args_helpers() {
    assert_eq!(format_decision_id(7).expect("format"), "D-007");
    assert_eq!(format_decision_id(1234).expect("format"), "D-1234");
    assert!(format_decision_id(0).is_err());
    assert_eq!(parse_decision_number("D-042"), Some(42));
    assert_eq!(parse_decision_number("D-42"), None);
    assert_eq!(parse_decision_number("nope"), None);

    let (_dir, root) = project_with_decisions("");
    let leader = DecisionCaller::leader("alice");

    // Invalid date rejected before any write.
    let err = append_decision(
        &root,
        &leader,
        &DecisionAppendOpts {
            title: "bad date".to_string(),
            body: "body".to_string(),
            id: None,
            date: Some("24-12-2026".to_string()),
        },
    )
    .expect_err("invalid date rejected");
    assert_eq!(err.code, "INVALID_DATE");
    assert_eq!(err.exit_code, 2);

    // Heading injection through the body rejected.
    let err = append_decision(
        &root,
        &leader,
        &append_opts("inject", "text\n## D-999 forged heading"),
    )
    .expect_err("heading injection rejected");
    assert_eq!(err.code, "DECISION_INVALID_ARGS");
    assert_eq!(err.exit_code, 2);

    // Subcli caller cannot append at all.
    let mut subcli_caller = leader.clone();
    subcli_caller.in_subcli = true;
    let err = append_decision(&root, &subcli_caller, &append_opts("t", "b"))
        .expect_err("subcli append denied");
    assert_eq!(err.code, "SUBCLI_FORBIDDEN");
    assert_eq!(err.exit_code, 2);

    // CLI arg parsing: separate and `=` spellings, mode handling.
    let args = parse_decision_args(&[
        "--append".to_string(),
        "--title=hello".to_string(),
        "--body-file".to_string(),
        "/tmp/body.md".to_string(),
        "--id".to_string(),
        "D-003".to_string(),
    ])
    .expect("args parse");
    assert_eq!(args.mode, Some(DecisionMode::Append));
    assert_eq!(args.title.as_deref(), Some("hello"));
    assert_eq!(args.body_file.as_deref(), Some("/tmp/body.md"));
    assert_eq!(args.id.as_deref(), Some("D-003"));

    let err = parse_decision_args(&["--bogus".to_string()]).expect_err("unknown flag rejected");
    assert_eq!(err.code, "DECISION_INVALID_ARGS");
}

#[test]
fn test_parse_roster_members_via_shared_parser() {
    // `parse_roster_members` delegates to `codinghub_project::roster`
    // (C1414 #7): modern and legacy member tables both resolve to
    // (name, position) pairs, with position falling back to the name.
    let modern = "\
| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 备注 | 状态 |\n\
|---|---|---|---|---|---|---|\n\
| alice | leader | claude | leader-t1 | sess-a | — | 在线 |\n\
| bob | architect | claude | arch-t1 | sess-b | — | 在线 |\n\
";
    let members = parse_roster_members(modern);
    assert_eq!(
        members
            .iter()
            .map(|m| (m.name.as_str(), m.position.as_str()))
            .collect::<Vec<_>>(),
        vec![("alice", "leader"), ("bob", "architect")]
    );

    let legacy = "\
| 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 状态 | 备注 |\n\
|---|---|---|---|---|---|---|---|\n\
| leader | claude | leader-t1 | sess-l | — | — | 在线 | — |\n\
";
    let members = parse_roster_members(legacy);
    assert_eq!(
        members
            .iter()
            .map(|m| (m.name.as_str(), m.position.as_str()))
            .collect::<Vec<_>>(),
        vec![("leader", "leader")]
    );
    assert!(parse_roster_members("").is_empty());
    assert!(parse_roster_members("no tables here").is_empty());
}

#[test]
fn test_corrupt_claim_files_rejected_cleanly() {
    // C1414 #11: a present-but-corrupt claim file (non-object JSON,
    // invalid JSON, wrong field types, embedded-id mismatch) must be
    // rejected with CLAIM_MISMATCH — never panic, never silently act
    // as "no claim" — and must leave decisions.md untouched. The
    // corrupt file's NUMBER stays reserved (filename scan), so
    // `next_id` skips past it instead of colliding.
    let corrupt_bodies = [
        "[{\"id\":\"D-001\",\"owner\":\"alice\"}]",
        "\"alice\"",
        "42",
        "{oops",
        "{\"id\":\"D-009\",\"owner\":\"alice\"}",
        "{\"id\":\"D-001\",\"owner\":123}",
    ];
    for body in corrupt_bodies {
        let (_dir, root) = project_with_decisions("");
        let claims_dir = root.join("ledger").join(".decision-claims");
        fs::create_dir_all(&claims_dir).expect("claims dir");
        fs::write(claims_dir.join("D-001.json"), body).expect("write corrupt claim");

        let alice = DecisionCaller::leader("alice");
        let err = append_decision(
            &root,
            &alice,
            &DecisionAppendOpts {
                title: "corrupt claim".to_string(),
                body: "body".to_string(),
                id: Some("D-001".to_string()),
                date: Some("2026-12-24".to_string()),
            },
        )
        .expect_err("corrupt claim rejected");
        assert_eq!(err.code, "CLAIM_MISMATCH", "claim body: {body}");
        assert_eq!(err.exit_code, 2, "claim body: {body}");
        assert_eq!(decisions_text(&root), "", "ledger untouched for: {body}");
    }

    // Number reservation: corrupt D-001.json still burns D-001.
    let (_dir, root) = project_with_decisions("");
    let claims_dir = root.join("ledger").join(".decision-claims");
    fs::create_dir_all(&claims_dir).expect("claims dir");
    fs::write(claims_dir.join("D-001.json"), "[\"not\",\"an\",\"object\"]").expect("write claim");
    let alice = DecisionCaller::leader("alice");
    let claimed = next_id(&root, &alice).expect("next-id skips corrupt claim number");
    assert_eq!(claimed.id, "D-002");
    assert_eq!(claimed.num, 2);
}
