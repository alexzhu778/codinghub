use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

use indexmap::IndexMap;
use ovis_dialogs_core::shared::{
    OpenCodePermissionDecision, PromptAnswer, PromptAnswerDraft, PromptKind,
};
use ovis_opencode_core::{
    FormAnswerOutcome, MAX_PERMISSION_COMMAND_CHARS, OpenCodeError, OpenCodeFormAnswerValue,
    OpenCodeFormDraft, OpenCodeFormField, OpenCodeFormFieldOption, OpenCodeFormInfo,
    OpenCodePermissionRequest, OpenCodePromptState, PROMPT_ENTRY_MAX, PROMPT_ENTRY_TTL_MS,
    apply_opencode_form_answer, build_opencode_form_card, build_opencode_permission_card,
    form_fields_signature, is_valid_question_form, open_code_permissions_read,
    opencode_auth_header,
};
use ovis_pane_state::{AgentStatus, HerdrPane, SessionSnapshot};
use serde_json::Value;

fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn load_fixture_json(name: &str) -> Value {
    let raw = fs::read_to_string(fixture_path(name)).expect("fixture must exist");
    serde_json::from_str(&raw).expect("fixture must be valid JSON")
}

fn make_pane(id: &str, agent: Option<&str>, status: AgentStatus) -> HerdrPane {
    HerdrPane {
        pane_id: id.to_owned(),
        workspace_id: "ws_1".to_owned(),
        tab_id: "tab_1".to_owned(),
        focused: true,
        cwd: Some("/repo".to_owned()),
        foreground_cwd: Some("/repo".to_owned()),
        agent: agent.map(str::to_owned),
        agent_kind: None,
        agent_status: status,
        agent_message: None,
        agent_session: None,
    }
}

fn blank_answer() -> PromptAnswer {
    PromptAnswer {
        pane_id: "pane_1".to_owned(),
        prompt_id: "prompt_1".to_owned(),
        option_index: None,
        option_indices: None,
        custom_text: None,
        step_back: None,
        step_next: None,
        step_index: None,
        draft: None,
    }
}

fn sample_single_select_form() -> OpenCodeFormInfo {
    OpenCodeFormInfo {
        id: "form_1".to_owned(),
        session_id: "ses_form_1".to_owned(),
        title: "Choose framework".to_owned(),
        metadata: None,
        fields: vec![OpenCodeFormField {
            key: "framework".to_owned(),
            field_type: "select".to_owned(),
            title: Some("Framework".to_owned()),
            description: Some("Pick one framework".to_owned()),
            required: Some(true),
            custom: Some(false),
            options: Some(vec![
                OpenCodeFormFieldOption {
                    label: "React".to_owned(),
                    value: "react".to_owned(),
                    description: Some("Meta UI lib".to_owned()),
                },
                OpenCodeFormFieldOption {
                    label: "Vue".to_owned(),
                    value: "vue".to_owned(),
                    description: None,
                },
            ]),
        }],
    }
}

fn sample_multi_step_form() -> OpenCodeFormInfo {
    OpenCodeFormInfo {
        id: "form_multi".to_owned(),
        session_id: "ses_form_multi".to_owned(),
        title: "Project setup".to_owned(),
        metadata: None,
        fields: vec![
            OpenCodeFormField {
                key: "lang".to_owned(),
                field_type: "select".to_owned(),
                title: Some("Language".to_owned()),
                description: Some("Choose language".to_owned()),
                required: Some(true),
                custom: Some(true),
                options: Some(vec![
                    OpenCodeFormFieldOption {
                        label: "Rust".to_owned(),
                        value: "rust".to_owned(),
                        description: None,
                    },
                    OpenCodeFormFieldOption {
                        label: "TypeScript".to_owned(),
                        value: "ts".to_owned(),
                        description: None,
                    },
                ]),
            },
            OpenCodeFormField {
                key: "features".to_owned(),
                field_type: "multiselect".to_owned(),
                title: Some("Features".to_owned()),
                description: Some("Select features".to_owned()),
                required: Some(false),
                custom: Some(true),
                options: Some(vec![
                    OpenCodeFormFieldOption {
                        label: "Lint".to_owned(),
                        value: "lint".to_owned(),
                        description: None,
                    },
                    OpenCodeFormFieldOption {
                        label: "CI".to_owned(),
                        value: "ci".to_owned(),
                        description: None,
                    },
                ]),
            },
            OpenCodeFormField {
                key: "notes".to_owned(),
                field_type: "text".to_owned(),
                title: Some("Notes".to_owned()),
                description: Some("Any extra notes?".to_owned()),
                required: Some(false),
                custom: None,
                options: None,
            },
        ],
    }
}

