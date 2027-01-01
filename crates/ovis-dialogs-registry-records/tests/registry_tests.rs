use std::collections::BTreeMap;

use ovis_dialogs_registry_records::core_compat::shared::{
    ListMode, ReaderContext, RereadMode, one_per_pass,
};
use ovis_dialogs_registry_records::index::{SUPPORTED_ENGINES, readers};
use ovis_dialogs_registry_records::registry::{
    SCREEN_READ_AGENTS, agent_picker_waits, is_pi_questionnaire_screen, reader_for, readers_for,
    waits,
};

fn expected_snapshot() -> BTreeMap<&'static str, (RereadMode, ListMode)> {
    BTreeMap::from([
        ("claude-question", (RereadMode::None, ListMode::None)),
        ("claude-submit", (RereadMode::None, ListMode::None)),
        ("claude-approval", (RereadMode::None, ListMode::None)),
        ("claude-plan", (RereadMode::None, ListMode::None)),
        ("claude-confirm", (RereadMode::BeforeCommit, ListMode::None)),
        (
            "claude-model",
            (RereadMode::BeforeCommit, ListMode::LetterWindow),
        ),
        (
            "claude-effort",
            (RereadMode::BeforeCommit, ListMode::Slider),
        ),
        ("claude-held", (RereadMode::None, ListMode::None)),
        ("claude-goal", (RereadMode::BeforeCommit, ListMode::None)),
        ("codex-menu", (RereadMode::None, ListMode::None)),
        ("codex-question", (RereadMode::None, ListMode::None)),
        ("codex-async-question", (RereadMode::None, ListMode::None)),
        ("codex-approval", (RereadMode::None, ListMode::None)),
        (
            "codex-model",
            (RereadMode::BeforeCommit, ListMode::LetterWindow),
        ),
        (
            "opencode-question",
            (RereadMode::BeforeCommit, ListMode::None),
        ),
        (
            "opencode-permission",
            (RereadMode::BeforeCommit, ListMode::None),
        ),
        ("opencode-v1-question", (RereadMode::None, ListMode::None)),
        ("agy-question", (RereadMode::None, ListMode::None)),
        ("agy-approval", (RereadMode::None, ListMode::None)),
        ("agy-trust", (RereadMode::BeforeCommit, ListMode::None)),
        ("fallback-menu", (RereadMode::None, ListMode::None)),
        ("fallback-keys", (RereadMode::None, ListMode::None)),
    ])
}

#[test]
fn registers_every_snapshot_reader_once() {
    let all = readers();
    let mut ids: Vec<String> = all.iter().map(|r| r.id.clone()).collect();
    ids.sort();
    let expected: Vec<String> = expected_snapshot()
        .keys()
        .map(|k| (*k).to_string())
        .collect();
    assert_eq!(ids, expected);
}

#[test]
fn preserves_every_reader_reread_and_list_behavior() {
    let snap = expected_snapshot();
    for reader in readers() {
        let (reread, list) = snap
            .get(reader.id.as_str())
            .expect("reader present in snapshot");
        assert_eq!(reader.reread, *reread, "reread mismatch for {}", reader.id);
        assert_eq!(reader.list, *list, "list mismatch for {}", reader.id);
    }
}

#[test]
fn keeps_fallback_readers_last_for_supported_and_unknown_agents() {
    let mut agents: Vec<&str> = SUPPORTED_ENGINES.to_vec();
    agents.extend(["", "unknown"]);
    for agent in agents {
        let ids: Vec<String> = readers_for(agent).into_iter().map(|r| r.id).collect();
        let tail: Vec<&str> = ids[ids.len() - 2..].iter().map(String::as_str).collect();
        assert_eq!(
            tail,
            vec!["fallback-menu", "fallback-keys"],
            "fallback tail mismatch for agent {agent:?}"
        );
    }
}

#[test]
fn covers_every_agent_a_reader_names() {
    let mut agents: Vec<String> = readers()
        .into_iter()
        .flat_map(|r| r.agents)
        .filter(|a| a != "*")
        .collect();
    agents.sort();
    agents.dedup();
    assert_eq!(agents, vec!["agy", "claude", "codex", "opencode"]);
}

