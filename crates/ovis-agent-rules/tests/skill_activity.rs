use ovis_agent_rules::skill_activity::{
    codex_read_call, codex_read_skills, hermes_skill_prompt, invoked_skill, selected_skill,
    skill_document, skill_invocation_prompt, skill_prompt_message, SkillActivity, SkillEvidence,
    SkillPromptResult, SkillStatus,
};
use serde_json::{json, Map, Value};

const ENVELOPE: &str =
    "<skill>\n<name>review</name>\n<path>/skills/review/SKILL.md</path>\nPRIVATE INSTRUCTIONS\n</skill>";

const HERMES_SINGLE_FIXTURE: &str = "\
[IMPORTANT: The user has invoked the \"probe-skill\" skill, indicating they want you to follow its instructions. The full skill content is loaded below.]

---
name: probe-skill
description: Probe skill for herdr-web-ui fixtures.
---

Reply with the single word PROBED.

[Skill directory: /tmp/ulw-allagent.Oyfi/tmp-3/hermes-home/skills/probe-skill]
Resolve any relative paths in this skill (e.g. `scripts/foo.js`, `templates/config.yaml`) against that directory, then run them with the terminal tool using the absolute path.

The user has provided the following instruction alongside the skill invocation: hello";

const HERMES_BUNDLE_FIXTURE: &str = "\
[IMPORTANT: The user has invoked the \"probe-bundle\" skill bundle, loading 2 skills together. Treat every skill below as active guidance for this turn.]

Bundle: probe-bundle
Skills loaded: probe-skill, probe-skill-two

User instruction: hello