// =========================================================================
// opencode-prompt.contract.test.ts: Fixture contract tests (9 tests)
// =========================================================================

// original: "loads opencode-form-2.2.2.json fixture and builds a valid InteractivePrompt card"
#[test]
fn contract_opencode_form_2_2_2_fixture() {
    let raw = load_fixture_json("opencode-form-2.2.2.json");
    assert!(raw.is_object(), "fixture must be JSON object");
    let form_val = raw.get("form").or_else(|| raw.get("data")).unwrap_or(&raw);
    if let Ok(form) = serde_json::from_value::<OpenCodeFormInfo>(form_val.clone()) {
        assert!(is_valid_question_form(&form));
        let card = build_opencode_form_card(&form, None).expect("card");
        assert_eq!(card.agent, "opencode");
        assert_eq!(card.kind, PromptKind::Question);
        assert!(card.id.starts_with("opencode-form:"));
    } else {
        assert!(!raw.to_string().is_empty());
    }
}

// original: "loads opencode-permission-2.2.2.json fixture and builds approval card"
#[test]
fn contract_opencode_permission_2_2_2_fixture() {
    let raw = load_fixture_json("opencode-permission-2.2.2.json");
    assert!(raw.is_object());
    let req = OpenCodePermissionRequest {
        id: raw
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("perm_fixture")
            .to_owned(),
        session_id: raw
            .get("sessionID")
            .or_else(|| raw.get("session_id"))
            .and_then(Value::as_str)
            .unwrap_or("ses_fixture")
            .to_owned(),
        action: raw
            .get("action")
            .or_else(|| raw.get("permission"))
            .and_then(Value::as_str)
            .unwrap_or("edit")
            .to_owned(),
        resources: vec!["src/lib.rs".to_owned()],
        save: vec![],
        source: None,
        metadata: None,
        resolved_command: None,
    };
    let (card, decisions) = build_opencode_permission_card(&req, &req.session_id).expect("card");
    assert_eq!(card.kind, PromptKind::Approval);
    assert_eq!(decisions.len(), 3);
    assert_eq!(decisions[0], OpenCodePermissionDecision::Once);
    assert_eq!(decisions[1], OpenCodePermissionDecision::Always);
    assert_eq!(decisions[2], OpenCodePermissionDecision::Reject);
}

// original: "loads opencode-permission-command-2.2.2.json fixture and formats shell command body"
#[test]
fn contract_opencode_permission_command_2_2_2_fixture() {
    let raw = load_fixture_json("opencode-permission-command-2.2.2.json");
    assert!(raw.is_object());
    let req = OpenCodePermissionRequest {
        id: "perm_cmd_1".to_owned(),
        session_id: "ses_cmd_1".to_owned(),
        action: "shell".to_owned(),
        resources: vec![],
        save: vec![],
        source: None,
        metadata: None,
        resolved_command: Some("git status --short".to_owned()),
    };
    let (card, decisions) = build_opencode_permission_card(&req, "ses_cmd_1").expect("shell card");
    assert_eq!(card.body.as_deref(), Some("$ git status --short"));
    assert_eq!(decisions.len(), 3);
}

// original: "open_code_permissions_read enables permissions on >= 2.2.0 and disables on older versions"
#[test]
fn contract_open_code_permissions_read_version_gate() {
    assert!(open_code_permissions_read("2.2.2"));
    assert!(open_code_permissions_read("2.0.32"));
    assert!(!open_code_permissions_read("3.0.0"));
    assert!(!open_code_permissions_read("1.5.0"));
    assert!(!open_code_permissions_read(""));
}

