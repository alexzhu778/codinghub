//! Unit tests for `skill_invocations_devin` (`server/skill-invocations/devin.ts`).

use indexmap::IndexSet;
use ovis_agent_rules::skill_activity::{SkillActivity, SkillEvidence, SkillStatus};
use ovis_devin_muse_pack::{
    devin_prompt_skill, devin_session_skills, devin_tool_skill, devin_user_text,
};
use serde_json::{Map, Value, json};

#[test]
fn extracts_active_skill_names_from_cogs_json() {
    let cogs = r#"[
        {"lifetime":{"Unique":"skill/review"}},
        {"lifetime":{"Unique":"skill/deploy-prod"}},
        {"lifetime":{"Unique":"other/thing"}},
        {"lifetime":{"Unique":"skill/bad/name"}},
        {"lifetime":{"Shared":"skill/ignored"}},
        {"lifetime":{"Unique":"skill/review"}}
    ]"#;
    let skills = devin_session_skills(Some(cogs));
    let names: Vec<&str> = skills.iter().map(String::as_str).collect();
    assert_eq!(names, vec!["review", "deploy-prod"]);
}

#[test]
fn handles_invalid_missing_or_oversized_cogs_json() {
    assert!(devin_session_skills(None).is_empty());
    assert!(devin_session_skills(Some("not json")).is_empty());
    assert!(devin_session_skills(Some("{}")).is_empty());
    let oversized = "a".repeat(8 * 1024 * 1024 + 1);
    assert!(devin_session_skills(Some(&oversized)).is_empty());
}

#[test]
fn detects_expanded_prompt_skill_only_when_in_session_skills_and_expanded() {
    let mut skills = IndexSet::new();
    skills.insert("review".to_string());

    assert_eq!(
        devin_prompt_skill("Expanded body", "/review file.rs", &skills),
        Some(SkillActivity {
            name: "review".to_string(),
            evidence: SkillEvidence::Instructions,
            status: SkillStatus::Loaded,
            path: None,
        })
    );
    // Unexpanded (typed == content) returns None
    assert_eq!(devin_prompt_skill("/review", "/review", &skills), None);
    // Unknown skill returns None
    assert_eq!(devin_prompt_skill("Expanded", "/other", &skills), None);
    // Not a slash command returns None
    assert_eq!(devin_prompt_skill("Expanded", "review", &skills), None);
}

#[test]
fn maps_devin_skill_tool_call_statuses() {
    let mut args = Map::new();
    args.insert("skill".to_string(), Value::String("triage".to_string()));

    assert_eq!(
        devin_tool_skill("skill", &args, Some("completed")),
        Some(SkillActivity {
            name: "triage".to_string(),
            evidence: SkillEvidence::Invocation,
            status: SkillStatus::Loaded,
            path: None,
        })
    );
    assert_eq!(
        devin_tool_skill("skill", &args, Some("error"))
            .expect("err")
            .status,
        SkillStatus::Failed
    );
    assert_eq!(
        devin_tool_skill("skill", &args, Some("failed"))
            .expect("failed")
            .status,
        SkillStatus::Failed
    );
    assert_eq!(
        devin_tool_skill("skill", &args, Some("pending"))
            .expect("pending")
            .status,
        SkillStatus::Requested
    );
    assert_eq!(
        devin_tool_skill("skill", &args, None).expect("none").status,
        SkillStatus::Requested
    );
}

#[test]
fn rejects_non_skill_tool_or_invalid_skill_argument() {
    let mut args = Map::new();
    args.insert("skill".to_string(), Value::String("bad/name".to_string()));
    assert_eq!(devin_tool_skill("skill", &args, Some("completed")), None);

    let mut good = Map::new();
    good.insert("skill".to_string(), Value::String("lint".to_string()));
    assert_eq!(devin_tool_skill("bash", &good, Some("completed")), None);
}

#[test]
fn restores_user_slash_command_from_acp_content_blocks() {
    let meta_slash = json!({
        "extensions": {
            "chisel/acp-content-blocks": [{"type": "text", "text": "/my:skill arg1"}]
        }
    });
    assert_eq!(
        devin_user_text("expanded instructions", Some(&meta_slash)),
        "/my:skill arg1"
    );

    // Non-slash text falls back to stored content
    let meta_plain = json!({
        "extensions": {
            "chisel/acp-content-blocks": [{"type": "text", "text": "hello world"}]
        }
    });
    assert_eq!(devin_user_text("stored", Some(&meta_plain)), "stored");

    // Multiple blocks fall back to stored content
    let meta_two = json!({
        "extensions": {
            "chisel/acp-content-blocks": [
                {"type": "text", "text": "/a"},
                {"type": "text", "text": "/b"}
            ]
        }
    });
    assert_eq!(devin_user_text("stored", Some(&meta_two)), "stored");
}