[Loaded as part of the \"probe-bundle\" skill bundle.]

---
name: probe-skill
description: Probe skill for herdr-web-ui fixtures.
---

Reply with the single word PROBED.

[Skill directory: /tmp/ulw-allagent.Oyfi/tmp-3/hermes-home/skills/probe-skill]
Resolve any relative paths in this skill (e.g. `scripts/foo.js`, `templates/config.yaml`) against that directory, then run them with the terminal tool using the absolute path.

[Loaded as part of the \"probe-bundle\" skill bundle.]

---
name: probe-skill-two
description: Second probe skill for herdr-web-ui fixtures.
---

Reply with the single word BUNDLED.

[Skill directory: /tmp/ulw-allagent.Oyfi/tmp-3/hermes-home/skills/probe-skill-two]
Resolve any relative paths in this skill (e.g. `scripts/foo.js`, `templates/config.yaml`) against that directory, then run them with the terminal tool using the absolute path.";

fn obj(val: Value) -> Map<String, Value> {
    val.as_object().cloned().unwrap_or_default()
}

fn invoked(name: &str, location: &str) -> String {
    format!(
        "The user explicitly invoked the \"{name}\" skill. Follow the instructions in <skill-instruction> as binding for this request, while respecting higher-priority instructions.\n\n<skill-instruction name=\"{name}\" location=\"{location}\">\nReferences are relative to /home/u/.omo/skills/{name}.\n\nPRIVATE {name} INSTRUCTIONS\n</skill-instruction>"
    )
}

fn loaded(name: &str) -> SkillActivity {
    SkillActivity {
        name: name.into(),
        path: Some(format!("/home/u/.omo/skills/{name}/SKILL.md")),
        evidence: SkillEvidence::Instructions,
        status: SkillStatus::Loaded,
    }
}

// Original: "Claude records skill request, invocation and failure without claiming task completion"
#[test]
fn claude_records_skill_request_invocation_and_failure() {
    assert_eq!(
        invoked_skill("Skill", &obj(json!({ "skill": "plugin:review" }))),
        Some(SkillActivity {
            name: "plugin:review".into(),
            evidence: SkillEvidence::Invocation,
            status: SkillStatus::Requested,
            path: None,
        })
    );
    assert_eq!(
        invoked_skill("Read", &obj(json!({ "file_path": "/notes/review.txt" }))),
        None
    );
    assert_eq!(skill_document("/notes/review.txt"), None);
}

// Original: "Codex selected instructions become assistant skill evidence, not a user bubble or exposed prompt"
#[test]
fn codex_selected_instructions_become_assistant_skill_evidence() {
    assert_eq!(
        selected_skill(ENVELOPE),
        Some(SkillActivity {
            name: "review".into(),
            path: Some("/skills/review/SKILL.md".into()),
            evidence: SkillEvidence::Instructions,
            status: SkillStatus::Loaded,
        })
    );
    assert_eq!(selected_skill(&format!("Please explain {ENVELOPE}")), None);
    assert_eq!(selected_skill(&ENVELOPE[..ENVELOPE.len() - 8]), None);
    assert_eq!(
        selected_skill("<skills_instructions>available skills</skills_instructions>"),
        None
    );
}

// Original: "Codex native completed read events work through code-mode wrappers, deduplicate and survive incremental snapshots"
#[test]
fn codex_native_completed_read_events_work_through_code_mode_wrappers() {
    let base = json!({
        "type": "CommandExecution",
        "id": "exec-one",
        "parsed_cmd": [{ "type": "read", "path": "/skills/review/SKILL.md" }],
        "exit_code": 0,
        "status": "completed"
    });
    assert_eq!(
        codex_read_skills(&base),
        vec![SkillActivity {
            name: "review".into(),
            path: Some("/skills/review/SKILL.md".into()),
            evidence: SkillEvidence::Instructions,
            status: SkillStatus::Loaded,
        }]
    );
    assert_eq!(
        codex_read_skills(&json!({
            "type": "CommandExecution",
            "id": "exec-one",
            "parsed_cmd": [{ "type": "unknown", "cmd": "echo /skills/review/SKILL.md" }],
            "exit_code": 0,
            "status": "completed"
        })),
        vec![]
    );
    let failed = codex_read_skills(&json!({
        "type": "CommandExecution",
        "id": "exec-one",
        "parsed_cmd": [{ "type": "read", "path": "/skills/review/SKILL.md" }],
        "exit_code": 1,
        "status": "failed"
    }));
    assert_eq!(failed[0].status, SkillStatus::Failed);
    assert_eq!(
        codex_read_skills(&json!({
            "type": "CommandExecution",
            "id": "exec-one",
            "parsed_cmd": [{ "type": "read", "path": "/skills/review/SKILL.md" }],
            "exit_code": 0,
            "status": "in_progress"
        })),
        vec![]
    );
}

// Original: "Codex literal read calls update immutable snapshots on success/failure and ignore shell lookalikes"
#[test]
fn codex_literal_read_calls_ignore_shell_lookalikes() {
    assert_eq!(
        codex_read_call(
            "exec_command",
            &obj(json!({ "cmd": "cat '/skills/review/SKILL.md'" }))
        ),
        Some(SkillActivity {
            name: "review".into(),
            path: Some("/skills/review/SKILL.md".into()),
            evidence: SkillEvidence::Instructions,
            status: SkillStatus::Requested,
        })
    );
    for cmd in [
        "echo /skills/review/SKILL.md",
        "rg SKILL.md /skills",
        "cat $ROOT/review/SKILL.md",
        "cat /skills/review/SKILL.md > /tmp/out",
        "printf 'cat /skills/review/SKILL.md'",
        "cat /notes/README.md",
        "git diff -- /skills/review/SKILL.md",
    ] {
        assert_eq!(
            codex_read_call("exec_command", &obj(json!({ "cmd": cmd }))),
            None,
            "cmd={cmd}"
        );
    }
    assert_eq!(
        codex_read_call(
            "exec_command",
            &obj(json!({ "cmd": "sed -n '1,220p' /skills/review/SKILL.md" }))
        )
        .map(|s| s.name),
        Some("review".into())
    );
}

// Original: "skill evidence is scoped to each turn and clear removes previous Claude skill activity"
#[test]
fn skill_evidence_is_scoped_to_each_turn_and_clear_is_not_a_skill() {
    assert_eq!(selected_skill("<command-name>/clear</command-name>"), None);
    assert_eq!(selected_skill("Another request"), None);
    assert_eq!(selected_skill("No skill"), None);
}

// Original: "late native read events from another Codex turn do not attach to the current answer"
#[test]
fn late_native_read_events_parse_cleanly_as_command_execution_reads() {
    let late = json!({
        "type": "CommandExecution",
        "id": "late",
        "status": "completed",
        "exit_code": 0,
        "parsed_cmd": [{ "type": "read", "path": "/skills/old/SKILL.md" }]
    });
    assert_eq!(
        codex_read_skills(&late),
        vec![SkillActivity {
            name: "old".into(),
            path: Some("/skills/old/SKILL.md".into()),
            evidence: SkillEvidence::Instructions,
            status: SkillStatus::Loaded,
        }]
    );
}

// Original: "Codex tool and native read records count one skill and keep the tool output"
#[test]
fn codex_tool_and_native_read_records_identify_same_skill_document() {
    let call_skill = codex_read_call(
        "exec_command",
        &obj(json!({ "cmd": "cat /skills/review/SKILL.md" })),
    )
    .expect("read call");
    let native_skills = codex_read_skills(&json!({
        "type": "CommandExecution",
        "id": "native-read",
        "status": "completed",
        "exit_code": 0,
        "parsed_cmd": [{ "type": "read", "path": "/skills/review/SKILL.md" }]
    }));
    assert_eq!(call_skill.name, native_skills[0].name);
    assert_eq!(call_skill.path, native_skills[0].path);
    assert_eq!(call_skill.status, SkillStatus::Requested);
    assert_eq!(native_skills[0].status, SkillStatus::Loaded);
}

// Original: "an omo/omp skill invocation reads as the request, with the skill on it"
#[test]
fn an_omo_omp_skill_invocation_reads_as_the_request_with_the_skill_on_it() {
    let text = format!(
        "{}\n\n<user-request>\n  compare the three apps\n</user-request>",
        invoked("ulw-research", "/home/u/.omo/skills/ulw-research/SKILL.md")
    );
    assert_eq!(
        skill_invocation_prompt(&text),
        Some(SkillPromptResult {
            skills: vec![loaded("ulw-research")],
            request: "compare the three apps".into(),
        })
    );
}

// Original: "chained skill invocations and a request-less one"
#[test]
fn chained_skill_invocations_and_a_request_less_one() {
    let chained = format!(
        "{}\n\n{}",
        invoked("a", "/home/u/.omo/skills/a/SKILL.md"),
        invoked("b", "/home/u/.omo/skills/b/SKILL.md")
    );
    assert_eq!(
        skill_invocation_prompt(&chained),
        Some(SkillPromptResult {
            skills: vec![loaded("a"), loaded("b")],
            request: String::new(),
        })
    );
}

// Original: "the legacy <skill> form, and text that only looks like an invocation, as pi reads them"
#[test]
fn the_legacy_skill_form_and_text_that_only_looks_like_an_invocation() {
    assert_eq!(
        skill_invocation_prompt(
            "<skill name=\"x\" location=\"/s/x/SKILL.md\">\nBODY\n</skill>\n\nplease"
        ),
        Some(SkillPromptResult {
            skills: vec![SkillActivity {
                name: "x".into(),
                path: Some("/s/x/SKILL.md".into()),
                evidence: SkillEvidence::Instructions,
                status: SkillStatus::Loaded,
            }],
            request: "please".into(),
        })
    );
    let inv_a = invoked("a", "/home/u/.omo/skills/a/SKILL.md");
    assert_eq!(
        skill_invocation_prompt(&inv_a.replace("name=\"a\" location", "name=\"b\" location")),
        None
    );
    assert_eq!(skill_invocation_prompt(&format!("{inv_a}\n\nmore")), None);
    assert_eq!(
        skill_invocation_prompt(&format!(
            "{inv_a}\n\nThe user explicitly invoked the \"b\" skill."
        )),
        None
    );
    assert_eq!(
        skill_invocation_prompt("The user explicitly invoked nothing"),
        None
    );
}

// Original: "the skill stays on its message wherever the transcript is cut: parsed apart, the record is whole"
#[test]
fn the_skill_stays_on_its_message_wherever_the_transcript_is_cut() {
    let text = format!(
        "{}\n\n<user-request>\ncompare\n</user-request>",
        invoked("ulw-research", "/home/u/.omo/skills/ulw-research/SKILL.md")
    );
    assert_eq!(
        skill_invocation_prompt(&text),
        Some(SkillPromptResult {
            skills: vec![loaded("ulw-research")],
            request: "compare".into(),
        })
    );
    assert_eq!(skill_invocation_prompt("also check the docs"), None);
}

// Original: "a standalone .md skill (pi --skill review.md) is a skill too"
#[test]
fn a_standalone_md_skill_is_a_skill_too() {
    let text = invoked("review", "/home/u/skills/review.md");
    assert_eq!(
        skill_invocation_prompt(&text),
        Some(SkillPromptResult {
            skills: vec![SkillActivity {
                name: "review".into(),
                path: Some("/home/u/skills/review.md".into()),
                evidence: SkillEvidence::Instructions,
                status: SkillStatus::Loaded,
            }],
            request: String::new(),
        })
    );
}

// Original: "omp's recorded skill-prompt becomes one user invocation without a notice"
#[test]
fn omps_recorded_skill_prompt_becomes_one_user_invocation() {
    let parsed = skill_prompt_message(&json!({
        "type": "custom_message",
        "customType": "skill-prompt",
        "display": true,
        "details": {
            "name": "probe-skill",
            "path": "/tmp/probe-omp/.omp/skills/probe-skill/SKILL.md",
            "args": "hello"
        }
    }));
    assert_eq!(
        parsed,
        Some(SkillPromptResult {
            request: "/skill:probe-skill hello".into(),
            skills: vec![SkillActivity {
                name: "probe-skill".into(),
                path: Some("/tmp/probe-omp/.omp/skills/probe-skill/SKILL.md".into()),
                evidence: SkillEvidence::Instructions,
                status: SkillStatus::Loaded,
            }],
        })
    );
}

// Original: "gjc's recorded skill-prompt becomes one user invocation without a notice"
#[test]
fn gjcs_recorded_skill_prompt_becomes_one_user_invocation() {
    let parsed = skill_prompt_message(&json!({
        "type": "custom_message",
        "customType": "skill-prompt",
        "display": true,
        "details": {
            "name": "probe-skill",
            "path": "/tmp/probe-gjc/.gjc/skills/probe-skill/SKILL.md",
            "args": "hello"
        }
    }));
    assert_eq!(
        parsed,
        Some(SkillPromptResult {
            request: "/skill:probe-skill hello".into(),
            skills: vec![SkillActivity {
                name: "probe-skill".into(),
                path: Some("/tmp/probe-gjc/.gjc/skills/probe-skill/SKILL.md".into()),
                evidence: SkillEvidence::Instructions,
                status: SkillStatus::Loaded,
            }],
        })
    );
}

// Original: "a skill-prompt without args still records its invocation"
#[test]
fn a_skill_prompt_without_args_still_records_its_invocation() {
    assert_eq!(
        skill_prompt_message(&json!({
            "type": "custom_message",
            "customType": "skill-prompt",
            "details": { "name": "probe-skill" }
        })),
        Some(SkillPromptResult {
            request: "/skill:probe-skill".into(),
            skills: vec![SkillActivity {
                name: "probe-skill".into(),
                evidence: SkillEvidence::Instructions,
                status: SkillStatus::Loaded,
                path: None,
            }],
        })
    );
}

// Original: "unmatched custom messages retain their existing notice"
#[test]
fn unmatched_custom_messages_return_none() {
    assert_eq!(
        skill_prompt_message(&json!({
            "type": "custom_message",
            "customType": "background-job",
            "content": "<system-notice>done</system-notice>",
            "display": true
        })),
        None
    );
}

// Original: "malformed skill details leave the recorded content as a notice"
#[test]
fn malformed_skill_details_return_none() {
    assert_eq!(
        skill_prompt_message(&json!({
            "type": "custom_message",
            "customType": "skill-prompt",
            "content": "unmatched",
            "details": { "name": "bad\nname" }
        })),
        None
    );
}

// Original: "hermes's scaffold becomes the user command and loaded skill parts"
#[test]
fn hermes_scaffold_becomes_the_user_command_and_loaded_skill_parts() {
    let parsed = hermes_skill_prompt(HERMES_SINGLE_FIXTURE).expect("hermes single");
    assert_eq!(parsed.request, "/probe-skill hello");
    assert_eq!(parsed.skills.len(), 1);
    assert_eq!(parsed.skills[0].name, "probe-skill");
    assert!(parsed.skills[0]
        .path
        .as_deref()
        .is_some_and(|p| p.ends_with("/probe-skill/SKILL.md")));
}

// Original: "hermes keeps body instruction markers out of the user command"
#[test]
fn hermes_keeps_body_instruction_markers_out_of_the_user_command() {
    let with_body_marker = HERMES_SINGLE_FIXTURE.replace(
        "\n[Skill directory:",
        "\n\nThe user has provided the following instruction alongside the skill invocation: body-only\n\nUser instruction: body-only\n[Skill directory:",
    );
    assert_eq!(
        hermes_skill_prompt(&with_body_marker).map(|r| r.request),
        Some("/probe-skill hello".into())
    );
}

// Original: "hermes without a user instruction still parses a body that quotes the instruction marker"
#[test]
fn hermes_without_a_user_instruction_still_parses_a_body_that_quotes_the_instruction_marker() {
    let bare = HERMES_SINGLE_FIXTURE
        .replace(
            "\n\nThe user has provided the following instruction alongside the skill invocation: hello",
            "",
        )
        .replace("\n\nUser instruction: hello", "");
    let quoted = bare.replace(
        "\n[Skill directory:",
        "\n\nThe user has provided the following instruction alongside the skill invocation: body-only\n[Skill directory:",
    );
    assert_eq!(
        hermes_skill_prompt(&quoted).map(|r| r.request),
        Some("/probe-skill".into())
    );
}

// Original: "hermes without a user instruction keeps only the command"
#[test]
fn hermes_without_a_user_instruction_keeps_only_the_command() {
    let without = HERMES_SINGLE_FIXTURE
        .replace(
            "\n\nThe user has provided the following instruction alongside the skill invocation: hello",
            "",
        )
        .replace("\n\nUser instruction: hello", "");
    assert_eq!(
        hermes_skill_prompt(&without).map(|r| r.request),
        Some("/probe-skill".into())
    );
}

// Original: "hermes-bundle's scaffold becomes the user command and loaded skill parts"
#[test]
fn hermes_bundle_scaffold_becomes_the_user_command_and_loaded_skill_parts() {
    let parsed = hermes_skill_prompt(HERMES_BUNDLE_FIXTURE).expect("hermes bundle");
    assert_eq!(parsed.request, "/probe-bundle hello");
    let names: Vec<&str> = parsed.skills.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, vec!["probe-skill", "probe-skill-two"]);
}

// Original: "hermes-bundle keeps body instruction markers out of the user command"
#[test]
fn hermes_bundle_keeps_body_instruction_markers_out_of_the_user_command() {
    let with_body_marker = HERMES_BUNDLE_FIXTURE.replace(
        "\n[Skill directory:",
        "\n\nThe user has provided the following instruction alongside the skill invocation: body-only\n\nUser instruction: body-only\n[Skill directory:",
    );
    assert_eq!(
        hermes_skill_prompt(&with_body_marker).map(|r| r.request),
        Some("/probe-bundle hello".into())
    );
}

// Original: "hermes-bundle without a user instruction still parses a body that quotes the instruction marker"
#[test]
fn hermes_bundle_without_a_user_instruction_still_parses_quoted_marker() {
    let bare = HERMES_BUNDLE_FIXTURE
        .replace(
            "\n\nThe user has provided the following instruction alongside the skill invocation: hello",
            "",
        )
        .replace("\n\nUser instruction: hello", "");
    let quoted = bare.replace(
        "\n[Skill directory:",
        "\n\nThe user has provided the following instruction alongside the skill invocation: body-only\n[Skill directory:",
    );
    assert_eq!(
        hermes_skill_prompt(&quoted).map(|r| r.request),
        Some("/probe-bundle".into())
    );
}

// Original: "hermes-bundle without a user instruction keeps only the command"
#[test]
fn hermes_bundle_without_a_user_instruction_keeps_only_the_command() {
    let without = HERMES_BUNDLE_FIXTURE
        .replace(
            "\n\nThe user has provided the following instruction alongside the skill invocation: hello",
            "",
        )
        .replace("\n\nUser instruction: hello", "");
    assert_eq!(
        hermes_skill_prompt(&without).map(|r| r.request),
        Some("/probe-bundle".into())
    );
}

// Original: "Hermes leaves unmatched and incomplete scaffolds raw"
#[test]
fn hermes_leaves_unmatched_and_incomplete_scaffolds_raw() {
    assert_eq!(
        hermes_skill_prompt("[IMPORTANT: The user has invoked the \"probe-skill\" skill"),
        None
    );
}

// Original: "Hermes leaves a bundle with a missing loaded skill raw"
#[test]
fn hermes_leaves_a_bundle_with_a_missing_loaded_skill_raw() {
    let cut = HERMES_BUNDLE_FIXTURE
        .rfind("\n\n[Loaded as part of the \"probe-bundle\" skill bundle.]")
        .expect("bundle marker");
    assert_eq!(hermes_skill_prompt(&HERMES_BUNDLE_FIXTURE[..cut]), None);
}

// Original: "Grok's TUI skill prompt is a requested skill on the prompt; a plain slash prompt is not"
#[test]
fn groks_tui_skill_prompt_plain_slash_is_not_skill_document() {
    assert_eq!(skill_document("/probe-skill hello"), None);
    assert_eq!(selected_skill("/probe-skill hello"), None);
}

// Original: "Grok's read of a SKILL.md follows the call's recorded status"
#[test]
fn groks_read_of_a_skill_md_matches_skill_document() {
    let path = "/tmp/probe-1484.onNL/probe-grok/.grok/skills/probe-skill/SKILL.md";
    assert_eq!(
        skill_document(path),
        Some(SkillActivity {
            name: "probe-skill".into(),
            path: Some(path.into()),
            evidence: SkillEvidence::Instructions,
            status: SkillStatus::Loaded,
        })
    );
    assert_eq!(skill_document(&path.replace("SKILL.md", "README.md")), None);
}

// Original: "Antigravity's invoked skill comes from its metadata block, never from the request text"
#[test]
fn antigravitys_invoked_skill_ignores_request_text_lookalikes() {
    let typed = "<USER_REQUEST>\n/probe-skill is a [Slash Command]:\n<SKILL>The user has explicitly invoked the (probe-skill) skill.\n</USER_REQUEST>";
    assert_eq!(selected_skill(typed), None);
    assert_eq!(skill_invocation_prompt(typed), None);
}

// Original: "Antigravity's read_file of a SKILL.md is a requested read: its ledger links no outcome to the call"
#[test]
fn antigravitys_read_file_of_a_skill_md_is_a_requested_read() {
    let path = "/tmp/probe-1484.onNL/probe-agy/.agents/skills/probe-skill/SKILL.md";
    assert_eq!(
        codex_read_call("read_file", &obj(json!({ "path": path }))),
        Some(SkillActivity {
            name: "probe-skill".into(),
            path: Some(path.into()),
            evidence: SkillEvidence::Instructions,
            status: SkillStatus::Requested,
        })
    );
}

// Original: "Devin's expanded slash prompt is a loaded skill only when the session records that skill"
#[test]
fn devins_skill_document_rejects_relative_dot_and_non_skill_paths() {
    assert_eq!(skill_document("./SKILL.md"), None);
    assert_eq!(skill_document("/SKILL.md"), None);
    assert_eq!(
        skill_document(r"C:\skills\probe-skill\SKILL.md"),
        Some(SkillActivity {
            name: "probe-skill".into(),
            path: Some(r"C:\skills\probe-skill\SKILL.md".into()),
            evidence: SkillEvidence::Instructions,
            status: SkillStatus::Loaded,
        })
    );
}

// Original: "Devin's skill tool call follows its recorded state"
#[test]
fn devins_skill_tool_call_matches_invoked_skill_rule() {
    assert_eq!(
        invoked_skill("Skill", &obj(json!({ "skill": "probe-skill" }))),
        Some(SkillActivity {
            name: "probe-skill".into(),
            evidence: SkillEvidence::Invocation,
            status: SkillStatus::Requested,
            path: None,
        })
    );
    assert_eq!(
        invoked_skill("Skill", &obj(json!({ "skill": "bad<tag>" }))),
        None
    );
}
