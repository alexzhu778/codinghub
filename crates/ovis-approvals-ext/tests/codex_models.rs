//! Thorough boundary unit tests for `src/codex_models.rs` (8 tests).

use ovis_approvals_ext::codex_models::{CodexModel, CodexModelPage, model_page};
use ovis_approvals_ext::types::PaneModelEffort;
use serde_json::json;

#[test]
fn model_page_parses_visible_models_efforts_and_default_effort() {
    let payload = json!({
        "data": [
            {
                "model": "gpt-5-codex",
                "displayName": "GPT-5 Codex",
                "defaultReasoningEffort": "medium",
                "supportedReasoningEfforts": [
                    { "reasoningEffort": "low" },
                    { "reasoningEffort": "medium" },
                    { "reasoningEffort": "high" }
                ]
            }
        ],
        "nextCursor": "cursor-2"
    });
    assert_eq!(
        model_page(&payload),
        Some(CodexModelPage {
            models: vec![CodexModel {
                id: "gpt-5-codex".to_owned(),
                label: "GPT-5 Codex".to_owned(),
                efforts: vec![
                    PaneModelEffort {
                        id: "low".to_owned(),
                        label: "low".to_owned(),
                        default: None,
                    },
                    PaneModelEffort {
                        id: "medium".to_owned(),
                        label: "medium".to_owned(),
                        default: Some(true),
                    },
                    PaneModelEffort {
                        id: "high".to_owned(),
                        label: "high".to_owned(),
                        default: None,
                    },
                ],
            }],
            next: Some("cursor-2".to_owned()),
        })
    );
}

#[test]
fn model_page_rejects_non_object_or_non_array_data() {
    assert_eq!(model_page(&json!(null)), None);
    assert_eq!(model_page(&json!([])), None);
    assert_eq!(model_page(&json!({})), None);
    assert_eq!(model_page(&json!({ "data": null })), None);
    assert_eq!(model_page(&json!({ "data": "not-an-array" })), None);
    assert_eq!(model_page(&json!({ "data": {} })), None);
}

#[test]
fn model_page_filters_only_strict_boolean_hidden_true() {
    let payload = json!({
        "data": [
            { "model": "hidden-bool", "hidden": true },
            { "model": "hidden-str", "hidden": "true" },
            { "model": "hidden-num", "hidden": 1 },
            { "model": "hidden-false", "hidden": false }
        ]
    });
    let page = model_page(&payload).expect("valid page");
    let ids: Vec<&str> = page.models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, vec!["hidden-str", "hidden-num", "hidden-false"]);
}

#[test]
fn model_page_falls_back_from_model_to_id_and_skips_blank_entries() {
    let payload = json!({
        "data": [
            null,
            "not-an-object",
            { "model": "   ", "id": "fallback-id" },
            { "model": "   ", "id": "\t\n" },
            { "id": "only-id" },
            { "model": "primary", "id": "ignored-id" }
        ]
    });
    let page = model_page(&payload).expect("valid page");
    let ids: Vec<&str> = page.models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, vec!["fallback-id", "only-id", "primary"]);
}

#[test]
fn model_page_falls_back_display_name_to_id_and_preserves_untrimmed_strings() {
    let payload = json!({
        "data": [
            { "model": " m1 ", "displayName": "   " },
            { "model": "m2", "displayName": " Pretty M2 " }
        ]
    });
    let page = model_page(&payload).expect("valid page");
    assert_eq!(page.models[0].id, " m1 ");
    assert_eq!(page.models[0].label, " m1 ");
    assert_eq!(page.models[1].label, " Pretty M2 ");
}

#[test]
fn model_page_respects_js_whitespace_excluding_u0085_nel() {
    // U+0085 (NEL) is NOT JS whitespace, so "\u{0085}" must be accepted as non-blank!
    // U+00A0 (NBSP) and U+FEFF (BOM) ARE JS whitespace, so they must be rejected as blank.
    let payload = json!({
        "data": [
            { "model": "\u{0085}", "displayName": "\u{00A0}\u{FEFF}" },
            { "model": "\u{00A0}\u{FEFF}", "id": "valid" }
        ],
        "nextCursor": "\u{0085}"
    });
    let page = model_page(&payload).expect("valid page");
    assert_eq!(page.models.len(), 2);
    assert_eq!(page.models[0].id, "\u{0085}");
    assert_eq!(page.models[0].label, "\u{0085}");
    assert_eq!(page.models[1].id, "valid");
    assert_eq!(page.next.as_deref(), Some("\u{0085}"));
}

#[test]
fn model_page_handles_malformed_or_missing_supported_efforts() {
    let payload = json!({
        "data": [
            {
                "model": "m1",
                "supportedReasoningEfforts": [
                    null,
                    "low",
                    { "reasoningEffort": "  " },
                    { "reasoningEffort": 5 },
                    { "reasoningEffort": "high" }
                ],
                "defaultReasoningEffort": "high"
            },
            {
                "model": "m2",
                "supportedReasoningEfforts": "not-an-array"
            }
        ]
    });
    let page = model_page(&payload).expect("valid page");
    assert_eq!(
        page.models[0].efforts,
        vec![PaneModelEffort {
            id: "high".to_owned(),
            label: "high".to_owned(),
            default: Some(true),
        }]
    );
    assert!(page.models[1].efforts.is_empty());
}

#[test]
fn model_page_normalizes_blank_or_non_string_next_cursor_to_none() {
    for cursor in [
        json!(null),
        json!(""),
        json!(" \t\r\n"),
        json!(123),
        json!({}),
    ] {
        let page = model_page(&json!({ "data": [], "nextCursor": cursor })).expect("valid page");
        assert_eq!(page.next, None, "cursor={cursor}");
    }
    let page = model_page(&json!({ "data": [] })).expect("valid page");
    assert_eq!(page.next, None);
    assert!(page.models.is_empty());
}