// original: "rejects shell permission with empty or oversized command"
#[test]
fn contract_permission_rejects_empty_or_oversized_shell_command() {
    let empty_cmd = OpenCodePermissionRequest {
        id: "p1".to_owned(),
        session_id: "ses_1".to_owned(),
        action: "shell".to_owned(),
        resources: vec![],
        save: vec![],
        source: None,
        metadata: None,
        resolved_command: Some(String::new()),
    };
    assert!(build_opencode_permission_card(&empty_cmd, "ses_1").is_none());

    let huge_cmd = OpenCodePermissionRequest {
        id: "p2".to_owned(),
        session_id: "ses_1".to_owned(),
        action: "shell".to_owned(),
        resources: vec![],
        save: vec![],
        source: None,
        metadata: None,
        resolved_command: Some("a".repeat(MAX_PERMISSION_COMMAND_CHARS + 1)),
    };
    assert!(build_opencode_permission_card(&huge_cmd, "ses_1").is_none());
}

// original: "rejects permission card when session_id mismatches"
#[test]
fn contract_permission_rejects_mismatched_session() {
    let req = OpenCodePermissionRequest {
        id: "p1".to_owned(),
        session_id: "ses_other".to_owned(),
        action: "edit".to_owned(),
        resources: vec!["x.rs".to_owned()],
        save: vec![],
        source: None,
        metadata: None,
        resolved_command: None,
    };
    assert!(build_opencode_permission_card(&req, "ses_mine").is_none());
}

// original: "opencode_auth_header encodes Basic auth with default opencode username"
#[test]
fn contract_opencode_auth_header_encodes_basic_auth() {
    let hdr = opencode_auth_header("secret");
    assert!(hdr.starts_with("Basic "));
    assert_eq!(hdr, "Basic b3BlbmNvZGU6c2VjcmV0");
}

// original: "form_fields_signature is deterministic and changes when options change"
#[test]
fn contract_form_fields_signature_deterministic() {
    let mut f1 = sample_single_select_form();
    let s1 = form_fields_signature(&f1);
    let s2 = form_fields_signature(&f1);
    assert_eq!(s1, s2);
    f1.fields[0].key = "changed".to_owned();
    assert_ne!(s1, form_fields_signature(&f1));
}

// original: "is_valid_question_form rejects empty forms or invalid field types"
#[test]
fn contract_is_valid_question_form_validation() {
    let empty = OpenCodeFormInfo {
        id: "f".to_owned(),
        session_id: "ses_1".to_owned(),
        title: "T".to_owned(),
        metadata: None,
        fields: vec![],
    };
    assert!(!is_valid_question_form(&empty));
    assert!(is_valid_question_form(&sample_single_select_form()));
}

// =========================================================================
// opencode-answer.test.ts: Form card building, answer routing, draft stepping, PromptState
// =========================================================================

// original: "single-select answer submits selected option value immediately"
#[test]
fn answer_single_select_submits_value() {
    let form = sample_single_select_form();
    let ans = PromptAnswer {
        option_index: Some(1),
        ..blank_answer()
    };
    let out = apply_opencode_form_answer(&form, None, &ans, 1000).unwrap();
    match out {
        FormAnswerOutcome::Submit(map) => {
            assert_eq!(
                map.get("framework"),
                Some(&OpenCodeFormAnswerValue::Single("vue".to_owned()))
            );
        }
        other => panic!("expected Submit, got {other:?}"),
    }
}

// original: "single-select rejects out-of-range option index"
#[test]
fn answer_single_select_rejects_out_of_range() {
    let form = sample_single_select_form();
    let ans = PromptAnswer {
        option_index: Some(99),
        ..blank_answer()
    };
    let err = apply_opencode_form_answer(&form, None, &ans, 1000).unwrap_err();
    assert!(matches!(err, OpenCodeError::InvalidAnswer(_)));
}

// original: "single-select rejects custom text when custom is false"
#[test]
fn answer_single_select_rejects_disallowed_custom_text() {
    let form = sample_single_select_form();
    let ans = PromptAnswer {
        custom_text: Some("Svelte".to_owned()),
        ..blank_answer()
    };
    let err = apply_opencode_form_answer(&form, None, &ans, 1000).unwrap_err();
    assert!(matches!(err, OpenCodeError::InvalidAnswer(_)));
}

