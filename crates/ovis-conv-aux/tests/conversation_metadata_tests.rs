use std::fs;
use std::path::Path;

use ovis_conv_aux::conversation_metadata::{
    MetadataFold, PiAgentDir, parse_conversation_metadata, parse_conversation_metadata_with_cache,
};
use ovis_conversation_and_ledgers::protocol::{ConversationMetadata, PaneContext};
use ovis_pi_codex_readers::pi_models::PiModelsCache;
use serde_json::{Value, json};
use tempfile::TempDir;

fn jsonl(entries: &[Value]) -> String {
    entries
        .iter()
        .map(|e| serde_json::to_string(e).expect("serialize"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn empty_meta() -> ConversationMetadata {
    ConversationMetadata {
        model: None,
        reasoning_effort: None,
        context: None,
        provider: None,
        permission_mode: None,
    }
}

#[test]
fn codex_latest_turn_context_and_collaboration_mode() {
    let text = jsonl(&[
        json!({"type": "session_meta", "payload": {"model": "initial", "reasoning_effort": "low"}}),
        json!({"type": "turn_context", "payload": {"model": "current", "effort": "xhigh"}}),
        json!({"type": "response_item", "payload": {"type": "message", "role": "user", "model": "user text is not metadata"}}),
    ]);
    let got =
        parse_conversation_metadata(&text, "codex-transcript", None, PiAgentDir::Disabled, None);
    assert_eq!(got.model.as_deref(), Some("current"));
    assert_eq!(got.reasoning_effort.as_deref(), Some("xhigh"));

    let ctx = json!({"collaboration_mode": {"settings": {"model": "collaboration-model", "reasoning_effort": "high"}}});
    let r1 = parse_conversation_metadata(
        &jsonl(&[json!({"type": "turn_context", "payload": ctx})]),
        "codex-transcript",
        None,
        PiAgentDir::Disabled,
        None,
    );
    assert_eq!(r1.model.as_deref(), Some("collaboration-model"));
    assert_eq!(r1.reasoning_effort.as_deref(), Some("high"));

    let mut ctx_none = ctx.clone();
    ctx_none["effort"] = json!("none");
    let r2 = parse_conversation_metadata(
        &jsonl(&[json!({"type": "turn_context", "payload": ctx_none})]),
        "codex-transcript",
        None,
        PiAgentDir::Disabled,
        None,
    );
    assert_eq!(r2.reasoning_effort.as_deref(), Some("none"));

    let mut ctx_null = ctx;
    ctx_null["effort"] = Value::Null;
    let r3 = parse_conversation_metadata(
        &jsonl(&[json!({"type": "turn_context", "payload": ctx_null})]),
        "codex-transcript",
        None,
        PiAgentDir::Disabled,
        None,
    );
    assert_eq!(r3.reasoning_effort, None);
}

#[test]
fn codex_does_not_carry_old_effort_into_context_without_effort() {
    let text = jsonl(&[
        json!({"type": "turn_context", "payload": {"model": "first", "effort": "high"}}),
        json!({"type": "turn_context", "payload": {"model": "second"}}),
    ]);
    let got =
        parse_conversation_metadata(&text, "codex-transcript", None, PiAgentDir::Disabled, None);
    assert_eq!(got.model.as_deref(), Some("second"));
    assert_eq!(got.reasoning_effort, None);
}

#[test]
fn omp_and_pi_independent_model_and_thinking_settings() {
    for source in ["omp-transcript", "pi-transcript"] {
        let t1 = jsonl(&[
            json!({"type": "model_change", "modelId": "first"}),
            json!({"type": "thinking_level_change", "thinkingLevel": "max"}),
            json!({"type": "model_change", "modelId": "second"}),
        ]);
        let r1 = parse_conversation_metadata(&t1, source, None, PiAgentDir::Disabled, None);
        assert_eq!(r1.model.as_deref(), Some("second"));
        assert_eq!(r1.reasoning_effort.as_deref(), Some("max"));

        let t2 = jsonl(&[
            json!({"type": "thinking_level_change", "thinkingLevel": "off"}),
            json!({"type": "message", "message": {"role": "assistant", "model": "actual-response-model"}}),
        ]);
        let r2 = parse_conversation_metadata(&t2, source, None, PiAgentDir::Disabled, None);
        assert_eq!(r2.model.as_deref(), Some("actual-response-model"));
        assert_eq!(r2.reasoning_effort.as_deref(), Some("off"));
    }
}

#[test]
fn omp_provider_slash_model_change_and_provider_rules() {
    let t1 = jsonl(&[
        json!({"type": "message", "message": {"role": "assistant", "model": "claude-opus-5-5", "provider": "anthropic"}}),
        json!({"type": "model_change", "model": "openai-codex/gpt-5.6-sol"}),
    ]);
    let r1 = parse_conversation_metadata(&t1, "omp-transcript", None, PiAgentDir::Disabled, None);
    assert_eq!(r1.model.as_deref(), Some("gpt-5.6-sol"));
    assert_eq!(r1.provider.as_deref(), Some("openai-codex"));

    let r2 = parse_conversation_metadata(
        &jsonl(&[json!({"type": "model_change", "model": "local-model"})]),
        "omp-transcript",
        None,
        PiAgentDir::Disabled,
        None,
    );
    assert_eq!(r2.model.as_deref(), Some("local-model"));
    assert_eq!(r2.provider, None);

    let clear = json!({"type": "custom", "customType": "context_clear"});
    for source in ["omp-transcript", "pi-transcript"] {
        let answer_anth = json!({"type": "message", "message": {"role": "assistant", "model": "m", "provider": "anthropic"}});
        let answer_none =
            json!({"type": "message", "message": {"role": "assistant", "model": "m"}});
        assert_eq!(
            parse_conversation_metadata(
                &jsonl(&[json!({"type": "model_change", "provider": "anthropic", "modelId": "claude-opus-5-5"})]),
                source,
                None,
                PiAgentDir::Disabled,
                None,
            )
            .provider
            .as_deref(),
            Some("anthropic")
        );
        assert_eq!(
            parse_conversation_metadata(
                &jsonl(&[
                    json!({"type": "model_change", "model": "anthropic/claude-opus-5-5"}),
                    answer_none
                ]),
                source,
                None,
                PiAgentDir::Disabled,
                None,
            )
            .provider,
            None
        );
        let before = parse_conversation_metadata(
            &jsonl(&[answer_anth]),
            source,
            None,
            PiAgentDir::Disabled,
            None,
        );
        assert_eq!(
            parse_conversation_metadata(
                &jsonl(&[json!({"type": "thinking_level_change", "thinkingLevel": "high"})]),
                source,
                Some(&before),
                PiAgentDir::Disabled,
                None,
            )
            .provider
            .as_deref(),
            Some("anthropic")
        );
        assert_eq!(
            parse_conversation_metadata(
                &jsonl(std::slice::from_ref(&clear)),
                source,
                Some(&before),
                PiAgentDir::Disabled,
                None,
            )
            .provider,
            None
        );
    }
}

#[test]
fn claude_actual_model_and_effort_without_deriving_from_thinking() {
    let t1 = jsonl(&[
        json!({"type": "assistant", "message": {"role": "assistant", "model": "claude-test", "content": [{"type": "thinking", "thinking": "text"}]}}),
        json!({"type": "assistant", "message": {"role": "assistant", "model": "<synthetic>"}}),
    ]);
    let r1 =
        parse_conversation_metadata(&t1, "claude-transcript", None, PiAgentDir::Disabled, None);
    assert_eq!(r1.model.as_deref(), Some("claude-test"));
    assert_eq!(r1.reasoning_effort, None);

    let t2 = jsonl(&[
        json!({"type": "assistant", "effort": "high", "message": {"role": "assistant", "model": "claude-test"}}),
        json!({"type": "assistant", "effort": "xhigh", "message": {"role": "assistant", "model": "claude-test"}}),
        json!({"type": "assistant", "message": {"role": "assistant", "model": "<synthetic>"}}),
    ]);
    let r2 =
        parse_conversation_metadata(&t2, "claude-transcript", None, PiAgentDir::Disabled, None);
    assert_eq!(r2.model.as_deref(), Some("claude-test"));
    assert_eq!(r2.reasoning_effort.as_deref(), Some("xhigh"));
}

#[test]
fn claude_recorded_fixture_model_and_effort_switches() {
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/claude-model-2.1.311.jsonl");
    let raw = fs::read_to_string(fixture).expect("read fixture");
    let lines: Vec<&str> = raw.trim().split('\n').collect();
    let mut metadata = ConversationMetadata {
        model: Some("claude-opus-5-5".to_string()),
        reasoning_effort: Some("medium".to_string()),
        ..empty_meta()
    };
    let mut seen = Vec::new();
    for line in &lines {
        let next = parse_conversation_metadata(
            line,
            "claude-transcript",
            Some(&metadata),
            PiAgentDir::Disabled,
            None,
        );
        if next.model != metadata.model || next.reasoning_effort != metadata.reasoning_effort {
            seen.push((
                next.model.clone(),
                next.reasoning_effort.clone(),
                next.permission_mode.clone(),
            ));
        }
        metadata = next;
    }
    assert_eq!(
        seen,
        vec![
            (
                Some("claude-sonnet-5-5".to_string()),
                Some("medium".to_string()),
                Some("default".to_string())
            ),
            (
                Some("claude-sonnet-5-5".to_string()),
                Some("xhigh".to_string()),
                Some("default".to_string())
            ),
            (
                Some("claude-haiku-5-5".to_string()),
                Some("xhigh".to_string()),
                Some("default".to_string())
            ),
        ]
    );
}

#[test]
fn claude_command_output_variants_and_rejections() {
    let before = ConversationMetadata {
        model: Some("claude-opus-5-5".to_string()),
        reasoning_effort: Some("medium".to_string()),
        ..empty_meta()
    };
    let said = |text: &str| json!({"type": "user", "message": {"role": "user", "content": format!("<local-command-stdout>{text}</local-command-stdout>")}});
    let after = |entry: Value| {
        parse_conversation_metadata(
            &jsonl(&[entry]),
            "claude-transcript",
            Some(&before),
            PiAgentDir::Disabled,
            None,
        )
    };
    assert_eq!(
        after(said("Set model to `Sonnet 5.5` for this session only"))
            .model
            .as_deref(),
        Some("claude-sonnet-5-5")
    );
    let both = after(said(
        "Set model to `Sonnet 5` and saved as your default for new sessions with `xhigh` effort",
    ));
    assert_eq!(both.model.as_deref(), Some("claude-sonnet-5"));
    assert_eq!(both.reasoning_effort.as_deref(), Some("xhigh"));
    assert_eq!(
        after(said("Set model to Opus 4.8 (1M context) (default) and saved as your default for new sessions")).model.as_deref(),
        Some("claude-opus-4-8")
    );
    assert_eq!(
        after(said("Set model to \u{001b}[1mHaiku 4.5\u{001b}[22m and saved as your default for new sessions")).model.as_deref(),
        Some("claude-haiku-4-5")
    );
    assert_eq!(
        after(said(
            "Set effort level to low (saved as your default for new sessions): Quick"
        ))
        .reasoning_effort
        .as_deref(),
        Some("low")
    );
    assert_eq!(
        after(json!({
            "type": "system",
            "subtype": "local_command",
            "commandRun": {"command": "model", "args": ""},
            "content": "<local-command-stdout>Set model to `Fable 5.1` and saved as your default for new sessions</local-command-stdout>"
        }))
        .model
        .as_deref(),
        Some("claude-fable-5-1")
    );

    for unchanged in [
        said("Kept model as `Sonnet 5`"),
        said("Model 'opus xhigh' not found"),
        said("Set effort level to ultracode (this session only): xhigh"),
        said("Set model to `Default (recommended)` and saved as your default for new sessions"),
        said("Set model to `Sonnet 5.5 Turbo` for this session only"),
        said("Set model to `Sonnet 5.05` for this session only"),
        json!({"type": "user", "permissionMode": "default", "message": {"role": "user", "content": "<local-command-stdout>Set model to `Sonnet 5.5`</local-command-stdout>"}}),
        json!({"type": "user", "origin": {"kind": "human"}, "message": {"role": "user", "content": "<local-command-stdout>Set model to `Sonnet 5.5`</local-command-stdout>"}}),
        json!({"type": "user", "isSidechain": true, "message": {"role": "user", "content": "<local-command-stdout>Set model to `Sonnet 5.5`</local-command-stdout>"}}),
        json!({"type": "system", "subtype": "local_command", "commandRun": {"command": "effort", "args": ""}, "content": "<local-command-stdout>Set model to `Sonnet 5.5`</local-command-stdout>"}),
    ] {
        let got = after(unchanged);
        assert_eq!(got.model, before.model);
        assert_eq!(got.reasoning_effort, before.reasoning_effort);
    }
}

#[test]
fn tolerates_torn_lines_and_computes_codex_claude_omp_pi_context() {
    let torn = format!(
        "{}\n{{\"type\":",
        jsonl(&[
            Value::Null,
            json!([]),
            json!({"type": "turn_context", "payload": null}),
            json!({"type": "turn_context", "payload": {"model": "recorded", "effort": "medium"}}),
        ])
    );
    let r =
        parse_conversation_metadata(&torn, "codex-transcript", None, PiAgentDir::Disabled, None);
    assert_eq!(r.model.as_deref(), Some("recorded"));
    assert_eq!(r.reasoning_effort.as_deref(), Some("medium"));

    // Codex token_count
    let codex_tok = jsonl(&[
        json!({"type": "event_msg", "payload": {"type": "token_count", "info": {"last_token_usage": {"total_tokens": 10000}, "model_context_window": 258400}}}),
        json!({"type": "event_msg", "payload": {"type": "token_count", "info": {"last_token_usage": {"total_tokens": 67723}, "model_context_window": 258400}}}),
        json!({"type": "event_msg", "payload": {"type": "token_count", "info": null}}),
    ]);
    assert_eq!(
        parse_conversation_metadata(
            &codex_tok,
            "codex-transcript",
            None,
            PiAgentDir::Disabled,
            None
        )
        .context,
        Some(PaneContext {
            used: 67_723,
            window: Some(258_400)
        })
    );

    // Claude 1M window sticky once >200k, skipping sidechain
    let claude_long = jsonl(&[
        json!({"type": "assistant", "message": {"role": "assistant", "model": "claude-opus-5-5", "usage": {"input_tokens": 5, "cache_read_input_tokens": 420000}}}),
        json!({"type": "assistant", "isSidechain": true, "message": {"role": "assistant", "model": "claude-opus-5-5", "usage": {"input_tokens": 1, "cache_read_input_tokens": 5000}}}),
        json!({"type": "assistant", "message": {"role": "assistant", "model": "claude-opus-5-5", "usage": {"input_tokens": 3, "cache_read_input_tokens": 30000}}}),
    ]);
    assert_eq!(
        parse_conversation_metadata(
            &claude_long,
            "claude-transcript",
            None,
            PiAgentDir::Disabled,
            None
        )
        .context,
        Some(PaneContext {
            used: 30_003,
            window: Some(1_000_000)
        })
    );

    // pi catalog window resolution
    let dir = TempDir::new().expect("tempdir");
    fs::write(
        dir.path().join("models.json"),
        serde_json::to_string(&json!({
            "providers": { "lwsa": { "models": [{ "id": "qwen-test", "contextWindow": 215000 }] } }
        }))
        .expect("json"),
    )
    .expect("write");
    let pi_entry = jsonl(&[
        json!({"type": "message", "message": {"role": "assistant", "model": "qwen-test", "provider": "lwsa", "usage": {"totalTokens": 100000}}}),
    ]);
    let mut cache = PiModelsCache::new();
    let mut fold = MetadataFold::default();
    let pi_meta = parse_conversation_metadata_with_cache(
        &pi_entry,
        "pi-transcript",
        None,
        PiAgentDir::Custom(dir.path()),
        Some(&mut fold),
        &mut cache,
    );
    assert_eq!(
        pi_meta.context,
        Some(PaneContext {
            used: 100_000,
            window: Some(215_000)
        })
    );
    assert_eq!(fold.pi_provider.as_deref(), Some("lwsa"));

    // Disabled pi_dir yields null window
    let pi_disabled =
        parse_conversation_metadata(&pi_entry, "pi-transcript", None, PiAgentDir::Disabled, None);
    assert_eq!(
        pi_disabled.context,
        Some(PaneContext {
            used: 100_000,
            window: None
        })
    );
}

#[test]
fn claude_permission_mode_fixture_and_sidechain_exclusion() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/claude-permission-mode-2.1.330.jsonl");
    let raw = fs::read_to_string(fixture).expect("read fixture");
    let lines: Vec<&str> = raw.trim().split('\n').collect();
    let mut metadata =
        parse_conversation_metadata("", "claude-transcript", None, PiAgentDir::Disabled, None);
    let mut seen = Vec::new();
    for line in &lines {
        metadata = parse_conversation_metadata(
            line,
            "claude-transcript",
            Some(&metadata),
            PiAgentDir::Disabled,
            None,
        );
        let parsed: Value = serde_json::from_str(line).expect("json");
        if parsed.get("type").and_then(Value::as_str) == Some("user") {
            seen.push(metadata.permission_mode.clone());
        }
    }
    assert_eq!(
        seen,
        vec![
            Some("auto".to_string()),
            Some("default".to_string()),
            Some("acceptEdits".to_string()),
        ]
    );

    let sidechain = jsonl(&[
        json!({"type": "user", "isSidechain": true, "permissionMode": "bypassPermissions", "message": {"role": "user", "content": "go"}}),
    ]);
    assert_eq!(
        parse_conversation_metadata(
            &sidechain,
            "claude-transcript",
            None,
            PiAgentDir::Disabled,
            None
        )
        .permission_mode,
        None
    );
}

#[test]
fn kimi_grok_and_agy_metadata_sources() {
    let kimi = jsonl(&[
        json!({"type": "llm.request", "kind": "compaction", "model": "ignored", "thinkingEffort": "low"}),
        json!({"type": "llm.request", "model": "kimi-k2", "thinkingEffort": "high"}),
    ]);
    let km =
        parse_conversation_metadata(&kimi, "kimi-transcript", None, PiAgentDir::Disabled, None);
    assert_eq!(km.model.as_deref(), Some("kimi-k2"));
    assert_eq!(km.reasoning_effort.as_deref(), Some("high"));

    let grok = jsonl(&[
        json!({"method": "session/update", "params": {"update": {"sessionUpdate": "user_message_chunk", "_meta": {"modelId": "grok-4"}}}}),
    ]);
    let gm =
        parse_conversation_metadata(&grok, "grok-transcript", None, PiAgentDir::Disabled, None);
    assert_eq!(gm.model.as_deref(), Some("grok-4"));

    let agy = parse_conversation_metadata(
        "{}",
        "agy-transcript",
        Some(&km),
        PiAgentDir::Disabled,
        None,
    );
    assert_eq!(agy.model.as_deref(), Some("kimi-k2"));
}