#[test]
fn offers_each_supported_agent_screen_to_readers_in_fixed_order() {
    let expected_order: BTreeMap<&str, Vec<&str>> = BTreeMap::from([
        ("", vec!["fallback-menu", "fallback-keys"]),
        (
            "agy",
            vec![
                "agy-question",
                "agy-approval",
                "agy-trust",
                "fallback-menu",
                "fallback-keys",
            ],
        ),
        (
            "claude",
            vec![
                "claude-goal",
                "claude-question",
                "claude-submit",
                "claude-approval",
                "claude-plan",
                "claude-confirm",
                "claude-model",
                "claude-effort",
                "claude-held",
                "fallback-menu",
                "fallback-keys",
            ],
        ),
        (
            "codex",
            vec![
                "codex-menu",
                "codex-question",
                "codex-async-question",
                "codex-approval",
                "codex-model",
                "fallback-menu",
                "fallback-keys",
            ],
        ),
        (
            "opencode",
            vec![
                "opencode-question",
                "opencode-permission",
                "opencode-v1-question",
                "fallback-menu",
                "fallback-keys",
            ],
        ),
        ("grok", vec!["fallback-menu", "fallback-keys"]),
        ("kimi", vec!["fallback-menu", "fallback-keys"]),
        ("zcode", vec!["fallback-menu", "fallback-keys"]),
    ]);

    for (agent, expected_ids) in expected_order {
        let actual: Vec<String> = readers_for(agent).into_iter().map(|r| r.id).collect();
        let expected: Vec<String> = expected_ids.into_iter().map(ToString::to_string).collect();
        assert_eq!(actual, expected, "order mismatch for agent {agent:?}");
    }
}

#[test]
fn unsupported_engines_are_pruned_and_fall_through_to_fallback() {
    let forbidden = [
        "hermes", "dsh", "dsh-tui", "kiro", "letta", "cmd", "devin", "omo", "muse", "copilot",
        "gjc",
    ];
    for agent in forbidden {
        let ids: Vec<String> = readers_for(agent).into_iter().map(|r| r.id).collect();
        assert_eq!(
            ids,
            vec!["fallback-menu".to_string(), "fallback-keys".to_string()],
            "forbidden engine {agent} must fall through to fallback only"
        );
        assert!(
            !SCREEN_READ_AGENTS.contains(&agent),
            "forbidden engine {agent} must not be in SCREEN_READ_AGENTS"
        );
    }
    assert!(reader_for("fallback-gjc-menu").is_none());
    assert!(reader_for("hermes-question").is_none());
    assert!(reader_for("omo-model").is_none());
    assert!(reader_for("kiro-approval").is_none());
}

#[test]
fn one_per_pass_runs_shared_parser_once_per_screen_and_read_pass() {
    let runs = std::cell::Cell::new(0usize);
    let mut read = one_per_pass(|screen, _| {
        runs.set(runs.get() + 1);
        screen.len()
    });
    let first = ReaderContext::for_agent("claude");
    let second = ReaderContext::for_agent("claude");
    assert_eq!(
        vec![
            read("menu", &first),
            read("menu", &first),
            read("menu", &first)
        ],
        vec![4, 4, 4]
    );
    assert_eq!(runs.get(), 1);
    assert_eq!(read("other", &first), 5);
    assert_eq!(runs.get(), 2);
    assert_eq!(read("other", &second), 5);
    assert_eq!(runs.get(), 3);
}

#[test]
fn waits_and_agent_picker_waits_cover_pi_questionnaire_and_agy_approval() {
    let pi_screen =
        "Question?\n──────────\n↑↓ navigate • Enter select • Esc cancel\n~/app\n1.2%/200k";
    assert!(is_pi_questionnaire_screen(pi_screen));
    assert!(waits("pi", pi_screen));
    assert!(!waits("claude", pi_screen));

    let agy_cmd = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/agy-1.5.19-command-review.txt"
    ));
    assert!(agent_picker_waits("agy", agy_cmd));
    assert!(!agent_picker_waits("claude", agy_cmd));
}