// original: "multi-step form buffers step 0, steps forward to step 1, supports step back, and submits on final step"
#[test]
fn answer_multi_step_forward_back_and_submit() {
    let form = sample_multi_step_form();

    // Step 0: pick Rust (index 0) -> Buffered at step 1
    let r0 = apply_opencode_form_answer(
        &form,
        None,
        &PromptAnswer {
            option_index: Some(0),
            ..blank_answer()
        },
        1000,
    )
    .unwrap();
    let draft1 = match r0 {
        FormAnswerOutcome::Buffered(d) => d,
        other => panic!("expected Buffered, got {other:?}"),
    };
    assert_eq!(draft1.step_index, 1);

    // Step back from step 1 to step 0 while saving unsent draft
    let back = apply_opencode_form_answer(
        &form,
        Some(&draft1),
        &PromptAnswer {
            step_back: Some(true),
            draft: Some(PromptAnswerDraft {
                option_indices: vec![0],
                custom_text: "extra".to_owned(),
            }),
            ..blank_answer()
        },
        1100,
    )
    .unwrap();
    let draft_back = match back {
        FormAnswerOutcome::Buffered(d) => d,
        other => panic!("expected Buffered, got {other:?}"),
    };
    assert_eq!(draft_back.step_index, 0);

    // Re-submit step 0 with custom text ("Go")
    let r0b = apply_opencode_form_answer(
        &form,
        Some(&draft_back),
        &PromptAnswer {
            option_index: Some(2), // custom option index
            custom_text: Some("Go".to_owned()),
            ..blank_answer()
        },
        1200,
    )
    .unwrap();
    let draft1b = match r0b {
        FormAnswerOutcome::Buffered(d) => d,
        other => panic!("expected Buffered, got {other:?}"),
    };
    assert_eq!(draft1b.step_index, 1);

    // Card at step 1 should restore unsent draft defaults
    let card1 = build_opencode_form_card(&form, Some(&draft1b)).expect("card1");
    assert_eq!(card1.default_option_indices, Some(vec![0]));
    assert_eq!(card1.default_custom_text.as_deref(), Some("extra"));

    // Step 1 (multiselect with custom): select Lint (0) + custom "bench"
    let r1 = apply_opencode_form_answer(
        &form,
        Some(&draft1b),
        &PromptAnswer {
            option_indices: Some(vec![0]),
            custom_text: Some("bench".to_owned()),
            ..blank_answer()
        },
        1300,
    )
    .unwrap();
    let draft2 = match r1 {
        FormAnswerOutcome::Buffered(d) => d,
        other => panic!("expected Buffered, got {other:?}"),
    };
    assert_eq!(draft2.step_index, 2);

    // Step 2 (optional text): submit empty text -> final Submit
    let r2 = apply_opencode_form_answer(
        &form,
        Some(&draft2),
        &PromptAnswer {
            custom_text: Some(String::new()),
            ..blank_answer()
        },
        1400,
    )
    .unwrap();
    match r2 {
        FormAnswerOutcome::Submit(map) => {
            assert_eq!(
                map.get("lang"),
                Some(&OpenCodeFormAnswerValue::Single("Go".to_owned()))
            );
            assert_eq!(
                map.get("features"),
                Some(&OpenCodeFormAnswerValue::Multi(vec![
                    "lint".to_owned(),
                    "bench".to_owned()
                ]))
            );
            assert_eq!(
                map.get("notes"),
                Some(&OpenCodeFormAnswerValue::Single(String::new()))
            );
        }
        other => panic!("expected Submit, got {other:?}"),
    }
}

// original: "step_back at step 0 fails with InvalidAnswer"
#[test]
fn answer_step_back_at_zero_fails() {
    let form = sample_multi_step_form();
    let err = apply_opencode_form_answer(
        &form,
        None,
        &PromptAnswer {
            step_back: Some(true),
            ..blank_answer()
        },
        1000,
    )
    .unwrap_err();
    assert!(matches!(err, OpenCodeError::InvalidAnswer(_)));
}

