use ovis_agent_rules::skill_activity::{SkillActivity, SkillEvidence, SkillStatus};
use ovis_conv_aux::skill_invocations::{
    ClaudeCommandEcho, agy_invoked_skills, claude_command_echo, grok_prompt_skill,
    opencode_skill_invocation,
};
use serde_json::json;

#[test]
fn agy_invoked_skills_extracts_verified_first_mention() {
    let metadata = "\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-10-01 12:00:00\n\nThe user has mentioned some items in the form @[ITEM]. Here is extra information about the items that were mentioned by the user, in the order that they appear:\n\n/deploy-app is a [Slash Command]:\n<SKILL>The user has explicitly invoked the (deploy-app) skill.\nBody...";
    let got = agy_invoked_skills("please run /deploy-app now", metadata);
    assert_eq!(
        got,
        vec![SkillActivity {
            name: "deploy-app".to_string(),
            evidence: SkillEvidence::Instructions,
            status: SkillStatus::Loaded,
            path: None,
        }]
    );
}

#[test]
fn agy_invoked_skills_rejects_envelope_tags_mismatch_and_untyped() {
    let metadata = "<ADDITIONAL_METADATA>\nThe current local time is: now\n\nThe user has mentioned some items in the form @[ITEM]. Here is extra information about the items that were mentioned by the user, in the order that they appear:\n\n/deploy is a [Slash Command]:\n<SKILL>The user has explicitly invoked the (deploy) skill.";
    // Request containing envelope tags is rejected
    assert!(agy_invoked_skills("/deploy <USER_REQUEST>", metadata).is_empty());
    // Untyped command is rejected
    assert!(agy_invoked_skills("deploy without slash", metadata).is_empty());
    // Substring match (/deploy-extra) is rejected
    assert!(agy_invoked_skills("/deploy-extra", metadata).is_empty());
    // Mismatched command vs skill name is rejected
    let mismatched = metadata.replace("(deploy)", "(other)");
    assert!(agy_invoked_skills("/deploy", &mismatched).is_empty());
}

#[test]
fn claude_command_echo_parses_user_skill_and_rejects_builtins() {
    let raw = "<command-message>my-skill</command-message>\n<command-name>/my-skill</command-name>\n<command-args>  --dry-run  </command-args>";
    assert_eq!(
        claude_command_echo(raw),
        Some(ClaudeCommandEcho {
            text: "/my-skill --dry-run".to_string(),
            skill: SkillActivity {
                name: "my-skill".to_string(),
                evidence: SkillEvidence::Invocation,
                status: SkillStatus::Requested,
                path: None,
            },
        })
    );

    // Built-in Claude command (e.g., "clear" or "compact") is excluded
    let builtin = "<command-message>compact</command-message><command-name>/compact</command-name><command-args></command-args>";
    assert_eq!(claude_command_echo(builtin), None);

    // Mismatched message vs name is rejected
    let bad = "<command-message>a</command-message><command-name>/b</command-name><command-args></command-args>";
    assert_eq!(claude_command_echo(bad), None);
}

#[test]
fn grok_prompt_skill_extracts_marked_tui_skill_and_ignores_print_mode() {
    let content = json!({
        "_meta": {
            "displayAsSkill": true,
            "displayText": "/code-review check src/lib.rs"
        }
    });
    assert_eq!(
        grok_prompt_skill(&content),
        Some(SkillActivity {
            name: "code-review".to_string(),
            evidence: SkillEvidence::Invocation,
            status: SkillStatus::Requested,
            path: None,
        })
    );

    // Without displayAsSkill: true -> None
    assert_eq!(
        grok_prompt_skill(
            &json!({"_meta": {"displayAsSkill": false, "displayText": "/code-review"}})
        ),
        None
    );
    // Without leading slash -> None
    assert_eq!(
        grok_prompt_skill(
            &json!({"_meta": {"displayAsSkill": true, "displayText": "code-review"}})
        ),
        None
    );
}

#[test]
fn opencode_skill_invocation_collapses_expansion_and_preserves_invalid() {
    let expanded = "Skill instructions body\n\nBase directory for this skill: /home/u/.opencode/skills/my-skill\nRelative paths in this skill (e.g., scripts/, references/) are relative to this base directory.\n\nfix tests";
    assert_eq!(opencode_skill_invocation(expanded), "/my-skill fix tests");

    let no_args = "Body\n\nBase directory for this skill: C:\\Users\\u\\skills\\review-pr\r\nRelative paths in this skill (e.g., scripts/, references/) are relative to this base directory.\r\n\r\n";
    assert_eq!(opencode_skill_invocation(no_args), "/review-pr");

    let invalid_name = "Body\n\nBase directory for this skill: /tmp/UPPER_INVALID\nRelative paths in this skill (e.g., scripts/, references/) are relative to this base directory.\n\narg";
    assert_eq!(opencode_skill_invocation(invalid_name), invalid_name);
}