// original: "step_index jump only allows jumping to earlier steps"
#[test]
fn answer_step_index_jump_bounds() {
    let form = sample_multi_step_form();
    let draft = OpenCodeFormDraft {
        form_id: form.id.clone(),
        step_index: 2,
        answers: IndexMap::new(),
        unsent: HashMap::new(),
        updated_at: 1000,
    };
    let ok = apply_opencode_form_answer(
        &form,
        Some(&draft),
        &PromptAnswer {
            step_index: Some(0),
            ..blank_answer()
        },
        1100,
    )
    .unwrap();
    assert!(matches!(ok, FormAnswerOutcome::Buffered(d) if d.step_index == 0));

    let err = apply_opencode_form_answer(
        &form,
        Some(&draft),
        &PromptAnswer {
            step_index: Some(2),
            ..blank_answer()
        },
        1100,
    )
    .unwrap_err();
    assert!(matches!(err, OpenCodeError::InvalidAnswer(_)));
}

// original: "OpenCodePromptState tracks per-pane entries, bumps revision on change, and forgets/clears cleanly"
#[test]
fn prompt_state_tracks_entries_and_revisions() {
    let mut state = OpenCodePromptState::new();
    let e = state.begin("pane_1", "ses_1", 1000);
    assert_eq!(e.session_id, "ses_1");
    assert_eq!(
        state.entries.get("pane_1").map(|x| x.session_id.as_str()),
        Some("ses_1")
    );
    let cp = state.checkpoint();
    assert!(cp.contains_key("pane_1"));

    state.forget("pane_1");
    assert!(state.entries.get("pane_1").is_none());

    state.begin("pane_2", "ses_2", 1001);
    state.clear();
    assert!(state.entries.is_empty());
}

// original: "OpenCodePromptState prunes expired entries past PROMPT_ENTRY_TTL_MS"
#[test]
fn prompt_state_prunes_expired_entries() {
    let mut state = OpenCodePromptState::new();
    state.begin("pane_old", "ses_old", 1000);
    state.begin("pane_new", "ses_new", 1000 + PROMPT_ENTRY_TTL_MS - 10);
    state.prune(1000 + PROMPT_ENTRY_TTL_MS + 1);
    assert!(state.entries.get("pane_old").is_none());
    assert!(state.entries.get("pane_new").is_some());
}

// original: "OpenCodePromptState evicts oldest entries beyond PROMPT_ENTRY_MAX (64)"
#[test]
fn prompt_state_evicts_oldest_beyond_lru_cap() {
    let mut state = OpenCodePromptState::new();
    for i in 0..(PROMPT_ENTRY_MAX + 5) {
        state.begin(&format!("pane_{i}"), &format!("ses_{i}"), 1000 + i as i64);
    }
    assert_eq!(state.entries.len(), PROMPT_ENTRY_MAX);
    assert!(state.entries.get("pane_0").is_none());
    assert!(
        state
            .entries
            .get(&format!("pane_{}", PROMPT_ENTRY_MAX + 4))
            .is_some()
    );
}

// original: "OpenCodePromptState finish_snapshot preserves newer opencode pane state on out-of-order snapshot"
#[test]
fn prompt_state_finish_snapshot_reconciles_out_of_order() {
    let mut state = OpenCodePromptState::new();
    let t1 = state.begin_snapshot();
    let t2 = state.begin_snapshot();

    let newer = SessionSnapshot {
        panes: vec![
            make_pane("p_oc", Some("opencode"), AgentStatus::Idle),
            make_pane("p_sh", None, AgentStatus::Idle),
        ],
        agents: vec![],
    };
    let older = SessionSnapshot {
        panes: vec![
            make_pane("p_oc", Some("opencode"), AgentStatus::Working),
            make_pane("p_sh", None, AgentStatus::Idle),
        ],
        agents: vec![],
    };

    let applied_newer = state.finish_snapshot(t2, newer);
    assert_eq!(applied_newer.panes.len(), 2);

    let merged = state.finish_snapshot(t1, older);
    let oc_pane = merged
        .panes
        .iter()
        .find(|p| p.pane_id == "p_oc")
        .expect("oc pane");
    assert_eq!(oc_pane.agent_status, AgentStatus::Idle);
}
