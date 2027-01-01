use super::*;
use crate::models::RuntimeModelOption;
use tempfile::tempdir;

fn file_stamp(path: &Path) -> (Vec<u8>, Option<std::time::SystemTime>) {
    let bytes = fs::read(path).unwrap_or_default();
    let mtime = fs::metadata(path).ok().and_then(|m| m.modified().ok());
    (bytes, mtime)
}

#[test]
fn codex_apply_preserves_toml_and_updates_provider() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let codex_dir = home.join(".codex");
    fs::create_dir_all(&codex_dir).unwrap();
    fs::write(
        codex_dir.join("config.toml"),
        "approval_policy = \"on-request\"\nsandbox_mode = \"workspace-write\"\n\n[projects.\"/tmp/demo\"]\ntrust_level = \"trusted\"\n",
    )
    .unwrap();

    let payload = SecretPayload {
        api_key: Some("sk-openai-test-4321".into()),
        base_url: Some("https://openai-relay.example.com/v1".into()),
        model: Some("gpt-5-codex".into()),
        extra_env: HashMap::new(),
        files: HashMap::new(),
        ..Default::default()
    };

    let provider = CodexProvider;
    provider.apply_to_default(&home, &payload).unwrap();

    let auth: Value =
        serde_json::from_str(&fs::read_to_string(codex_dir.join("auth.json")).unwrap())
            .unwrap();
    assert_eq!(auth["OPENAI_API_KEY"], "sk-openai-test-4321");

    let toml_after = fs::read_to_string(codex_dir.join("config.toml")).unwrap();
    assert!(toml_after.contains("approval_policy = \"on-request\""));
    assert!(toml_after.contains("sandbox_mode = \"workspace-write\""));
    assert!(toml_after.contains("cli_auth_credentials_store = \"file\""));
    assert!(toml_after.contains("model = \"gpt-5-codex\""));
    assert!(toml_after.contains("https://openai-relay.example.com/v1"));

    let inst_dir = tmp.path().join("inst-codex");
    let env = provider
        .prepare_isolated_dir(&inst_dir, &home, &payload)
        .unwrap();
    assert_eq!(
        env.get("CODEX_HOME").map(String::as_str),
        Some(inst_dir.to_string_lossy().as_ref())
    );
    assert!(inst_dir.join("auth.json").exists());
    assert!(inst_dir.join("config.toml").exists());
}

#[test]
fn codex_capture_allows_config_toml_only_without_auth_json() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let codex_dir = home.join(".codex");
    fs::create_dir_all(&codex_dir).unwrap();
    fs::write(
        codex_dir.join("config.toml"),
        "model_provider = \"relay\"\nmodel = \"gpt-5\"\n\n[model_providers.relay]\nname = \"relay\"\nbase_url = \"https://relay.example.com/v1\"\nwire_api = \"responses\"\n",
    )
    .unwrap();

    let provider = CodexProvider;
    let (detected, summary) = provider.detect_live_summary(&home);
    assert!(detected);
    assert!(summary.contains("provider: relay"));

    let (payload, hint) = provider.capture_live(&home).unwrap();
    assert!(hint.contains("relay"));
    assert_eq!(
        payload.base_url.as_deref(),
        Some("https://relay.example.com/v1")
    );
    assert_eq!(payload.model.as_deref(), Some("gpt-5"));
    assert!(payload.files.contains_key(CONFIG_FILE_KEY));

    let check = provider.check_payload(&payload);
    assert!(check.ok);
}

#[test]
fn codex_apply_oauth_writes_tokens_and_sets_file_store() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let codex_dir = home.join(".codex");
    fs::create_dir_all(&codex_dir).unwrap();
    fs::write(
        codex_dir.join("config.toml"),
        "model_provider = \"custom\"\napproval_policy = \"never\"\n",
    )
    .unwrap();

    let mut files = HashMap::new();
    files.insert(
        AUTH_FILE_KEY.to_string(),
        json!({
            "auth_mode": "chatgpt",
            "OPENAI_API_KEY": null,
            "tokens": {
                "id_token": "id-tok",
                "access_token": "acc-tok",
                "refresh_token": "ref-tok"
            }
        })
        .to_string(),
    );
    let payload = SecretPayload {
        files,
        ..Default::default()
    };

    let provider = CodexProvider;
    provider.apply_to_default(&home, &payload).unwrap();

    let auth: Value =
        serde_json::from_str(&fs::read_to_string(codex_dir.join("auth.json")).unwrap())
            .unwrap();
    assert_eq!(auth["tokens"]["access_token"], "acc-tok");
    let toml_after = fs::read_to_string(codex_dir.join("config.toml")).unwrap();
    assert!(toml_after.contains("cli_auth_credentials_store = \"file\""));
    assert!(toml_after.contains("approval_policy = \"never\""));
    assert!(!toml_after.contains("model_provider = \"custom\""));
}

#[test]
fn codex_provider_options_writes_toml_fields_and_injects_custom_env_key() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let codex_dir = home.join(".codex");
    fs::create_dir_all(&codex_dir).unwrap();
    fs::write(
        codex_dir.join("config.toml"),
        "approval_policy = \"on-request\"\n",
    )
    .unwrap();

    let mut provider_options = HashMap::new();
    provider_options.insert("codexModelProvider".into(), "OpenRouter-Relay 01".into());
    provider_options.insert("codexWireApi".into(), "chat".into());
    provider_options.insert("codexReasoningEffort".into(), "medium".into());
    provider_options.insert("codexDisableResponseStorage".into(), "true".into());
    provider_options.insert("codexEnvKey".into(), "OPENROUTER_API_KEY".into());
    provider_options.insert("codexRequiresOpenaiAuth".into(), "false".into());

    let payload = SecretPayload {
        api_key: Some("sk-or-v1-test9999".into()),
        base_url: Some("https://openrouter.ai/api/v1".into()),
        model: Some("openai/gpt-5-codex".into()),
        provider_options,
        ..Default::default()
    };

    let provider = CodexProvider;
    provider.apply_to_default(&home, &payload).unwrap();

    let toml_after = fs::read_to_string(codex_dir.join("config.toml")).unwrap();
    let doc = toml_after.parse::<DocumentMut>().unwrap();
    assert_eq!(doc["model_provider"].as_str(), Some("openrouter_relay_01"));
    assert_eq!(doc["model_reasoning_effort"].as_str(), Some("medium"));
    assert_eq!(doc["disable_response_storage"].as_bool(), Some(true));
    let p_tbl = doc["model_providers"]["openrouter_relay_01"]
        .as_table()
        .unwrap();
    assert_eq!(p_tbl["base_url"].as_str(), Some("https://openrouter.ai/api/v1"));
    assert_eq!(p_tbl["wire_api"].as_str(), Some("chat"));
    assert_eq!(p_tbl["env_key"].as_str(), Some("OPENROUTER_API_KEY"));
    assert_eq!(p_tbl["requires_openai_auth"].as_bool(), Some(false));

    let inst_dir = tmp.path().join("inst-codex-opts");
    let env = provider
        .prepare_isolated_dir(&inst_dir, &home, &payload)
        .unwrap();
    assert_eq!(
        env.get("OPENAI_API_KEY").map(String::as_str),
        Some("sk-or-v1-test9999")
    );
    assert_eq!(
        env.get("OPENROUTER_API_KEY").map(String::as_str),
        Some("sk-or-v1-test9999")
    );
}

/// 阶段 137 S2（C597 #5）：非 test-full-copy API 卡快照先建宿主共享软链
/// （AGENTS.md/skills 可读、sqlite 保留链接），再写本会话 config.toml/
/// auth.json/model catalog 真实文件；宿主 auth/catalog 哈希不变；宿主
/// `agent-panel-model-catalog.json` 已存在时启动后宿主文件字节不变。
#[test]
fn codex_api_snapshot_links_shared_assets_and_never_touches_host_catalog() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let host_codex = home.join(".codex");
    fs::create_dir_all(host_codex.join("skills").join("host-skill")).unwrap();
    fs::create_dir_all(host_codex.join("sqlite")).unwrap();
    fs::create_dir_all(host_codex.join("sessions")).unwrap();
    fs::write(host_codex.join("AGENTS.md"), "# host agents\n").unwrap();
    fs::write(
        host_codex.join("skills/host-skill/SKILL.md"),
        "host-skill-body\n",
    )
    .unwrap();
    fs::write(host_codex.join("sqlite/state.db"), b"db").unwrap();
    fs::write(
        host_codex.join("auth.json"),
        r#"{"tokens":{"access_token":"host-secret"}}"#,
    )
    .unwrap();
    fs::write(
        host_codex.join("agent-panel-model-catalog.json"),
        r#"{"models":[]}"#,
    )
    .unwrap();
    fs::write(host_codex.join("config.toml"), "model = \"host-model\"\n").unwrap();
    let host_catalog_before =
        fs::read(host_codex.join("agent-panel-model-catalog.json")).unwrap();
    let host_auth_before = fs::read(host_codex.join("auth.json")).unwrap();
    let host_config_before = fs::read(host_codex.join("config.toml")).unwrap();

    let configs = json!([{
        "id": "model-x",
        "displayName": "Model X",
        "contextWindow": 128000,
        "reasoningLevels": ["low", "high"],
        "defaultReasoningLevel": "low"
    }]);
    let payload = SecretPayload {
        api_key: Some("sk-codex-api-shared".into()),
        base_url: Some("http://127.0.0.1:9/fake/v1".into()),
        model: Some("model-x".into()),
        provider_options: HashMap::from([(
            "codexModelConfigs".to_string(),
            configs.to_string(),
        )]),
        ..Default::default()
    };
    let inst_dir = tmp.path().join("inst-codex-api-shared");
    CodexProvider
        .prepare_isolated_dir(&inst_dir, &home, &payload)
        .unwrap();

    // 共享软链可读且保留 sqlite 链接；catalog/auth/config 为真实文件。
    #[cfg(unix)]
    {
        assert!(fs::symlink_metadata(inst_dir.join("AGENTS.md"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(fs::symlink_metadata(inst_dir.join("sqlite"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(fs::symlink_metadata(inst_dir.join("skills"))
            .unwrap()
            .file_type()
            .is_symlink());
    }
    assert_eq!(
        fs::read_to_string(inst_dir.join("AGENTS.md")).unwrap(),
        "# host agents\n"
    );
    assert_eq!(
        fs::read_to_string(inst_dir.join("skills/host-skill/SKILL.md")).unwrap(),
        "host-skill-body\n"
    );
    assert!(!fs::symlink_metadata(inst_dir.join("auth.json"))
        .unwrap()
        .file_type()
        .is_symlink());
    let auth_raw = fs::read_to_string(inst_dir.join("auth.json")).unwrap();
    assert!(auth_raw.contains("sk-codex-api-shared"));
    assert!(!auth_raw.contains("host-secret"));
    assert!(inst_dir.join("agent-panel-model-catalog.json").is_file());
    assert!(!fs::symlink_metadata(inst_dir.join("agent-panel-model-catalog.json"))
        .unwrap()
        .file_type()
        .is_symlink());

    // 宿主三文件哈希不变；删实例后宿主完整。
    assert_eq!(
        fs::read(host_codex.join("agent-panel-model-catalog.json")).unwrap(),
        host_catalog_before
    );
    assert_eq!(fs::read(host_codex.join("auth.json")).unwrap(), host_auth_before);
    assert_eq!(
        fs::read(host_codex.join("config.toml")).unwrap(),
        host_config_before
    );
    fs::remove_dir_all(&inst_dir).unwrap();
    assert_eq!(
        fs::read_to_string(host_codex.join("skills/host-skill/SKILL.md")).unwrap(),
        "host-skill-body\n"
    );
    assert!(host_codex.join("sqlite/state.db").exists());
}

#[test]
fn codex_shallow_isolation_symlinks_and_safe_cleanup() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let host_codex = home.join(".codex");
    fs::create_dir_all(host_codex.join("sessions")).unwrap();
    fs::create_dir_all(host_codex.join("sqlite")).unwrap();
    fs::write(host_codex.join("sessions").join("rollout-1.jsonl"), "{}\n").unwrap();
    fs::write(host_codex.join("history.jsonl"), "{}\n").unwrap();
    fs::write(host_codex.join("sqlite").join("state.db"), b"db").unwrap();

    let payload = SecretPayload {
        api_key: Some("sk-openai-1234".into()),
        ..Default::default()
    };
    let inst_dir = tmp.path().join("inst-codex-shallow");
    CodexProvider
        .prepare_isolated_dir(&inst_dir, &home, &payload)
        .unwrap();

    #[cfg(unix)]
    {
        assert!(fs::symlink_metadata(inst_dir.join("sessions"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(fs::symlink_metadata(inst_dir.join("history.jsonl"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(fs::symlink_metadata(inst_dir.join("sqlite"))
            .unwrap()
            .file_type()
            .is_symlink());
    }
    assert!(!fs::symlink_metadata(inst_dir.join("auth.json"))
        .unwrap()
        .file_type()
        .is_symlink());

    fs::remove_dir_all(&inst_dir).unwrap();
    assert!(host_codex.join("sessions").join("rollout-1.jsonl").exists());
    assert!(host_codex.join("history.jsonl").exists());
    assert!(host_codex.join("sqlite").join("state.db").exists());
}

#[test]
fn codex_merge_preserves_and_unions_trusted_projects() {
    let existing = r#"
check_for_update_on_startup = false

[projects."/proj/host-new"]
trust_level = "trusted"

[projects."/proj/shared"]
trust_level = "trusted"
"#;
    let snap = r#"
model = "gpt-5"
check_for_update_on_startup = true

[projects."/proj/snap-only"]
trust_level = "trusted"

[projects."/proj/shared"]
trust_level = "untrusted"
"#;
    let mut files = HashMap::new();
    files.insert(CONFIG_FILE_KEY.to_string(), snap.to_string());
    let payload = SecretPayload {
        files,
        ..Default::default()
    };
    let merged = CodexProvider::merge_config_toml(Some(existing), &payload).unwrap();
    let doc = merged.parse::<DocumentMut>().unwrap();
    assert_eq!(doc["check_for_update_on_startup"].as_bool(), Some(false));
    let projects = doc["projects"].as_table().unwrap();
    assert_eq!(
        projects["/proj/host-new"]["trust_level"].as_str(),
        Some("trusted")
    );
    assert_eq!(
        projects["/proj/shared"]["trust_level"].as_str(),
        Some("trusted")
    );
    assert_eq!(
        projects["/proj/snap-only"]["trust_level"].as_str(),
        Some("trusted")
    );
}

#[test]
fn codex_glm_env_key_removes_bearer_and_disables_web_search() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let codex_dir = home.join(".codex");
    fs::create_dir_all(&codex_dir).unwrap();

    let mut provider_options = HashMap::new();
    provider_options.insert("codexModelProvider".into(), "zai-glm".into());
    provider_options.insert("codexWireApi".into(), "responses".into());
    provider_options.insert("codexEnvKey".into(), "ZAI_API_KEY".into());

    let payload = SecretPayload {
        api_key: Some("zai-glm-key-777".into()),
        base_url: Some("https://open.bigmodel.cn/api/v1".into()),
        model: Some("glm-5.3".into()),
        provider_options,
        ..Default::default()
    };

    let provider = CodexProvider;
    provider.apply_to_default(&home, &payload).unwrap();

    let toml_after = fs::read_to_string(codex_dir.join("config.toml")).unwrap();
    let doc = toml_after.parse::<DocumentMut>().unwrap();
    assert_eq!(doc["web_search"].as_str(), Some("disabled"));
    let p_tbl = doc["model_providers"]["zai_glm"].as_table().unwrap();
    // I-080: explicit codexEnvKey → env_key only; the inline bearer token
    // must be removed, not coexist.
    assert!(p_tbl.get("experimental_bearer_token").is_none());
    assert_eq!(p_tbl["env_key"].as_str(), Some("ZAI_API_KEY"));

    // auth.json key name follows codexEnvKey for consistency.
    let auth: Value =
        serde_json::from_str(&fs::read_to_string(codex_dir.join("auth.json")).unwrap())
            .unwrap();
    assert_eq!(auth["ZAI_API_KEY"], "zai-glm-key-777");
    assert!(auth.get("OPENAI_API_KEY").is_none());
}

#[test]
fn codex_web_search_explicit_enabled_wins() {
    let mut provider_options = HashMap::new();
    provider_options.insert("codexWebSearch".into(), "enabled".into());
    let payload = SecretPayload {
        api_key: Some("sk-zai-8888".into()),
        base_url: Some("https://api.z.ai/api/v1".into()),
        model: Some("glm-5.3".into()),
        provider_options,
        ..Default::default()
    };
    let merged = CodexProvider::merge_config_toml(None, &payload).unwrap();
    let doc = merged.parse::<DocumentMut>().unwrap();
    assert!(doc.get("web_search").is_none());
}

#[test]
fn codex_web_search_disabled_for_zai_host_and_glm_model_prefix() {
    // z.ai host triggers the guard even with a non-glm model.
    let payload = SecretPayload {
        api_key: Some("sk-zai-9999".into()),
        base_url: Some("https://api.z.ai/api/v1".into()),
        model: Some("glm-5.3-flash".into()),
        ..Default::default()
    };
    let merged = CodexProvider::merge_config_toml(None, &payload).unwrap();
    assert!(merged.contains("web_search = \"disabled\""));

    // glm* model prefix triggers the guard even on a neutral relay host.
    let payload_glm = SecretPayload {
        api_key: Some("sk-relay-0000".into()),
        base_url: Some("https://relay.example.com/v1".into()),
        model: Some("GLM-5.3".into()),
        ..Default::default()
    };
    let merged_glm = CodexProvider::merge_config_toml(None, &payload_glm).unwrap();
    assert!(merged_glm.contains("web_search = \"disabled\""));

    // Neutral host + non-glm model leaves web search untouched.
    let payload_neutral = SecretPayload {
        api_key: Some("sk-openai-1111".into()),
        base_url: Some("https://openai-relay.example.com/v1".into()),
        model: Some("gpt-5-codex".into()),
        ..Default::default()
    };
    let merged_neutral = CodexProvider::merge_config_toml(None, &payload_neutral).unwrap();
    assert!(!merged_neutral.contains("web_search"));
}

#[test]
fn codex_reasoning_effort_accepts_minimal_and_max() {
    for effort in ["minimal", "max", "MAX"] {
        let payload = SecretPayload {
            api_key: Some("sk-effort-0001".into()),
            base_url: Some("https://relay.example.com/v1".into()),
            model: Some("gpt-5-codex".into()),
            provider_options: HashMap::from([(
                "codexReasoningEffort".into(),
                effort.to_string(),
            )]),
            ..Default::default()
        };
        let merged = CodexProvider::merge_config_toml(None, &payload).unwrap();
        let doc = merged.parse::<DocumentMut>().unwrap();
        assert_eq!(
            doc["model_reasoning_effort"].as_str(),
            Some(effort.to_ascii_lowercase().as_str()),
            "effort {effort} must pass the whitelist"
        );
    }
}

#[test]
fn codex_subagent_model_writes_agents_table_without_clobbering_siblings() {
    let existing = r#"
model = "gpt-5-codex"

[agents]
max_threads = 4
max_depth = 3

[agents.web_researcher]
model = "gpt-5-mini"
tools = ["web_search"]
"#;
    let payload = SecretPayload {
        api_key: Some("sk-agents-0001".into()),
        provider_options: HashMap::from([(
            "codexSubagentModel".into(),
            "gpt-5-codex-agent".into(),
        )]),
        ..Default::default()
    };
    let merged = CodexProvider::merge_config_toml(Some(existing), &payload).unwrap();
    let doc = merged.parse::<DocumentMut>().unwrap();
    let agents = doc["agents"].as_table().unwrap();
    assert_eq!(
        agents["default_subagent_model"].as_str(),
        Some("gpt-5-codex-agent")
    );
    // Pre-existing `[agents]` scalars and sub-tables must survive untouched.
    assert_eq!(agents["max_threads"].as_integer(), Some(4));
    assert_eq!(agents["max_depth"].as_integer(), Some(3));
    assert_eq!(
        agents["web_researcher"]["model"].as_str(),
        Some("gpt-5-mini")
    );
    assert_eq!(doc["model"].as_str(), Some("gpt-5-codex"));
}

#[test]
fn codex_subagent_model_falls_back_to_generic_key_and_clear_keeps_siblings() {
    // Generic `subagentModel` fallback creates `[agents]` when absent.
    let payload_set = SecretPayload {
        api_key: Some("sk-agents-0002".into()),
        provider_options: HashMap::from([(
            "subagentModel".into(),
            "agent-from-generic-key".into(),
        )]),
        ..Default::default()
    };
    let merged = CodexProvider::merge_config_toml(None, &payload_set).unwrap();
    let doc = merged.parse::<DocumentMut>().unwrap();
    assert_eq!(
        doc["agents"]["default_subagent_model"].as_str(),
        Some("agent-from-generic-key")
    );

    // `subagentModelClear` (generic flag) removes only default_subagent_model.
    let existing = r#"
[agents]
default_subagent_model = "stale-agent"
max_threads = 2

[agents.web_researcher]
model = "gpt-5-mini"
"#;
    let payload_clear_generic = SecretPayload {
        api_key: Some("sk-agents-0003".into()),
        provider_options: HashMap::from([("subagentModelClear".into(), "true".into())]),
        ..Default::default()
    };
    let merged_clear =
        CodexProvider::merge_config_toml(Some(existing), &payload_clear_generic).unwrap();
    let doc_clear = merged_clear.parse::<DocumentMut>().unwrap();
    let agents_clear = doc_clear["agents"].as_table().unwrap();
    assert!(agents_clear.get("default_subagent_model").is_none());
    assert_eq!(agents_clear["max_threads"].as_integer(), Some(2));
    assert_eq!(
        agents_clear["web_researcher"]["model"].as_str(),
        Some("gpt-5-mini")
    );

    // `codexSubagentModelClear` (prefixed flag) behaves identically.
    let payload_clear_prefixed = SecretPayload {
        api_key: Some("sk-agents-0004".into()),
        provider_options: HashMap::from([(
            "codexSubagentModelClear".into(),
            "true".into(),
        )]),
        ..Default::default()
    };
    let merged_clear_prefixed =
        CodexProvider::merge_config_toml(Some(existing), &payload_clear_prefixed).unwrap();
    let doc_clear_prefixed = merged_clear_prefixed.parse::<DocumentMut>().unwrap();
    let agents_prefixed = doc_clear_prefixed["agents"].as_table().unwrap();
    assert!(agents_prefixed.get("default_subagent_model").is_none());
    assert_eq!(
        agents_prefixed["web_researcher"]["model"].as_str(),
        Some("gpt-5-mini")
    );

    // Clear flag with no existing `[agents]` table is a no-op.
    let merged_no_agents =
        CodexProvider::merge_config_toml(None, &payload_clear_prefixed).unwrap();
    assert!(merged_no_agents.parse::<DocumentMut>().unwrap().get("agents").is_none());
}

#[test]
fn codex_build_model_catalog_generates_full_contract_fields() {
    let configs = json!([
        {
            "id": "glm-5.4",
            "displayName": "GLM-5.4",
            "contextWindow": 200000,
            "input": ["text", "image"],
            "reasoningLevels": ["max", "low", "high"],
            "defaultReasoningLevel": "high",
            "supportsParallelToolCalls": false
        },
        {
            "model": "glm-5.3-flash",
            "name": "GLM-5.3 Flash",
            "reasoningLevels": []
        },
        {
            "slug": "gpt-5.5",
            "defaultReasoningLevel": "ULTRA",
            "supports_parallel_tool_calls": true
        },
        {
            "id": "relay-m4",
            "reasoningLevels": ["low", "high"],
            "defaultReasoningLevel": "max"
        }
    ]);
    let payload = SecretPayload {
        api_key: Some("sk-catalog-0001".into()),
        base_url: Some("https://open.bigmodel.cn/api/v1".into()),
        provider_options: HashMap::from([(
            "codexModelConfigs".to_string(),
            configs.to_string(),
        )]),
        ..Default::default()
    };

    let bytes = CodexProvider::build_codex_model_catalog_json(&payload).unwrap();
    let catalog: Value = serde_json::from_slice(&bytes).unwrap();
    let models = catalog["models"].as_array().unwrap();
    assert_eq!(models.len(), 4);

    // Row 0: every required catalog field with explicit user values.
    let m0 = &models[0];
    assert_eq!(m0["slug"], "glm-5.4");
    assert_eq!(m0["display_name"], "GLM-5.4");
    assert_eq!(m0["description"], "GLM-5.4");
    // I-080 official-doc alignment: empty string keeps Codex's native
    // system prompt (the key itself must stay present).
    assert_eq!(m0["base_instructions"], "");
    assert_eq!(m0["apply_patch_tool_type"], "freeform");
    assert_eq!(m0["context_window"], 200000);
    assert_eq!(m0["max_context_window"], 200000);
    assert_eq!(m0["effective_context_window_percent"], 95);
    assert_eq!(m0["input_modalities"], json!(["text", "image"]));
    assert_eq!(m0["priority"], 1000);
    assert_eq!(m0["shell_type"], "shell_command");
    assert_eq!(m0["supported_in_api"], true);
    assert_eq!(m0["default_reasoning_summary"], "none");
    assert_eq!(m0["supports_parallel_tool_calls"], false);
    assert_eq!(m0["supports_reasoning_summaries"], true);
    assert_eq!(m0["supports_image_detail_original"], false);
    assert_eq!(m0["supports_search_tool"], false);
    assert_eq!(m0["support_verbosity"], false);
    assert_eq!(m0["additional_speed_tiers"], json!([]));
    assert_eq!(m0["service_tiers"], json!([]));
    assert_eq!(m0["experimental_supported_tools"], json!([]));
    assert_eq!(m0["truncation_policy"]["limit"], 10000);
    assert_eq!(m0["truncation_policy"]["mode"], "bytes");
    assert!(m0["availability_nux"].is_null());
    assert!(m0["upgrade"].is_null());
    assert_eq!(m0["visibility"], "list");
    // Declared levels re-ordered into canonical (lowest → highest) order.
    let ladder: Vec<&str> = m0["supported_reasoning_levels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|level| level["effort"].as_str().unwrap())
        .collect();
    assert_eq!(ladder, vec!["low", "high", "max"]);
    assert_eq!(
        m0["supported_reasoning_levels"][0]["description"],
        "Fast responses with lighter reasoning"
    );
    assert_eq!(
        m0["supported_reasoning_levels"][2]["description"],
        "Maximum reasoning depth for the hardest problems"
    );
    assert_eq!(m0["default_reasoning_level"], "high");

    // Row 1: camelCase `model`/`name` fallbacks; explicit empty ladder
    // stays `[]` with default "none"; defaults apply for missing fields.
    let m1 = &models[1];
    assert_eq!(m1["slug"], "glm-5.3-flash");
    assert_eq!(m1["display_name"], "GLM-5.3 Flash");
    assert_eq!(m1["priority"], 1001);
    assert_eq!(m1["supported_reasoning_levels"], json!([]));
    assert_eq!(m1["default_reasoning_level"], "none");
    assert_eq!(m1["context_window"], 128000);
    assert_eq!(m1["max_context_window"], 128000);
    assert_eq!(m1["input_modalities"], json!(["text"]));
    assert_eq!(m1["supports_parallel_tool_calls"], true);

    // Row 2: missing reasoningLevels key → full canonical ladder;
    // declared default validated case-insensitively.
    let m2 = &models[2];
    assert_eq!(m2["slug"], "gpt-5.5");
    assert_eq!(m2["display_name"], "gpt-5.5");
    assert_eq!(m2["priority"], 1002);
    let full_ladder: Vec<&str> = m2["supported_reasoning_levels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|level| level["effort"].as_str().unwrap())
        .collect();
    assert_eq!(
        full_ladder,
        vec![
            "none",
            "minimal",
            "low",
            "medium",
            "high",
            "xhigh",
            "max",
            "ultra",
            "persistent"
        ]
    );
    assert_eq!(
        m2["supported_reasoning_levels"][0]["description"],
        "Disable Thinking"
    );
    assert_eq!(m2["default_reasoning_level"], "ultra");
    assert_eq!(m2["supports_parallel_tool_calls"], true);

    // Row 3: declared default outside the selected ladder falls back to
    // the first selected level (medium is not offered).
    let m3 = &models[3];
    assert_eq!(m3["priority"], 1003);
    let partial_ladder: Vec<&str> = m3["supported_reasoning_levels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|level| level["effort"].as_str().unwrap())
        .collect();
    assert_eq!(partial_ladder, vec!["low", "high"]);
    assert_eq!(m3["default_reasoning_level"], "low");
}

#[test]
fn codex_catalog_entry_default_reasoning_level_prefers_medium() {
    let spec = |levels: Option<Vec<&str>>| CodexCatalogModelSpec {
        slug: "m".to_string(),
        display_name: None,
        context_window: None,
        input_modalities: None,
        reasoning_levels: levels
            .map(|levels| levels.into_iter().map(str::to_string).collect()),
        default_reasoning_level: None,
        supports_parallel_tool_calls: None,
    };

    // R27 X7: no declared default -> medium, never the highest tier.
    let full = codex_catalog_entry(&spec(None), 0);
    assert_eq!(full["default_reasoning_level"], "medium");
    // medium is not offered -> first available level, not the highest.
    let partial = codex_catalog_entry(&spec(Some(vec!["low", "high"])), 0);
    assert_eq!(partial["default_reasoning_level"], "low");
    // Explicit empty ladder still means "no thinking".
    let none = codex_catalog_entry(&spec(Some(vec![])), 0);
    assert_eq!(none["default_reasoning_level"], "none");
}

#[test]
fn codex_build_model_catalog_requires_base_url_and_usable_configs() {
    // No third-party base_url → never build a catalog.
    let payload = SecretPayload {
        provider_options: HashMap::from([(
            "codexModelConfigs".to_string(),
            json!([{ "id": "glm-5.4" }]).to_string(),
        )]),
        ..Default::default()
    };
    assert!(CodexProvider::build_codex_model_catalog_json(&payload).is_none());

    // Empty-string base_url is treated as absent.
    let payload_blank_url = SecretPayload {
        base_url: Some("   ".into()),
        provider_options: HashMap::from([(
            "codexModelConfigs".to_string(),
            json!([{ "id": "glm-5.4" }]).to_string(),
        )]),
        ..Default::default()
    };
    assert!(CodexProvider::build_codex_model_catalog_json(&payload_blank_url).is_none());

    let base = |configs: &str| SecretPayload {
        base_url: Some("https://relay.example.com/v1".into()),
        provider_options: HashMap::from([(
            "codexModelConfigs".to_string(),
            configs.to_string(),
        )]),
        ..Default::default()
    };
    // Missing / non-JSON / non-array / empty array / rows without a model id.
    assert!(CodexProvider::build_codex_model_catalog_json(&base("not-json")).is_none());
    assert!(CodexProvider::build_codex_model_catalog_json(&base("{\"id\":\"x\"}")).is_none());
    assert!(CodexProvider::build_codex_model_catalog_json(&base("[]")).is_none());
    assert!(
        CodexProvider::build_codex_model_catalog_json(&base("[{\"displayName\":\"X\"}]"))
            .is_none()
    );
}

#[test]
fn codex_apply_writes_model_catalog_and_config_key_and_oauth_switchback_removes_it() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let codex_dir = home.join(".codex");
    fs::create_dir_all(&codex_dir).unwrap();

    let configs = json!([
        { "id": "glm-5.4", "reasoningLevels": ["low", "high", "max"], "defaultReasoningLevel": "max" }
    ]);
    let payload = SecretPayload {
        api_key: Some("sk-catalog-0002".into()),
        base_url: Some("https://open.bigmodel.cn/api/v1".into()),
        model: Some("glm-5.4".into()),
        provider_options: HashMap::from([(
            "codexModelConfigs".to_string(),
            configs.to_string(),
        )]),
        ..Default::default()
    };

    let provider = CodexProvider;
    provider.apply_to_default(&home, &payload).unwrap();

    let catalog_path = codex_dir.join(MODEL_CATALOG_FILE_NAME);
    assert!(catalog_path.exists());
    let catalog: Value =
        serde_json::from_slice(&fs::read(&catalog_path).unwrap()).unwrap();
    assert_eq!(catalog["models"][0]["slug"], "glm-5.4");
    assert_eq!(catalog["models"][0]["default_reasoning_level"], "max");

    let doc = fs::read_to_string(codex_dir.join("config.toml"))
        .unwrap()
        .parse::<DocumentMut>()
        .unwrap();
    assert_eq!(
        doc["model_catalog_json"].as_str(),
        Some(catalog_path.to_string_lossy().as_ref())
    );

    // Isolated instance dir gets its own catalog file and its own path.
    let inst_dir = tmp.path().join("inst-catalog");
    provider
        .prepare_isolated_dir(&inst_dir, &home, &payload)
        .unwrap();
    let inst_catalog_path = inst_dir.join(MODEL_CATALOG_FILE_NAME);
    assert!(inst_catalog_path.exists());
    let inst_doc = fs::read_to_string(inst_dir.join("config.toml"))
        .unwrap()
        .parse::<DocumentMut>()
        .unwrap();
    assert_eq!(
        inst_doc["model_catalog_json"].as_str(),
        Some(inst_catalog_path.to_string_lossy().as_ref())
    );

    // Switch back to the official OAuth profile: no base_url and a
    // snapshot without model_catalog_json → key dropped from config.toml
    // even though the host config still carried it.
    let mut oauth_files = HashMap::new();
    oauth_files.insert(
        AUTH_FILE_KEY.to_string(),
        json!({ "tokens": { "id_token": "i", "access_token": "a", "refresh_token": "r" } })
            .to_string(),
    );
    let oauth_payload = SecretPayload {
        files: oauth_files,
        ..Default::default()
    };
    provider.apply_to_default(&home, &oauth_payload).unwrap();
    let doc_back = fs::read_to_string(codex_dir.join("config.toml"))
        .unwrap()
        .parse::<DocumentMut>()
        .unwrap();
    assert!(doc_back.get("model_catalog_json").is_none());

    // A snapshot that itself carries model_catalog_json keeps the key.
    let mut snap_files = HashMap::new();
    snap_files.insert(
        CONFIG_FILE_KEY.to_string(),
        "model_provider = \"relay\"\nmodel_catalog_json = \"/snap/catalog.json\"\n".to_string(),
    );
    let snap_payload = SecretPayload {
        files: snap_files,
        ..Default::default()
    };
    let merged_keep = CodexProvider::merge_config_toml(
        Some("model_catalog_json = \"/old/catalog.json\"\n"),
        &snap_payload,
    )
    .unwrap();
    assert_eq!(
        merged_keep
            .parse::<DocumentMut>()
            .unwrap()["model_catalog_json"]
            .as_str(),
        Some("/old/catalog.json")
    );

    // No base_url + snapshot without the key → key removed at merge level.
    let merged_drop = CodexProvider::merge_config_toml(
        Some("model_catalog_json = \"/old/catalog.json\"\n"),
        &SecretPayload::default(),
    )
    .unwrap();
    assert!(merged_drop
        .parse::<DocumentMut>()
        .unwrap()
        .get("model_catalog_json")
        .is_none());
}

#[test]
fn codex_subagent_reasoning_effort_writes_and_clears_within_agents_table() {
    let existing = "[agents]\nmax_threads = 4\n\n[agents.web_researcher]\nmodel = \"gpt-5-mini\"\n";

    // Valid effort (case-insensitive) writes into `[agents]` keeping siblings.
    let payload = SecretPayload {
        api_key: Some("sk-effort-agents-0001".into()),
        provider_options: HashMap::from([(
            "codexSubagentReasoningEffort".into(),
            "High".into(),
        )]),
        ..Default::default()
    };
    let merged = CodexProvider::merge_config_toml(Some(existing), &payload).unwrap();
    let doc = merged.parse::<DocumentMut>().unwrap();
    let agents = doc["agents"].as_table().unwrap();
    assert_eq!(agents["default_subagent_reasoning_effort"].as_str(), Some("high"));
    assert_eq!(agents["max_threads"].as_integer(), Some(4));
    assert_eq!(agents["web_researcher"]["model"].as_str(), Some("gpt-5-mini"));

    // `none` and `ultra` are part of the canonical whitelist.
    for effort in ["none", "ultra"] {
        let payload = SecretPayload {
            api_key: Some("sk-effort-agents-0002".into()),
            provider_options: HashMap::from([(
                "codexSubagentReasoningEffort".into(),
                effort.to_string(),
            )]),
            ..Default::default()
        };
        let merged = CodexProvider::merge_config_toml(None, &payload).unwrap();
        let doc = merged.parse::<DocumentMut>().unwrap();
        assert_eq!(
            doc["agents"]["default_subagent_reasoning_effort"].as_str(),
            Some(effort)
        );
    }

    // Unknown effort is ignored and does not create an `[agents]` table.
    let payload_bad = SecretPayload {
        api_key: Some("sk-effort-agents-0003".into()),
        provider_options: HashMap::from([(
            "codexSubagentReasoningEffort".into(),
            "turbo".into(),
        )]),
        ..Default::default()
    };
    let merged_bad = CodexProvider::merge_config_toml(None, &payload_bad).unwrap();
    assert!(merged_bad.parse::<DocumentMut>().unwrap().get("agents").is_none());

    // Effort-specific clear removes only default_subagent_reasoning_effort.
    let existing_full = "[agents]\ndefault_subagent_model = \"agent-m\"\ndefault_subagent_reasoning_effort = \"high\"\nmax_threads = 2\n";
    let payload_clear = SecretPayload {
        api_key: Some("sk-effort-agents-0004".into()),
        provider_options: HashMap::from([(
            "codexSubagentReasoningEffortClear".into(),
            "true".into(),
        )]),
        ..Default::default()
    };
    let merged_clear =
        CodexProvider::merge_config_toml(Some(existing_full), &payload_clear).unwrap();
    let agents_clear = merged_clear.parse::<DocumentMut>().unwrap()["agents"]
        .as_table()
        .unwrap()
        .clone();
    assert!(agents_clear.get("default_subagent_reasoning_effort").is_none());
    assert_eq!(agents_clear["default_subagent_model"].as_str(), Some("agent-m"));
    assert_eq!(agents_clear["max_threads"].as_integer(), Some(2));

    // The model-clear flag wipes the effort key as well.
    let payload_model_clear = SecretPayload {
        api_key: Some("sk-effort-agents-0005".into()),
        provider_options: HashMap::from([(
            "codexSubagentModelClear".into(),
            "true".into(),
        )]),
        ..Default::default()
    };
    let merged_model_clear =
        CodexProvider::merge_config_toml(Some(existing_full), &payload_model_clear).unwrap();
    let agents_model_clear = merged_model_clear.parse::<DocumentMut>().unwrap()["agents"]
        .as_table()
        .unwrap()
        .clone();
    assert!(agents_model_clear.get("default_subagent_reasoning_effort").is_none());
    assert!(agents_model_clear.get("default_subagent_model").is_none());
    assert_eq!(agents_model_clear["max_threads"].as_integer(), Some(2));
}

#[test]
fn codex_reasoning_effort_whitelist_supports_none_and_ultra() {
    for effort in ["none", "ultra", "XHIGH"] {
        let payload = SecretPayload {
            api_key: Some("sk-effort-top-0001".into()),
            base_url: Some("https://relay.example.com/v1".into()),
            provider_options: HashMap::from([(
                "codexReasoningEffort".into(),
                effort.to_string(),
            )]),
            ..Default::default()
        };
        let merged = CodexProvider::merge_config_toml(None, &payload).unwrap();
        let doc = merged.parse::<DocumentMut>().unwrap();
        assert_eq!(
            doc["model_reasoning_effort"].as_str(),
            Some(effort.to_ascii_lowercase().as_str()),
            "effort {effort} must pass the whitelist"
        );
    }
}

#[test]
fn codex_runtime_settings_writes_persistent_reasoning_effort() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let codex_dir = home.join(".codex");
    fs::create_dir_all(&codex_dir).unwrap();

    let settings = ProfileRuntimeSettings {
        default_thinking_level: Some("Persistent".into()),
        ..Default::default()
    };
    let ctx = RuntimeApplyContext {
        is_third_party_api: true,
        provider_id: None,
        model_windows: HashMap::new(),
        ..Default::default()
    };
    CodexProvider
        .apply_runtime_settings_only(&home, &settings, &ctx)
        .unwrap();

    let toml = fs::read_to_string(codex_dir.join("config.toml")).unwrap();
    assert!(toml.contains("model_reasoning_effort = \"persistent\""));
}

#[test]
fn codex_runtime_settings_writes_config_only_and_preserves_agents_siblings() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let codex_dir = home.join(".codex");
    fs::create_dir_all(&codex_dir).unwrap();
    fs::write(
        codex_dir.join("config.toml"),
        "model_reasoning_effort = \"low\"\nmodel_auto_compact_token_limit = 123456\n\n[agents]\ndefault_subagent_model = \"stale\"\ndefault_subagent_reasoning_effort = \"low\"\n\n[agents.web_researcher]\nmodel = \"keep-me\"\n",
    )
    .unwrap();
    fs::write(
        codex_dir.join("auth.json"),
        r#"{"OPENAI_API_KEY":"sk-codex-keep"}"#,
    )
    .unwrap();
    let stamp = |p: &Path| {
        let bytes = fs::read(p).unwrap_or_default();
        let mtime = fs::metadata(p).ok().and_then(|m| m.modified().ok());
        (bytes, mtime)
    };
    let auth_before = stamp(&codex_dir.join("auth.json"));

    let settings = ProfileRuntimeSettings {
        default_model: Some("gpt-5.1-codex".into()),
        default_thinking_level: Some("XHigh".into()),
        subagent_model: Some("gpt-5.1-codex-mini".into()),
        subagent_thinking_level: Some("minimal".into()),
        auto_compact_trigger_tokens: Some(200_000),
        ..Default::default()
    };
    let ctx = RuntimeApplyContext {
        is_third_party_api: true,
        provider_id: None,
        model_windows: HashMap::new(),
        ..Default::default()
    };
    let touched = CodexProvider
        .apply_runtime_settings_only(&home, &settings, &ctx)
        .unwrap();
    assert_eq!(touched, vec![codex_dir.join("config.toml")]);

    let toml = fs::read_to_string(codex_dir.join("config.toml")).unwrap();
    assert!(toml.contains("model = \"gpt-5.1-codex\""));
    assert!(toml.contains("model_reasoning_effort = \"xhigh\""));
    assert!(toml.contains("default_subagent_model = \"gpt-5.1-codex-mini\""));
    assert!(toml.contains("default_subagent_reasoning_effort = \"minimal\""));
    assert!(toml.contains("model_auto_compact_token_limit = 200000"));
    // Sibling [agents.web_researcher] must survive untouched.
    assert!(toml.contains("[agents.web_researcher]"));
    assert!(toml.contains("model = \"keep-me\""));

    // AT2 red line: auth.json stays byte- and mtime-identical.
    assert_eq!(auth_before, stamp(&codex_dir.join("auth.json")));

    // Unset settings clear the managed slots but keep sibling tables.
    let cleared = ProfileRuntimeSettings::default();
    CodexProvider
        .apply_runtime_settings_only(&home, &cleared, &ctx)
        .unwrap();
    let toml = fs::read_to_string(codex_dir.join("config.toml")).unwrap();
    assert!(toml.contains("model = \"gpt-5.1-codex\""));
    assert!(!toml.contains("model_reasoning_effort"));
    assert!(!toml.contains("default_subagent_model"));
    assert!(!toml.contains("default_subagent_reasoning_effort"));
    assert!(!toml.contains("model_auto_compact_token_limit"));
    assert!(toml.contains("[agents.web_researcher]"));

    // Fresh home without settings produces no config.toml at all.
    let fresh = tempdir().unwrap();
    CodexProvider
        .apply_runtime_settings_only(
            fresh.path(),
            &ProfileRuntimeSettings::default(),
            &ctx,
        )
        .unwrap();
    assert!(!fresh.path().join(".codex").join("config.toml").exists());
    assert!(!fresh.path().join(".codex").join("auth.json").exists());
}

#[test]
fn codex_runtime_settings_third_party_global_and_per_model_thinking_are_exclusive() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let codex_dir = home.join(".codex");
    fs::create_dir_all(&codex_dir).unwrap();
    fs::write(
        codex_dir.join("config.toml"),
        "model = \"gpt-5.1-codex\"\nmodel_reasoning_effort = \"low\"\n",
    )
    .unwrap();
    fs::write(
        codex_dir.join("agent-panel-model-catalog.json"),
        r#"{"models":[{"slug":"gpt-5.1-codex","default_reasoning_level":"low"},{"slug":"gpt-5-codex","default_reasoning_level":"high"}]}"#,
    )
    .unwrap();
    let ctx = RuntimeApplyContext {
        is_third_party_api: true,
        provider_id: None,
        model_windows: HashMap::new(),
        ..Default::default()
    };
    let catalog = || {
        serde_json::from_str::<Value>(
            &fs::read_to_string(codex_dir.join("agent-panel-model-catalog.json")).unwrap(),
        )
        .unwrap()
    };

    // Global effort wins even when per-model levels are supplied: the
    // catalog levels are cleared so Codex cannot apply a contradictory
    // per-model default behind the global key.
    let global = ProfileRuntimeSettings {
        default_thinking_level: Some("high".into()),
        model_thinking_levels: HashMap::from([
            ("gpt-5.1-codex".to_string(), "xhigh".to_string()),
            ("gpt-5-codex".to_string(), "low".to_string()),
        ]),
        ..Default::default()
    };
    CodexProvider
        .apply_runtime_settings_only(&home, &global, &ctx)
        .unwrap();
    let toml = fs::read_to_string(codex_dir.join("config.toml")).unwrap();
    assert!(toml.contains("model_reasoning_effort = \"high\""));
    let doc = catalog();
    assert!(doc["models"][0].get("default_reasoning_level").is_none());
    assert!(doc["models"][1].get("default_reasoning_level").is_none());

    // No global effort: the global key is removed and the per-model
    // levels are written into the catalog. A slug dropped back to
    // "follow global" loses its stale level.
    let per_model = ProfileRuntimeSettings {
        model_thinking_levels: HashMap::from([
            ("gpt-5.1-codex".to_string(), "xhigh".to_string()),
        ]),
        ..Default::default()
    };
    CodexProvider
        .apply_runtime_settings_only(&home, &per_model, &ctx)
        .unwrap();
    let toml = fs::read_to_string(codex_dir.join("config.toml")).unwrap();
    assert!(!toml.contains("model_reasoning_effort"));
    let doc = catalog();
    assert_eq!(doc["models"][0]["default_reasoning_level"], "xhigh");
    assert!(doc["models"][1].get("default_reasoning_level").is_none());
}

#[test]
fn codex_runtime_settings_official_never_writes_per_model_catalog_fields() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let codex_dir = home.join(".codex");
    fs::create_dir_all(&codex_dir).unwrap();
    fs::write(codex_dir.join("config.toml"), "model = \"gpt-5.1-codex\"\n").unwrap();
    let catalog_path = codex_dir.join("agent-panel-model-catalog.json");
    fs::write(
        &catalog_path,
        r#"{"models":[{"slug":"gpt-5.1-codex","default_reasoning_level":"low","auto_compact_token_limit":150000},{"slug":"gpt-5-codex"}]}"#,
    )
    .unwrap();
    let before = file_stamp(&catalog_path);

    let settings = ProfileRuntimeSettings {
        model_thinking_levels: HashMap::from([
            ("gpt-5.1-codex".to_string(), "xhigh".to_string()),
            ("gpt-5-codex".to_string(), "high".to_string()),
        ]),
        model_compact_overrides: HashMap::from([
            ("gpt-5.1-codex".to_string(), 200_000),
            ("gpt-5-codex".to_string(), 100_000),
        ]),
        ..Default::default()
    };
    let ctx = RuntimeApplyContext {
        is_third_party_api: false,
        provider_id: None,
        model_windows: HashMap::new(),
        ..Default::default()
    };
    CodexProvider
        .apply_runtime_settings_only(&home, &settings, &ctx)
        .unwrap();

    // Official card: the catalog (including existing per-model thinking
    // and compact fields) stays byte- and mtime-identical; no new fields
    // are created on the model that had none.
    assert_eq!(file_stamp(&catalog_path), before);
    let doc: Value = serde_json::from_str(&fs::read_to_string(&catalog_path).unwrap()).unwrap();
    assert_eq!(doc["models"][0]["default_reasoning_level"], "low");
    assert_eq!(doc["models"][0]["auto_compact_token_limit"], 150_000);
    assert!(doc["models"][1].get("default_reasoning_level").is_none());
    assert!(doc["models"][1].get("auto_compact_token_limit").is_none());
}

#[test]
fn codex_runtime_settings_updates_existing_catalog_and_official_cleanup() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let codex_dir = home.join(".codex");
    fs::create_dir_all(&codex_dir).unwrap();
    fs::write(
        codex_dir.join("config.toml"),
        "model = \"stale-third-party\"\n\n[agents]\ndefault_subagent_model = \"stale-sub\"\n\n[agents.web_researcher]\nmodel = \"keep\"\n",
    )
    .unwrap();
    fs::write(
        codex_dir.join("agent-panel-model-catalog.json"),
        r#"{"models":[{"slug":"gpt-5.1-codex","default_reasoning_level":"low"},{"slug":"gpt-5-codex","default_reasoning_level":"low"}]}"#,
    )
    .unwrap();

    // Catalog exists: per-model thinking / compact overrides update entries.
    let settings = ProfileRuntimeSettings {
        model_thinking_levels: HashMap::from([("gpt-5.1-codex".to_string(), "high".to_string())]),
        model_compact_overrides: HashMap::from([("gpt-5-codex".to_string(), 150_000)]),
        ..Default::default()
    };
    let ctx_third = RuntimeApplyContext {
        is_third_party_api: true,
        provider_id: None,
        model_windows: HashMap::new(),
        ..Default::default()
    };
    CodexProvider
        .apply_runtime_settings_only(&home, &settings, &ctx_third)
        .unwrap();
    let catalog: Value = serde_json::from_str(
        &fs::read_to_string(codex_dir.join("agent-panel-model-catalog.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(catalog["models"][0]["default_reasoning_level"], "high");
    assert_eq!(catalog["models"][1]["auto_compact_token_limit"], 150_000);
    // 写/删 semantics: the top-level `model` stays for a third-party
    // profile (no None-delete), but the [agents] subagent slot is cleared
    // when the setting is unset (contract: 写/删 default_subagent_model).
    let toml = fs::read_to_string(codex_dir.join("config.toml")).unwrap();
    assert!(toml.contains("model = \"stale-third-party\""));
    assert!(!toml.contains("default_subagent_model"));
    assert!(toml.contains("[agents.web_researcher]"));

    // Official OAuth profile with no model settings: stale third-party
    // model keys are cleaned up; invalid effort values in the catalog are
    // ignored; the sibling [agents.web_researcher] table survives.
    let cleared = ProfileRuntimeSettings {
        model_thinking_levels: HashMap::from([
            ("gpt-5.1-codex".to_string(), "turbo".to_string()),
        ]),
        ..Default::default()
    };
    let ctx_official = RuntimeApplyContext {
        is_third_party_api: false,
        provider_id: None,
        model_windows: HashMap::new(),
        ..Default::default()
    };
    CodexProvider
        .apply_runtime_settings_only(&home, &cleared, &ctx_official)
        .unwrap();
    let toml = fs::read_to_string(codex_dir.join("config.toml")).unwrap();
    assert!(!toml.contains("model = \"stale-third-party\""));
    assert!(!toml.contains("default_subagent_model"));
    assert!(toml.contains("[agents.web_researcher]"));
    let catalog: Value = serde_json::from_str(
        &fs::read_to_string(codex_dir.join("agent-panel-model-catalog.json")).unwrap(),
    )
    .unwrap();
    // "turbo" is outside the whitelist: catalog entry unchanged.
    assert_eq!(catalog["models"][0]["default_reasoning_level"], "high");
    assert_eq!(catalog["models"][1]["auto_compact_token_limit"], 150_000);
    // auth.json untouched by both passes (still absent here).
    assert!(!codex_dir.join("auth.json").exists());
}

#[test]
fn codex_runtime_settings_catalog_clears_stale_default_reasoning_level() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let codex_dir = home.join(".codex");
    fs::create_dir_all(&codex_dir).unwrap();
    fs::write(codex_dir.join("config.toml"), "model = \"keep\"\n").unwrap();
    fs::write(
        codex_dir.join("agent-panel-model-catalog.json"),
        r#"{"models":[{"slug":"gpt-5.1-codex","default_reasoning_level":"low"},{"slug":"gpt-5-codex","default_reasoning_level":"low"}]}"#,
    )
    .unwrap();
    let ctx = RuntimeApplyContext {
        is_third_party_api: true,
        provider_id: None,
        model_windows: HashMap::new(),
        ..Default::default()
    };

    // gpt-5-codex was dropped back to "follow global": its stale
    // per-model reasoning level must not linger in the catalog.
    let settings = ProfileRuntimeSettings {
        model_thinking_levels: HashMap::from([
            ("gpt-5.1-codex".to_string(), "xhigh".to_string()),
        ]),
        ..Default::default()
    };
    CodexProvider
        .apply_runtime_settings_only(&home, &settings, &ctx)
        .unwrap();
    let catalog: Value = serde_json::from_str(
        &fs::read_to_string(codex_dir.join("agent-panel-model-catalog.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(catalog["models"][0]["default_reasoning_level"], "xhigh");
    assert!(catalog["models"][1].get("default_reasoning_level").is_none());

    // A slug still present in the snapshot but carrying a non-whitelisted
    // value keeps its existing entry (no removal), matching the official
    // cleanup semantics locked by
    // codex_runtime_settings_updates_existing_catalog_and_official_cleanup.
    let bogus = ProfileRuntimeSettings {
        model_thinking_levels: HashMap::from([
            ("gpt-5.1-codex".to_string(), "turbo".to_string()),
        ]),
        ..Default::default()
    };
    CodexProvider
        .apply_runtime_settings_only(&home, &bogus, &ctx)
        .unwrap();
    let catalog: Value = serde_json::from_str(
        &fs::read_to_string(codex_dir.join("agent-panel-model-catalog.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(catalog["models"][0]["default_reasoning_level"], "xhigh");
    assert!(catalog["models"][1].get("default_reasoning_level").is_none());
}

#[test]
fn codex_runtime_settings_third_party_clears_stale_auto_compact_limit() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let codex_dir = home.join(".codex");
    fs::create_dir_all(&codex_dir).unwrap();
    fs::write(codex_dir.join("config.toml"), "model = \"keep\"\n").unwrap();
    fs::write(
        codex_dir.join("agent-panel-model-catalog.json"),
        r#"{"models":[{"slug":"gpt-5.1-codex","auto_compact_token_limit":999999},{"slug":"gpt-5-codex","auto_compact_token_limit":150000}]}"#,
    )
    .unwrap();
    let ctx = RuntimeApplyContext {
        is_third_party_api: true,
        provider_id: None,
        model_windows: HashMap::new(),
        ..Default::default()
    };

    // Third-party API profile: a slug absent from model_compact_overrides
    // loses its stale per-model limit; a slug still managed gets its
    // value updated.
    let settings = ProfileRuntimeSettings {
        model_compact_overrides: HashMap::from([("gpt-5-codex".to_string(), 120_000)]),
        ..Default::default()
    };
    CodexProvider
        .apply_runtime_settings_only(&home, &settings, &ctx)
        .unwrap();
    let catalog: Value = serde_json::from_str(
        &fs::read_to_string(codex_dir.join("agent-panel-model-catalog.json")).unwrap(),
    )
    .unwrap();
    assert!(catalog["models"][0].get("auto_compact_token_limit").is_none());
    assert_eq!(catalog["models"][1]["auto_compact_token_limit"], 120_000);

    // Fully clearing model_compact_overrides strips every stale per-model
    // limit on a third-party profile.
    CodexProvider
        .apply_runtime_settings_only(&home, &ProfileRuntimeSettings::default(), &ctx)
        .unwrap();
    let catalog: Value = serde_json::from_str(
        &fs::read_to_string(codex_dir.join("agent-panel-model-catalog.json")).unwrap(),
    )
    .unwrap();
    assert!(catalog["models"][0].get("auto_compact_token_limit").is_none());
    assert!(catalog["models"][1].get("auto_compact_token_limit").is_none());
}

#[test]
fn codex_runtime_settings_enabled_models_rebuilds_catalog_in_place() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let codex_dir = home.join(".codex");
    fs::create_dir_all(&codex_dir).unwrap();
    fs::write(codex_dir.join("config.toml"), "model = \"keep\"\n").unwrap();
    fs::write(
        codex_dir.join("agent-panel-model-catalog.json"),
        r#"{"models":[{"slug":"gpt-5.1-codex","display_name":"GPT-5.1 Codex","context_window":400000,"input_modalities":["text","image"],"supported_reasoning_levels":[{"effort":"high"}],"supports_parallel_tool_calls":false},{"slug":"gpt-5-codex","display_name":"GPT-5 Codex","context_window":272000}]}"#,
    )
    .unwrap();
    let ctx = RuntimeApplyContext {
        is_third_party_api: true,
        provider_id: None,
        model_windows: HashMap::new(),
        ..Default::default()
    };
    let enabled = |ids: &[(&str, Option<&str>, Option<u64>)]| {
        Some(
            ids.iter()
                .map(|(id, name, window)| RuntimeModelOption {
                    id: id.to_string(),
                    name: name.map(str::to_string),
                    context_window: *window,
                    reasoning_levels: None,
                })
                .collect::<Vec<_>>(),
        )
    };

    // Add a third model and keep the two existing ones, in snapshot order.
    // Existing entries keep their full original object; the new id gets a
    // canonical entry (display_name / context_window / full ladder).
    let add_third = ProfileRuntimeSettings {
        enabled_models: enabled(&[
            ("gpt-5.1-codex", None, None),
            ("brand-new-model", Some("Brand New"), Some(250_000)),
            ("gpt-5-codex", None, None),
        ]),
        ..Default::default()
    };
    CodexProvider
        .apply_runtime_settings_only(&home, &add_third, &ctx)
        .unwrap();
    let catalog: Value = serde_json::from_str(
        &fs::read_to_string(codex_dir.join("agent-panel-model-catalog.json")).unwrap(),
    )
    .unwrap();
    let models = catalog["models"].as_array().unwrap();
    assert_eq!(models.len(), 3);
    assert_eq!(models[0]["slug"], "gpt-5.1-codex");
    // Original entry preserved verbatim (modalities / ladder / parallel).
    assert_eq!(models[0]["input_modalities"], serde_json::json!(["text", "image"]));
    assert_eq!(
        models[0]["supported_reasoning_levels"],
        serde_json::json!([{ "effort": "high" }])
    );
    assert_eq!(models[0]["supports_parallel_tool_calls"], false);
    assert_eq!(models[0]["context_window"], 400_000);
    // Snapshot order wins: brand-new-model sits at index 1.
    assert_eq!(models[1]["slug"], "brand-new-model");
    assert_eq!(models[1]["display_name"], "Brand New");
    assert_eq!(models[1]["context_window"], 250_000);
    assert_eq!(models[1]["priority"], 1001);
    assert!(models[1]["supported_reasoning_levels"].as_array().unwrap().len() > 1);
    assert_eq!(models[2]["slug"], "gpt-5-codex");
    assert_eq!(models[2]["context_window"], 272_000);

    // Drop gpt-5-codex: the rebuild removes it while the survivors keep
    // their entries, and the trailing per-slug override pass still runs.
    let drop_old = ProfileRuntimeSettings {
        enabled_models: enabled(&[
            ("gpt-5.1-codex", None, None),
            ("brand-new-model", None, None),
        ]),
        model_thinking_levels: HashMap::from([
            ("brand-new-model".to_string(), "xhigh".to_string()),
        ]),
        ..Default::default()
    };
    CodexProvider
        .apply_runtime_settings_only(&home, &drop_old, &ctx)
        .unwrap();
    let catalog: Value = serde_json::from_str(
        &fs::read_to_string(codex_dir.join("agent-panel-model-catalog.json")).unwrap(),
    )
    .unwrap();
    let models = catalog["models"].as_array().unwrap();
    assert_eq!(models.len(), 2);
    assert_eq!(models[0]["slug"], "gpt-5.1-codex");
    assert_eq!(models[1]["slug"], "brand-new-model");
    assert_eq!(models[1]["default_reasoning_level"], "xhigh");

    // `enabled_models: None` keeps stage-027 behavior: no rebuild, no
    // add-back of the removed slug (existing catalog stays as-is).
    CodexProvider
        .apply_runtime_settings_only(&home, &ProfileRuntimeSettings::default(), &ctx)
        .unwrap();
    let catalog: Value = serde_json::from_str(
        &fs::read_to_string(codex_dir.join("agent-panel-model-catalog.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(catalog["models"].as_array().unwrap().len(), 2);

    // The rebuild is third-party-gated: an official OAuth profile with an
    // enabled_models snapshot must not touch the catalog shape.
    fs::write(
        codex_dir.join("agent-panel-model-catalog.json"),
        r#"{"models":[{"slug":"gpt-5.1-codex"},{"slug":"gpt-5-codex"}]}"#,
    )
    .unwrap();
    let ctx_official = RuntimeApplyContext {
        is_third_party_api: false,
        provider_id: None,
        model_windows: HashMap::new(),
        ..Default::default()
    };
    let official = ProfileRuntimeSettings {
        enabled_models: enabled(&[
            ("gpt-5.1-codex", None, None),
            ("gpt-5-codex", None, None),
            ("brand-new-model", None, None),
        ]),
        ..Default::default()
    };
    CodexProvider
        .apply_runtime_settings_only(&home, &official, &ctx_official)
        .unwrap();
    let catalog: Value = serde_json::from_str(
        &fs::read_to_string(codex_dir.join("agent-panel-model-catalog.json")).unwrap(),
    )
    .unwrap();
    let slugs: Vec<&str> = catalog["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["slug"].as_str().unwrap())
        .collect();
    assert_eq!(slugs, vec!["gpt-5.1-codex", "gpt-5-codex"]);
    // auth.json is never touched by the config channel.
    assert!(!codex_dir.join("auth.json").exists());
}

#[test]
fn codex_third_party_api_key_clears_stale_env_key_and_defaults_requires_openai_auth() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let codex_dir = home.join(".codex");
    fs::create_dir_all(&codex_dir).unwrap();
    // Old config.toml residue: the same provider block still carries the
    // default env_key (and requires_openai_auth) from earlier releases.
    fs::write(
        codex_dir.join("config.toml"),
        "model_provider = \"kimi\"\n\n[model_providers.kimi]\nname = \"kimi\"\nbase_url = \"https://api.kimi.com/coding/v1\"\nwire_api = \"responses\"\nenv_key = \"OPENAI_API_KEY\"\nrequires_openai_auth = true\n",
    )
    .unwrap();

    let payload = SecretPayload {
        api_key: Some("sk-kimi-test-0001".into()),
        base_url: Some("https://api.kimi.com/coding/v1".into()),
        ..Default::default()
    };

    let provider = CodexProvider;
    provider.apply_to_default(&home, &payload).unwrap();

    let doc = fs::read_to_string(codex_dir.join("config.toml"))
        .unwrap()
        .parse::<DocumentMut>()
        .unwrap();
    let p_tbl = doc["model_providers"]["kimi"].as_table().unwrap();
    // Stale default env_key must be removed, not defaulted (I-068: Codex
    // 0.170+ rejects third-party providers carrying env_key).
    assert!(p_tbl.get("env_key").is_none());
    assert_eq!(
        p_tbl["experimental_bearer_token"].as_str(),
        Some("sk-kimi-test-0001")
    );
    assert_eq!(p_tbl["requires_openai_auth"].as_bool(), Some(false));

    // auth.json key-name fallback (OPENAI_API_KEY) stays untouched by this
    // repair (contract red line).
    let auth: Value =
        serde_json::from_str(&fs::read_to_string(codex_dir.join("auth.json")).unwrap())
            .unwrap();
    assert_eq!(auth["OPENAI_API_KEY"], "sk-kimi-test-0001");
}

#[test]
fn codex_explicit_env_key_and_requires_openai_auth_win_over_defaults() {
    // (a) Explicit codexEnvKey: env_key written verbatim, the inline
    // bearer token is REMOVED (I-080 mutual exclusion), and the
    // requires_openai_auth default is NOT injected (default applies only
    // when codexEnvKey is unset).
    let payload = SecretPayload {
        api_key: Some("sk-kimi-explicit-0002".into()),
        base_url: Some("https://api.kimi.com/coding/v1".into()),
        provider_options: HashMap::from([("codexEnvKey".into(), "KIMI_API_KEY".into())]),
        ..Default::default()
    };
    let merged = CodexProvider::merge_config_toml(None, &payload).unwrap();
    let doc = merged.parse::<DocumentMut>().unwrap();
    let p_tbl = doc["model_providers"]["custom"].as_table().unwrap();
    assert_eq!(p_tbl["env_key"].as_str(), Some("KIMI_API_KEY"));
    assert!(p_tbl.get("requires_openai_auth").is_none());
    assert!(p_tbl.get("experimental_bearer_token").is_none());

    // (b) No codexEnvKey + explicit codexRequiresOpenaiAuth = "true": the
    // explicit value wins, stale env_key is still removed, and the inline
    // bearer token is written.
    let existing = "model_provider = \"kimi\"\n\n[model_providers.kimi]\nname = \"kimi\"\nbase_url = \"https://api.kimi.com/coding/v1\"\nenv_key = \"OPENAI_API_KEY\"\n";
    let payload_true = SecretPayload {
        api_key: Some("sk-kimi-explicit-0003".into()),
        base_url: Some("https://api.kimi.com/coding/v1".into()),
        provider_options: HashMap::from([(
            "codexRequiresOpenaiAuth".into(),
            "true".into(),
        )]),
        ..Default::default()
    };
    let merged_true =
        CodexProvider::merge_config_toml(Some(existing), &payload_true).unwrap();
    let doc_true = merged_true.parse::<DocumentMut>().unwrap();
    let p_tbl_true = doc_true["model_providers"]["kimi"].as_table().unwrap();
    assert!(p_tbl_true.get("env_key").is_none());
    assert_eq!(p_tbl_true["requires_openai_auth"].as_bool(), Some(true));
    assert_eq!(
        p_tbl_true["experimental_bearer_token"].as_str(),
        Some("sk-kimi-explicit-0003")
    );
}

#[test]
fn codex_no_api_key_neither_writes_nor_removes_env_key() {
    // No codexEnvKey and no api_key: env_key residue is neither written
    // nor removed, and no requires_openai_auth default is injected.
    let existing = "model_provider = \"kimi\"\n\n[model_providers.kimi]\nname = \"kimi\"\nbase_url = \"https://api.kimi.com/coding/v1\"\nenv_key = \"OPENAI_API_KEY\"\n";
    let payload = SecretPayload {
        base_url: Some("https://api.kimi.com/coding/v1".into()),
        ..Default::default()
    };
    let merged = CodexProvider::merge_config_toml(Some(existing), &payload).unwrap();
    let doc = merged.parse::<DocumentMut>().unwrap();
    let p_tbl = doc["model_providers"]["kimi"].as_table().unwrap();
    assert_eq!(p_tbl["env_key"].as_str(), Some("OPENAI_API_KEY"));
    assert!(p_tbl.get("requires_openai_auth").is_none());
    assert!(p_tbl.get("experimental_bearer_token").is_none());
}

/// I-080：显式 codexEnvKey 时 `env_key` 与 `experimental_bearer_token`
/// 严格互斥 —— 旧卡残留的内联 bearer token 必须被移除而非并存；
/// 无显式 codexEnvKey 时行为不变（env_key 被清、bearer 内联写入）。
#[test]
fn codex_explicit_env_key_removes_stale_bearer_residue() {
    let existing = "model_provider = \"kimi\"\n\n[model_providers.kimi]\nname = \"kimi\"\nbase_url = \"https://api.kimi.com/coding/v1\"\nwire_api = \"responses\"\nenv_key = \"OPENAI_API_KEY\"\nexperimental_bearer_token = \"sk-stale-0001\"\n";
    let payload = SecretPayload {
        api_key: Some("sk-kimi-switch-0002".into()),
        base_url: Some("https://api.kimi.com/coding/v1".into()),
        provider_options: HashMap::from([("codexEnvKey".into(), "KIMI_API_KEY".into())]),
        ..Default::default()
    };
    let merged = CodexProvider::merge_config_toml(Some(existing), &payload).unwrap();
    let doc = merged.parse::<DocumentMut>().unwrap();
    let p_tbl = doc["model_providers"]["kimi"].as_table().unwrap();
    assert_eq!(p_tbl["env_key"].as_str(), Some("KIMI_API_KEY"));
    assert!(p_tbl.get("experimental_bearer_token").is_none(), "stale inline bearer must go");

    // 对照：无显式 codexEnvKey → bearer 内联写入（既有行为不变）。
    let payload_bearer = SecretPayload {
        api_key: Some("sk-kimi-switch-0003".into()),
        base_url: Some("https://api.kimi.com/coding/v1".into()),
        ..Default::default()
    };
    let merged_bearer =
        CodexProvider::merge_config_toml(Some(existing), &payload_bearer).unwrap();
    let doc_bearer = merged_bearer.parse::<DocumentMut>().unwrap();
    let p_tbl_bearer = doc_bearer["model_providers"]["kimi"].as_table().unwrap();
    assert!(p_tbl_bearer.get("env_key").is_none());
    assert_eq!(
        p_tbl_bearer["experimental_bearer_token"].as_str(),
        Some("sk-kimi-switch-0003")
    );
}

/// I-080：每条生成的模型目录对象都是 `base_instructions: ""`（不再覆盖
/// Codex 原生 system prompt）+ `apply_patch_tool_type: "freeform"`。
#[test]
fn codex_catalog_entries_are_freeform_with_empty_base_instructions() {
    let configs = json!([
        { "id": "kimi-k3", "reasoningLevels": ["low", "high"] },
        { "id": "kimi-k3-256k", "contextWindow": 262144, "reasoningLevels": [] }
    ]);
    let payload = SecretPayload {
        api_key: Some("sk-kimi-catalog-0004".into()),
        base_url: Some("https://api.kimi.com/coding/v1".into()),
        provider_options: HashMap::from([(
            "codexModelConfigs".to_string(),
            configs.to_string(),
        )]),
        ..Default::default()
    };
    let bytes = CodexProvider::build_codex_model_catalog_json(&payload).unwrap();
    let catalog: Value = serde_json::from_slice(&bytes).unwrap();
    let models = catalog["models"].as_array().unwrap();
    assert_eq!(models.len(), 2);
    for model in models {
        assert_eq!(model["base_instructions"], "");
        assert_eq!(model["apply_patch_tool_type"], "freeform");
    }
}

/// I-080：Kimi Coding 端点默认 `web_search = "live"`；显式
/// codexWebSearch 仍优先（enabled → 键不落盘）；GLM 厂商默认
/// `disabled` 不回退。
#[test]
fn codex_kimi_coding_defaults_web_search_live_and_explicit_wins() {
    let live = |base_url: &str| {
        let payload = SecretPayload {
            api_key: Some("sk-kimi-search-0005".into()),
            base_url: Some(base_url.into()),
            model: Some("kimi-for-coding".into()),
            ..Default::default()
        };
        CodexProvider::merge_config_toml(None, &payload).unwrap()
    };
    assert!(live("https://api.kimi.com/coding/v1").contains("web_search = \"live\""));
    assert!(live("https://api.kimi.ai/coding/v1").contains("web_search = \"live\""));

    // 显式 codexWebSearch 优先：Kimi 主机上 enabled → 键不落盘。
    let payload_enabled = SecretPayload {
        api_key: Some("sk-kimi-search-0006".into()),
        base_url: Some("https://api.kimi.com/coding/v1".into()),
        provider_options: HashMap::from([("codexWebSearch".into(), "enabled".into())]),
        ..Default::default()
    };
    let merged = CodexProvider::merge_config_toml(None, &payload_enabled).unwrap();
    assert!(!merged.contains("web_search"), "explicit enabled must suppress the default");

    // GLM 厂商默认仍是 disabled（不回退到 live）。
    let payload_glm = SecretPayload {
        api_key: Some("sk-glm-search-0007".into()),
        base_url: Some("https://open.bigmodel.cn/api/v1".into()),
        model: Some("glm-5.3".into()),
        ..Default::default()
    };
    let merged_glm = CodexProvider::merge_config_toml(None, &payload_glm).unwrap();
    assert!(merged_glm.contains("web_search = \"disabled\""));
    assert!(!merged_glm.contains("web_search = \"live\""));
}

/// I-080：生成了 model_catalog_json 且未显式 codexContextWindow 时，
/// 残留的顶层 `model_context_window` 被清除（避免把 256K 模型拉成 1M）；
/// 显式 codexContextWindow 时键保留。
#[test]
fn codex_catalog_clears_stale_top_level_model_context_window() {
    let existing = "model_context_window = 1000000\nmodel_provider = \"kimi\"\n";
    let payload = SecretPayload {
        api_key: Some("sk-kimi-window-0008".into()),
        base_url: Some("https://api.kimi.com/coding/v1".into()),
        provider_options: HashMap::from([(
            "codexModelConfigs".to_string(),
            json!([{ "id": "kimi-k3-256k", "contextWindow": 262144 }]).to_string(),
        )]),
        ..Default::default()
    };
    let merged = CodexProvider::merge_config_toml_with_catalog(
        Some(existing),
        &payload,
        Some(Path::new("/tmp/s053-catalog.json")),
    )
    .unwrap();
    let doc = merged.parse::<DocumentMut>().unwrap();
    assert!(doc.get("model_context_window").is_none());
    assert_eq!(
        doc["model_catalog_json"].as_str(),
        Some("/tmp/s053-catalog.json")
    );

    // 显式 codexContextWindow → 顶层键保留（键不存在时不凭空生成）。
    let payload_explicit = SecretPayload {
        provider_options: HashMap::from([
            (
                "codexModelConfigs".to_string(),
                json!([{ "id": "kimi-k3-256k" }]).to_string(),
            ),
            ("codexContextWindow".to_string(), "1000000".to_string()),
        ]),
        base_url: Some("https://api.kimi.com/coding/v1".into()),
        ..Default::default()
    };
    let merged_keep = CodexProvider::merge_config_toml_with_catalog(
        Some(existing),
        &payload_explicit,
        Some(Path::new("/tmp/s053-catalog.json")),
    )
    .unwrap();
    assert_eq!(
        merged_keep
            .parse::<DocumentMut>()
            .unwrap()
            .get("model_context_window")
            .and_then(|v| v.as_integer()),
        Some(1000000)
    );

    // 无目录生成（catalog_path = None）→ 残留键不被触碰。
    let merged_no_catalog = CodexProvider::merge_config_toml_with_catalog(
        Some(existing),
        &payload,
        None,
    )
    .unwrap();
    assert_eq!(
        merged_no_catalog
            .parse::<DocumentMut>()
            .unwrap()
            .get("model_context_window")
            .and_then(|v| v.as_integer()),
        Some(1000000)
    );
}

/// I-087：假 /proc 单测（零真实进程副作用）——同 `CODEX_HOME` 的
/// `codex app-server --managed-daemon` 命中；`self_pid` 与非 PID 目录跳过。
#[test]
fn find_codex_managed_daemon_pids_matches_same_codex_home_daemon() {
    let tmp = tempdir().unwrap();
    let proc_root = tmp.path().join("proc");
    let target_home = tmp.path().join("instances").join("codex-iso-1");
    fs::create_dir_all(&target_home).unwrap();
    let daemon_dir = proc_root.join("4242");
    fs::create_dir_all(&daemon_dir).unwrap();
    fs::write(
        daemon_dir.join("cmdline"),
        b"/usr/local/bin/codex\0app-server\0--managed-daemon\0",
    )
    .unwrap();
    fs::write(
        daemon_dir.join("environ"),
        format!("PATH=/usr/bin\0CODEX_HOME={}\0", target_home.display()).as_bytes(),
    )
    .unwrap();

    let self_pid = std::process::id();
    let self_dir = proc_root.join(self_pid.to_string());
    fs::create_dir_all(&self_dir).unwrap();
    fs::write(self_dir.join("cmdline"), b"codex\0app-server\0--managed-daemon\0").unwrap();
    fs::write(
        self_dir.join("environ"),
        format!("CODEX_HOME={}\0", target_home.display()).as_bytes(),
    )
    .unwrap();
    // 非 PID 目录一律忽略
    fs::write(proc_root.join("notapid"), b"").unwrap();

    let default_home = tmp.path().join("home").join(".codex");
    let pids = find_codex_managed_daemon_pids(&proc_root, &target_home, &default_home, self_pid);
    assert_eq!(
        pids,
        vec![4242],
        "仅命中同 CODEX_HOME 的 managed-daemon，self_pid 必须跳过"
    );
}

/// I-087：交互式 `codex`（无 `app-server --managed-daemon` 参数）与缺失任
/// 一 token 的变体一律不匹配，绝不误伤交互式主会话。
#[test]
fn find_codex_managed_daemon_pids_skips_interactive_codex() {
    let tmp = tempdir().unwrap();
    let proc_root = tmp.path().join("proc");
    fs::create_dir_all(&proc_root).unwrap();
    let target_home = tmp.path().join("home").join(".codex");
    fs::create_dir_all(&target_home).unwrap();
    for (pid, cmdline) in [
        (4310u32, &b"codex\0"[..]),
        (4311, &b"codex\0--resume\0sess-1\0"[..]),
        (4312, &b"/usr/local/bin/codex\0app-server\0"[..]),
        (4313, &b"/usr/local/bin/codex\0--managed-daemon\0"[..]),
        (4314, &b"codexmancer\0app-server\0--managed-daemon\0"[..]),
    ] {
        let dir = proc_root.join(pid.to_string());
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("cmdline"), cmdline).unwrap();
    }
    let pids = find_codex_managed_daemon_pids(
        &proc_root,
        &target_home,
        &target_home,
        std::process::id(),
    );
    assert!(
        pids.is_empty(),
        "交互式 codex 与缺 token 变体一律跳过: {pids:?}"
    );
}

/// I-087：异 `CODEX_HOME` 的 managed-daemon 不命中（绝不误杀其他隔离
/// 目录或宿主机默认目录的 daemon）。
#[test]
fn find_codex_managed_daemon_pids_skips_other_codex_home_daemon() {
    let tmp = tempdir().unwrap();
    let proc_root = tmp.path().join("proc");
    let target_home = tmp.path().join("instances").join("codex-iso-3");
    let other_home = tmp.path().join("instances").join("codex-iso-other");
    fs::create_dir_all(&other_home).unwrap();
    let daemon_dir = proc_root.join("4244");
    fs::create_dir_all(&daemon_dir).unwrap();
    fs::write(
        daemon_dir.join("cmdline"),
        b"codex\0app-server\0--managed-daemon\0",
    )
    .unwrap();
    fs::write(
        daemon_dir.join("environ"),
        format!("CODEX_HOME={}\0", other_home.display()).as_bytes(),
    )
    .unwrap();
    let default_home = tmp.path().join("home").join(".codex");
    let pids = find_codex_managed_daemon_pids(&proc_root, &target_home, &default_home, std::process::id());
    assert!(pids.is_empty(), "异 CODEX_HOME daemon 必须跳过: {pids:?}");
}

/// I-087：未设/空 `CODEX_HOME` 归默认目录（target == default 时命中；
/// target 为隔离目录时绝不误收默认目录 daemon；`self_pid` 跳过）。
#[test]
fn find_codex_managed_daemon_pids_defaults_unset_codex_home_to_default_dir() {
    let tmp = tempdir().unwrap();
    let proc_root = tmp.path().join("proc");
    let default_home = tmp.path().join("home").join(".codex");
    fs::create_dir_all(&default_home).unwrap();
    for (pid, environ) in [
        (4242u32, &b"PATH=/usr/bin\0"[..]),
        (4243, &b"CODEX_HOME=\0PATH=/usr/bin\0"[..]),
    ] {
        let dir = proc_root.join(pid.to_string());
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("cmdline"), b"codex\0app-server\0--managed-daemon\0").unwrap();
        fs::write(dir.join("environ"), environ).unwrap();
    }

    let self_pid = std::process::id();
    let self_dir = proc_root.join(self_pid.to_string());
    fs::create_dir_all(&self_dir).unwrap();
    fs::write(self_dir.join("cmdline"), b"codex\0app-server\0--managed-daemon\0").unwrap();

    // target == default：未设/空 CODEX_HOME 的 daemon 归默认目录命中（self_pid 除外）
    let mut pids =
        find_codex_managed_daemon_pids(&proc_root, &default_home, &default_home, self_pid);
    pids.sort_unstable();
    assert_eq!(
        pids,
        vec![4242, 4243],
        "未设/空 CODEX_HOME 归默认目录，self_pid 跳过"
    );

    // target 为隔离目录：默认目录 daemon 绝不误收
    let iso = tmp.path().join("instances").join("codex-iso-4");
    fs::create_dir_all(&iso).unwrap();
    let pids = find_codex_managed_daemon_pids(&proc_root, &iso, &default_home, self_pid);
    assert!(pids.is_empty(), "默认目录 daemon 绝不误收: {pids:?}");
}

#[test]
fn find_codex_managed_daemon_pids_skips_private_pane_app_server_without_managed_daemon() {
    let tmp = tempdir().unwrap();
    let proc_root = tmp.path().join("proc");
    let target_home = tmp.path().join("codex-home");
    fs::create_dir_all(&target_home).unwrap();

    let priv_dir = proc_root.join("5101");
    fs::create_dir_all(&priv_dir).unwrap();
    fs::write(
        priv_dir.join("cmdline"),
        b"codex\0app-server\0--listen\0unix:///tmp/codex-pane-x/codex.sock\0",
    )
    .unwrap();
    fs::write(
        priv_dir.join("environ"),
        format!("CODEX_HOME={}\0", target_home.display()),
    )
    .unwrap();

    let daemon_dir = proc_root.join("5102");
    fs::create_dir_all(&daemon_dir).unwrap();
    fs::write(
        daemon_dir.join("cmdline"),
        b"codex\0app-server\0--managed-daemon\0",
    )
    .unwrap();
    fs::write(
        daemon_dir.join("environ"),
        format!("CODEX_HOME={}\0", target_home.display()),
    )
    .unwrap();

    let pids = find_codex_managed_daemon_pids(
        &proc_root,
        &target_home,
        &target_home,
        std::process::id(),
    );
    assert_eq!(
        pids,
        vec![5102],
        "私有 pane app-server（无 --managed-daemon）绝不能被当成全局 daemon 误杀"
    );
}
// I-299：会话 config.toml 里宿主 .codex 路径的 hooks.state 键改写为
// 会话目录路径，trusted_hash 原样带过去，宿主键不留；无关条目不动；
// shallow 与 full_copy 两条布局均生效。
#[test]
fn codex_i299_rewrites_host_hooks_state_keys_to_session_dir() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let host_codex = home.join(".codex");
    fs::create_dir_all(&host_codex).unwrap();
    let host_prefix = host_codex.display().to_string();
    let canon_prefix = fs::canonicalize(&host_codex)
        .unwrap()
        .display()
        .to_string();
    let host_config = format!(
        "[hooks.state.\"{host_prefix}/hooks/pre_tool_use.py:pre_tool_use\"]\ntrusted_hash = \"sha256:host-trusted-aaa\"\n\n[hooks.state.\"{canon_prefix}/hooks/session_start.py:session_start\"]\ntrusted_hash = \"sha256:host-trusted-bbb\"\n\n[hooks.state.\"/unrelated/hooks/x.py:x\"]\ntrusted_hash = \"sha256:unrelated-ccc\"\n"
    );
    fs::write(host_codex.join("config.toml"), &host_config).unwrap();

    let payload = SecretPayload {
        api_key: Some("sk-codex-hooks-test".to_string()),
        ..Default::default()
    };

    let inst = tmp.path().join("inst-shallow");
    CodexProvider
        .prepare_isolated_dir(&inst, &home, &payload)
        .unwrap();
    let text = fs::read_to_string(inst.join("config.toml")).unwrap();
    let inst_prefix = inst.display().to_string();
    assert!(
        text.contains(&format!(
            "[hooks.state.\"{inst_prefix}/hooks/pre_tool_use.py:pre_tool_use\"]"
        )),
        "host key must be rewritten to the session dir: {text}"
    );
    assert!(
        text.contains(&format!(
            "[hooks.state.\"{inst_prefix}/hooks/session_start.py:session_start\"]"
        )),
        "canonical host key must be rewritten too: {text}"
    );
    assert!(text.contains("sha256:host-trusted-aaa"), "trusted_hash carried verbatim: {text}");
    assert!(text.contains("sha256:host-trusted-bbb"), "trusted_hash carried verbatim: {text}");
    assert!(
        !text.contains(&format!("hooks.state.\"{host_prefix}/")),
        "host-prefixed key must not remain: {text}"
    );
    if canon_prefix != host_prefix {
        assert!(
            !text.contains(&format!("hooks.state.\"{canon_prefix}/")),
            "canonical host-prefixed key must not remain: {text}"
        );
    }
    assert!(
        text.contains("[hooks.state.\"/unrelated/hooks/x.py:x\"]"),
        "unrelated entries stay untouched: {text}"
    );
    assert_eq!(
        text.matches("hooks.state.").count(),
        3,
        "no entry may be invented for hooks the host never trusted: {text}"
    );
    // 宿主 config.toml 字节不变。
    assert_eq!(
        fs::read_to_string(host_codex.join("config.toml")).unwrap(),
        host_config
    );

    // full_copy 布局（restart 变体）同样改写。
    let inst_full = tmp.path().join("inst-full");
    CodexProvider
        .prepare_isolated_dir_with_options(
            &inst_full,
            &home,
            &payload,
            IsolatedDirOptions { full_copy: true },
        )
        .unwrap();
    let text_full = fs::read_to_string(inst_full.join("config.toml")).unwrap();
    let full_prefix = inst_full.display().to_string();
    assert!(
        text_full.contains(&format!(
            "[hooks.state.\"{full_prefix}/hooks/pre_tool_use.py:pre_tool_use\"]"
        )),
        "{text_full}"
    );
    assert!(text_full.contains("sha256:host-trusted-aaa"), "{text_full}");
    assert!(
        !text_full.contains(&format!("hooks.state.\"{host_prefix}/")),
        "{text_full}"
    );
}

// I-299：宿主从未信任过任何 hook（无 hooks.state）→ 会话文件不凭空新增，
// 也不自算任何 trusted_hash。
#[test]
fn codex_i299_host_without_trusted_hooks_adds_nothing() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let host_codex = home.join(".codex");
    fs::create_dir_all(&host_codex).unwrap();
    fs::write(host_codex.join("config.toml"), "model = \"gpt-host\"\n").unwrap();
    let payload = SecretPayload {
        api_key: Some("sk-codex-no-hooks".to_string()),
        ..Default::default()
    };
    let inst = tmp.path().join("inst");
    CodexProvider
        .prepare_isolated_dir(&inst, &home, &payload)
        .unwrap();
    let text = fs::read_to_string(inst.join("config.toml")).unwrap();
    assert!(!text.contains("hooks.state"), "no trusted_hash may be invented: {text}");
    assert!(!text.contains("trusted_hash"), "{text}");
}

// D-110/I-405：共享副本 config.toml 的 hooks.state 经原地改写助手指向副本自身路径；
// 改写后再次同步（apply_to_dir）不冲掉副本自有条目（项目信任），hooks 键保持副本路径。
#[test]
fn codex_d110_replica_hooks_keys_rewritten_and_own_entries_survive_resync() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let host_codex = home.join(".codex");
    fs::create_dir_all(&host_codex).unwrap();
    let host_prefix = host_codex.display().to_string();
    let replica = tmp.path().join("account-api");
    fs::create_dir_all(&replica).unwrap();
    fs::write(
        replica.join("config.toml"),
        format!(
            "[hooks.state.\"{host_prefix}/hooks.json:pre_tool_use:0:0\"]\ntrusted_hash = \"sha256:host-aaa\"\n\n[projects.\"/tmp/c941-own\"]\ntrust_level = \"trusted\"\n"
        ),
    )
    .unwrap();
    let changed = CodexProvider::rewrite_hooks_state_in_config_file(
        &replica.join("config.toml"),
        &host_codex,
        &replica,
    )
    .unwrap();
    assert!(changed, "host-prefix hooks keys must be rewritten");
    let text = fs::read_to_string(replica.join("config.toml")).unwrap();
    let replica_prefix = replica.display().to_string();
    assert!(
        text.contains(&format!(
            "[hooks.state.\"{replica_prefix}/hooks.json:pre_tool_use:0:0\"]"
        )),
        "hooks key must point at replica itself: {text}"
    );
    assert!(text.contains("sha256:host-aaa"), "trusted_hash preserved: {text}");
    assert!(!text.contains(&format!("hooks.state.\"{host_prefix}/")), "host key gone: {text}");
    let bytes_after_rewrite = fs::read(replica.join("config.toml")).unwrap();
    let changed2 = CodexProvider::rewrite_hooks_state_in_config_file(
        &replica.join("config.toml"),
        &host_codex,
        &replica,
    )
    .unwrap();
    assert!(!changed2, "second rewrite must be a no-op");
    assert_eq!(fs::read(replica.join("config.toml")).unwrap(), bytes_after_rewrite);

    // 再次同步（apply_to_dir，如切卡/改模型）：自有项目信任不被冲掉，hooks 键不回退宿主路径。
    let payload = SecretPayload {
        api_key: Some("sk-codex-d110".to_string()),
        model: Some("gpt-c941".to_string()),
        ..Default::default()
    };
    CodexProvider
        .apply_to_dir(&replica, &payload, Path::new(""))
        .unwrap();
    let text2 = fs::read_to_string(replica.join("config.toml")).unwrap();
    assert!(text2.contains("[projects.\"/tmp/c941-own\"]"), "own project trust survives resync: {text2}");
    assert!(text2.contains("gpt-c941"), "panel model key applied: {text2}");
    assert!(
        text2.contains(&format!(
            "[hooks.state.\"{replica_prefix}/hooks.json:pre_tool_use:0:0\"]"
        )),
        "hooks key stays replica-prefixed after resync: {text2}"
    );
    assert!(!text2.contains(&format!("hooks.state.\"{host_prefix}/")), "host key must not return: {text2}");
}

// C943/D-110 测试③：面板改模型后副本 config.toml 除负责键（model）外字节不变
// （注释与自有项目信任段逐字节保留）。
#[test]
fn codex_d110_model_change_preserves_unrelated_bytes() {
    let tmp = tempdir().unwrap();
    let replica = tmp.path().join("account-api");
    fs::create_dir_all(&replica).unwrap();
    let before = "# c941-marker-comment keep-me\nmodel = \"old-model\"\n\n[projects.\"/tmp/c941-own\"]\ntrust_level = \"trusted\"\n";
    fs::write(replica.join("config.toml"), before).unwrap();
    let payload = SecretPayload {
        api_key: Some("sk-codex-bytes".to_string()),
        model: Some("new-model".to_string()),
        ..Default::default()
    };
    CodexProvider
        .apply_to_dir(&replica, &payload, Path::new(""))
        .unwrap();
    let after = fs::read_to_string(replica.join("config.toml")).unwrap();
    assert!(after.contains("# c941-marker-comment keep-me"), "comment byte-preserved: {after}");
    assert!(
        after.contains("[projects.\"/tmp/c941-own\"]\ntrust_level = \"trusted\""),
        "own project block byte-preserved: {after}"
    );
    assert!(after.contains("model = \"new-model\""), "panel model key applied: {after}");
    assert!(!after.contains("old-model"), "old model replaced: {after}");
}

// I-299 纯函数：路径边界（.codex2 不误命中）、原样保留表格值。
#[test]
fn codex_i299_rewrite_respects_path_boundary() {
    let tmp = tempdir().unwrap();
    let host_codex = tmp.path().join("home/.codex");
    fs::create_dir_all(&host_codex).unwrap();
    let host_prefix = host_codex.display().to_string();
    let toml = format!(
        "[hooks.state.\"{host_prefix}2/hooks/sneaky.py:sneaky\"]\ntrusted_hash = \"sha256:sneaky\"\n\n[hooks.state.\"{host_prefix}/hooks/ok.py:ok\"]\ntrusted_hash = \"sha256:ok-hash\"\n"
    );
    let inst = tmp.path().join("inst");
    let out = CodexProvider::rewrite_hooks_state_prefixes_for_session(
        &toml,
        &host_codex,
        &inst,
    )
    .unwrap();
    assert!(out.contains(&format!("{host_prefix}2/hooks/sneaky.py:sneaky")), "{out}");
    assert!(
        out.contains(&format!(
            "[hooks.state.\"{}/hooks/ok.py:ok\"]",
            inst.display()
        )),
        "{out}"
    );
    assert!(out.contains("sha256:ok-hash"), "{out}");
}

/// D-017 S3：零拷贝卡 prepare_isolated_dir 只回 CODEX_HOME/BYPASS 目录环境、
/// 绝不拷 auth.json/config.toml 进 instances/，并确保固定账号目录骨架。
#[test]
fn codex_zero_copy_prepare_returns_account_dir_env_without_copying_secrets() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let codex_dir = home.join(".codex");
    fs::create_dir_all(&codex_dir).unwrap();
    fs::write(
        codex_dir.join("auth.json"),
        r#"{"tokens":{"access_token":"secret-access"}}"#,
    )
    .unwrap();
    let account_dir = tmp.path().join("accounts").join("codex-sub");

    let payload = SecretPayload {
        extra_env: HashMap::from([(
            crate::account_dirs::ACCOUNT_DIR_ENV.to_string(),
            account_dir.display().to_string(),
        )]),
        ..Default::default()
    };
    let inst_dir = tmp.path().join("inst");
    let env = CodexProvider
        .prepare_isolated_dir(&inst_dir, &home, &payload)
        .unwrap();

    assert_eq!(
        env.get("CODEX_HOME").map(String::as_str),
        Some(account_dir.to_str().unwrap()),
    );
    assert_eq!(env.get("CODEX_SHIM_BYPASS").map(String::as_str), Some("1"));
    assert!(account_dir.is_dir(), "固定账号目录骨架必须已确保");
    // 零拷贝红线：instances/ 内绝不能有任何凭据/配置拷贝。
    assert!(!inst_dir.join("auth.json").exists());
    assert!(!inst_dir.join("config.toml").exists());
}

/// D-017 S3：check_payload 只读检查账号目录 auth.json 登录态（零网络）；
/// 缺失时给出「待原生 CLI 登录」引导。
#[test]
fn codex_zero_copy_check_reads_account_dir_auth_readonly() {
    let tmp = tempdir().unwrap();
    let account_dir = tmp.path().join("codex-sub");
    fs::create_dir_all(&account_dir).unwrap();
    let payload_with = || SecretPayload {
        extra_env: HashMap::from([(
            crate::account_dirs::ACCOUNT_DIR_ENV.to_string(),
            account_dir.display().to_string(),
        )]),
        ..Default::default()
    };

    let pending = CodexProvider.check_payload(&payload_with());
    assert!(!pending.ok);
    assert!(
        pending.message.contains("待原生 CLI 登录"),
        "{}",
        pending.message
    );

    fs::write(
        account_dir.join("auth.json"),
        r#"{"tokens":{"access_token":"tok","refresh_token":"rt"}}"#,
    )
    .unwrap();
    let ok = CodexProvider.check_payload(&payload_with());
    assert!(ok.ok);
    assert_eq!(ok.status, "valid");
    assert_eq!(
        ok.details.get("accountDir").map(String::as_str),
        Some(account_dir.to_str().unwrap())
    );
}
/// S3 返工项 2：宿主默认哨兵卡 check_payload_with_home 沿面板 user_home
/// 只读检查 `~/.codex/auth.json`（绝不猜进程 HOME）。
#[test]
fn codex_check_with_home_resolves_host_default_sentinel() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let sentinel_payload = || SecretPayload {
        extra_env: HashMap::from([(
            crate::account_dirs::ACCOUNT_DIR_ENV.to_string(),
            crate::account_dirs::HOST_DEFAULT_DIR_SENTINEL.to_string(),
        )]),
        ..Default::default()
    };

    let pending = CodexProvider.check_payload_with_home(&sentinel_payload(), &home);
    assert!(!pending.ok);
    assert!(
        pending.message.contains("待原生 CLI 登录"),
        "{}",
        pending.message
    );

    fs::create_dir_all(home.join(".codex")).unwrap();
    fs::write(
        home.join(".codex").join("auth.json"),
        r#"{"tokens":{"access_token":"tok"}}"#,
    )
    .unwrap();
    let ok = CodexProvider.check_payload_with_home(&sentinel_payload(), &home);
    assert!(ok.ok);
    assert_eq!(ok.status, "valid");
    assert_eq!(
        ok.details.get("accountDir").map(String::as_str),
        Some(home.join(".codex").to_str().unwrap())
    );
}

/// Stage-062 (I-099) S4 wiring primitive: `apply_runtime_settings_to_dir`
/// targets `<dir>/config.toml`, returns false and creates nothing when
/// nothing changes, returns true and writes the config when a setting
/// lands; `auth.json` stays untouched and the daemon cleanup is a no-op
/// under test builds.
#[test]
fn codex_apply_runtime_settings_to_dir_targets_dir_config_toml() {
    let tmp = tempdir().unwrap();
    let ctx = RuntimeApplyContext {
        is_third_party_api: true,
        provider_id: None,
        model_windows: HashMap::new(),
        ..Default::default()
    };

    // Nothing to change, no file: Ok(false), nothing created.
    let empty_dir = tmp.path().join("empty");
    fs::create_dir_all(&empty_dir).unwrap();
    let changed = CodexProvider::apply_runtime_settings_to_dir(
        &empty_dir,
        &ProfileRuntimeSettings::default(),
        &ctx,
        Path::new(""),
    )
    .unwrap();
    assert!(!changed);
    assert!(!empty_dir.join("config.toml").exists());

    // A setting lands: written into `<dir>/config.toml`; auth.json is
    // byte-identical; daemon cleanup is inert under test builds.
    let dir = tmp.path().join("acct");
    fs::create_dir_all(&dir).unwrap();
    let auth_bytes = br#"{"tokens":{"access_token":"tok"}}"#;
    fs::write(dir.join("auth.json"), auth_bytes).unwrap();
    let changed = CodexProvider::apply_runtime_settings_to_dir(
        &dir,
        &ProfileRuntimeSettings {
            subagent_model: Some("gpt-5.2".into()),
            subagent_thinking_level: Some("high".into()),
            ..Default::default()
        },
        &ctx,
        Path::new(""),
    )
    .unwrap();
    assert!(changed);
    let doc = fs::read_to_string(dir.join("config.toml"))
        .unwrap()
        .parse::<DocumentMut>()
        .unwrap();
    let agents = doc["agents"].as_table().unwrap();
    assert_eq!(agents["default_subagent_model"].as_str(), Some("gpt-5.2"));
    assert_eq!(
        agents["default_subagent_reasoning_effort"].as_str(),
        Some("high")
    );
    assert_eq!(fs::read(dir.join("auth.json")).unwrap(), auth_bytes);
}

/// D-021：`apply_to_dir` 只写目标目录（宿主默认或共享 API 副本目录），
/// 绝不写宿主默认目录；`default_codex_home = Path::new("")` 时绝不误杀
/// 宿主默认 daemon。
#[test]
fn codex_apply_to_dir_targets_dir_and_never_touches_host() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let host_codex = home.join(".codex");
    fs::create_dir_all(&host_codex).unwrap();
    fs::write(
        host_codex.join("auth.json"),
        r#"{"tokens":{"access_token":"oauth-stub"},"auth_mode":"chatgpt"}"#,
    )
    .unwrap();
    fs::write(host_codex.join("config.toml"), "sandbox_mode = \"read-only\"\n").unwrap();
    let host_auth_before = file_stamp(&host_codex.join("auth.json"));
    let host_config_before = file_stamp(&host_codex.join("config.toml"));

    let api_shared = tmp.path().join("data/accounts/codex/api-shared");
    let payload = SecretPayload {
        api_key: Some("test-key-073".into()),
        base_url: Some("https://relay.example.com/v1".into()),
        model: Some("gpt-5-codex".into()),
        ..Default::default()
    };
    let touched = CodexProvider
        .apply_to_dir(&api_shared, &payload, Path::new(""))
        .unwrap();

    // 全部落盘在 api-shared。
    assert!(touched.contains(&api_shared.join("auth.json")));
    assert!(touched.contains(&api_shared.join("config.toml")));
    let auth: Value =
        serde_json::from_str(&fs::read_to_string(api_shared.join("auth.json")).unwrap())
            .unwrap();
    assert_eq!(auth["OPENAI_API_KEY"], "test-key-073");
    let toml_after = fs::read_to_string(api_shared.join("config.toml")).unwrap();
    assert!(toml_after.contains("https://relay.example.com/v1"));
    // 宿主默认目录字节 + mtime 100% 零改动。
    assert_eq!(file_stamp(&host_codex.join("auth.json")), host_auth_before);
    assert_eq!(
        file_stamp(&host_codex.join("config.toml")),
        host_config_before
    );
}

#[test]
fn opencode_go_upgrades_legacy_chat_wire_api_to_responses() {
    let mut provider_options = HashMap::new();
    provider_options.insert("codexModelProvider".into(), "opencode-go".into());
    provider_options.insert("codexWireApi".into(), "chat".into());
    provider_options.insert("presetId".into(), "opencode-go".into());

    let payload = SecretPayload {
        api_key: Some("sk-ocg-0140".into()),
        base_url: Some("https://opencode.ai/zen/go/v1".into()),
        model: Some("deepseek-v4.1-flash".into()),
        provider_options,
        ..Default::default()
    };

    let existing = r#"
[model_providers.opencode_go]
name = "opencode-go"
base_url = "https://opencode.ai/zen/go/v1"
wire_api = "chat"
"#;
    let toml_after = CodexProvider::merge_config_toml(Some(existing), &payload).unwrap();
    let doc = toml_after.parse::<DocumentMut>().unwrap();
    let p_tbl = doc["model_providers"]["opencode_go"]
        .as_table()
        .unwrap();
    assert_eq!(p_tbl["wire_api"].as_str(), Some("responses"));
    assert!(!toml_after.contains(r#"wire_api = "chat""#));
}

fn codex_collect_symlinks(root: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            out.push(path);
        } else if meta.is_dir() {
            codex_collect_symlinks(&path, out);
        }
    }
}

/// Stage-094 (S4a)：API 卡 `full_copy=true` vs `full_copy=false` 对比 ——
/// 会话数据建空、配置实体复制、auth.json 只含卡片自身 key、旧软链安全摘除。
#[test]
fn codex_full_copy_api_card_materializes_config_and_empties_session_data() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let host_codex = home.join(".codex");
    fs::create_dir_all(host_codex.join("sessions")).unwrap();
    fs::create_dir_all(host_codex.join("sqlite")).unwrap();
    fs::create_dir_all(host_codex.join("shell_snapshots")).unwrap();
    fs::create_dir_all(host_codex.join("rules")).unwrap();
    fs::create_dir_all(host_codex.join("skills")).unwrap();
    fs::create_dir_all(host_codex.join("agents")).unwrap();
    fs::write(host_codex.join("sessions").join("rollout-1.jsonl"), "{}\n").unwrap();
    fs::write(host_codex.join("sqlite").join("state.db"), b"db").unwrap();
    fs::write(host_codex.join("shell_snapshots").join("snap.sh"), "#!/bin/sh\n").unwrap();
    fs::write(host_codex.join("history.jsonl"), "host-history\n").unwrap();
    fs::write(host_codex.join("AGENTS.md"), "# host agents\n").unwrap();
    fs::write(host_codex.join("rules").join("rule-a.md"), "rule-body\n").unwrap();
    fs::write(host_codex.join("skills").join("SKILL.md"), "skill-body\n").unwrap();
    fs::write(host_codex.join("agents").join("agent.md"), "agent-body\n").unwrap();
    fs::write(host_codex.join("hooks.json"), "{\"hook\":1}").unwrap();
    fs::write(
        host_codex.join("auth.json"),
        r#"{"tokens":{"access_token":"host-secret"}}"#,
    )
    .unwrap();
    fs::write(host_codex.join("config.toml"), "model = \"host-model\"\n").unwrap();

    let payload = SecretPayload {
        api_key: Some("sk-openai-test".into()),
        ..Default::default()
    };

    // 旧路（full_copy=false）：原有浅软链行为。
    let inst_shallow = tmp.path().join("inst-shallow");
    let shallow_env = CodexProvider
        .prepare_isolated_dir_with_options(
            &inst_shallow,
            &home,
            &payload,
            IsolatedDirOptions { full_copy: false },
        )
        .unwrap();
    assert_eq!(
        shallow_env.get("CODEX_HOME").map(String::as_str),
        Some(inst_shallow.to_string_lossy().as_ref())
    );
    #[cfg(unix)]
    for item in ["sessions", "history.jsonl", "sqlite"] {
        assert!(
            fs::symlink_metadata(inst_shallow.join(item))
                .unwrap()
                .file_type()
                .is_symlink(),
            "{item} must stay a symlink on the legacy path"
        );
    }

    // 新路（full_copy=true），并预置旧软链模拟升级。
    let inst_full = tmp.path().join("inst-full");
    fs::create_dir_all(&inst_full).unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(host_codex.join("sessions"), inst_full.join("sessions"))
            .unwrap();
        std::os::unix::fs::symlink(host_codex.join("AGENTS.md"), inst_full.join("AGENTS.md"))
            .unwrap();
    }
    let full_env = CodexProvider
        .prepare_isolated_dir_with_options(
            &inst_full,
            &home,
            &payload,
            IsolatedDirOptions { full_copy: true },
        )
        .unwrap();
    assert_eq!(
        full_env.get("CODEX_HOME").map(String::as_str),
        Some(inst_full.to_string_lossy().as_ref())
    );
    assert_eq!(
        full_env.get("OPENAI_API_KEY").map(String::as_str),
        Some("sk-openai-test")
    );

    // 会话数据：空真实目录 / 空真实文件。
    for item in ["sessions", "sqlite", "shell_snapshots"] {
        let path = inst_full.join(item);
        let meta = fs::symlink_metadata(&path).unwrap();
        assert!(meta.is_dir() && !meta.file_type().is_symlink(), "{item} must be a real dir");
        assert_eq!(fs::read_dir(&path).unwrap().count(), 0, "{item} must be empty");
    }
    let history = inst_full.join("history.jsonl");
    let hist_meta = fs::symlink_metadata(&history).unwrap();
    assert!(hist_meta.is_file() && !hist_meta.file_type().is_symlink());
    assert_eq!(fs::metadata(&history).unwrap().len(), 0);

    // 配置类：真实副本。
    let agents_md = inst_full.join("AGENTS.md");
    assert!(!fs::symlink_metadata(&agents_md).unwrap().file_type().is_symlink());
    assert_eq!(fs::read_to_string(&agents_md).unwrap(), "# host agents\n");
    assert_eq!(
        fs::read_to_string(inst_full.join("rules").join("rule-a.md")).unwrap(),
        "rule-body\n"
    );
    assert_eq!(
        fs::read_to_string(inst_full.join("skills").join("SKILL.md")).unwrap(),
        "skill-body\n"
    );
    assert_eq!(
        fs::read_to_string(inst_full.join("agents").join("agent.md")).unwrap(),
        "agent-body\n"
    );
    assert_eq!(
        fs::read_to_string(inst_full.join("hooks.json")).unwrap(),
        "{\"hook\":1}"
    );

    // auth.json 仅含卡片自身 key，绝不复制宿主凭据；config.toml 真实文件。
    let auth_raw = fs::read_to_string(inst_full.join("auth.json")).unwrap();
    assert!(!fs::symlink_metadata(inst_full.join("auth.json"))
        .unwrap()
        .file_type()
        .is_symlink());
    let auth: Value = serde_json::from_str(&auth_raw).unwrap();
    assert_eq!(auth["OPENAI_API_KEY"], "sk-openai-test");
    assert!(!auth_raw.contains("host-secret"));
    assert!(!fs::symlink_metadata(inst_full.join("config.toml"))
        .unwrap()
        .file_type()
        .is_symlink());

    // 副本树零指向宿主 `.codex` 的软链；宿主数据原样。
    #[cfg(unix)]
    {
        let mut links = Vec::new();
        codex_collect_symlinks(&inst_full, &mut links);
        let host_canonical = fs::canonicalize(&host_codex).unwrap();
        for link in &links {
            let target = fs::read_link(link).unwrap();
            let resolved = if target.is_absolute() {
                target
            } else {
                link.parent().unwrap().join(target)
            };
            let canonical = fs::canonicalize(&resolved).unwrap_or(resolved);
            assert!(
                !canonical.starts_with(&host_canonical),
                "symlink {} must not point into host .codex",
                link.display()
            );
        }
    }
    assert_eq!(
        fs::read_to_string(host_codex.join("auth.json")).unwrap(),
        r#"{"tokens":{"access_token":"host-secret"}}"#
    );
    assert_eq!(
        fs::read_to_string(host_codex.join("sessions").join("rollout-1.jsonl")).unwrap(),
        "{}\n"
    );
    assert_eq!(
        fs::read_to_string(host_codex.join("sqlite").join("state.db")).unwrap(),
        "db"
    );
    assert_eq!(
        fs::read_to_string(host_codex.join("AGENTS.md")).unwrap(),
        "# host agents\n"
    );
}

/// Stage-094 (S4a)：零拷贝账号卡 full_copy 走
/// `account_dirs::ensure_account_dir_full_copy_skeleton` —— 配置实体复制、
/// 会话数据建空、auth.json 绝不落副本、config.toml 一次性真实种子。
#[test]
fn codex_full_copy_zero_copy_account_card_materializes_skeleton() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let host_codex = home.join(".codex");
    fs::create_dir_all(host_codex.join("sessions")).unwrap();
    fs::create_dir_all(host_codex.join("sqlite")).unwrap();
    fs::create_dir_all(host_codex.join("shell_snapshots")).unwrap();
    fs::create_dir_all(host_codex.join("rules")).unwrap();
    fs::create_dir_all(host_codex.join("skills")).unwrap();
    fs::create_dir_all(host_codex.join("agents")).unwrap();
    fs::write(host_codex.join("sessions").join("rollout-1.jsonl"), "{}\n").unwrap();
    fs::write(host_codex.join("sqlite").join("state.db"), b"db").unwrap();
    fs::write(host_codex.join("history.jsonl"), "host-history\n").unwrap();
    fs::write(host_codex.join("AGENTS.md"), "# host agents\n").unwrap();
    fs::write(host_codex.join("rules").join("rule-a.md"), "rule-body\n").unwrap();
    fs::write(host_codex.join("skills").join("SKILL.md"), "skill-body\n").unwrap();
    fs::write(host_codex.join("agents").join("agent.md"), "agent-body\n").unwrap();
    fs::write(host_codex.join("hooks.json"), "{\"hook\":1}").unwrap();
    fs::write(
        host_codex.join("auth.json"),
        r#"{"tokens":{"access_token":"host-secret"}}"#,
    )
    .unwrap();
    fs::write(host_codex.join("config.toml"), "model = \"host-model\"\n").unwrap();

    let data_dir = tmp.path().join("data");
    let account_dir = data_dir.join("accounts").join("codex").join("account-abcd1234");
    let payload = SecretPayload {
        extra_env: HashMap::from([(
            crate::account_dirs::ACCOUNT_DIR_ENV.to_string(),
            account_dir.display().to_string(),
        )]),
        ..Default::default()
    };
    let inst = tmp.path().join("inst-account");
    let env = CodexProvider
        .prepare_isolated_dir_with_options(
            &inst,
            &home,
            &payload,
            IsolatedDirOptions { full_copy: true },
        )
        .unwrap();

    assert_eq!(
        env.get("CODEX_HOME").map(String::as_str),
        Some(account_dir.to_string_lossy().as_ref())
    );
    assert_eq!(env.get("CODEX_SHIM_BYPASS").map(String::as_str), Some("1"));
    // 会话数据建空。
    for item in ["sessions", "sqlite", "shell_snapshots"] {
        let path = account_dir.join(item);
        let meta = fs::symlink_metadata(&path).unwrap();
        assert!(meta.is_dir() && !meta.file_type().is_symlink(), "{item} must be real");
        assert_eq!(fs::read_dir(&path).unwrap().count(), 0, "{item} must be empty");
    }
    let history = account_dir.join("history.jsonl");
    let hist_meta = fs::symlink_metadata(&history).unwrap();
    assert!(hist_meta.is_file() && !hist_meta.file_type().is_symlink());
    assert_eq!(fs::metadata(&history).unwrap().len(), 0);
    // 配置实体复制。
    assert_eq!(
        fs::read_to_string(account_dir.join("AGENTS.md")).unwrap(),
        "# host agents\n"
    );
    assert_eq!(
        fs::read_to_string(account_dir.join("rules").join("rule-a.md")).unwrap(),
        "rule-body\n"
    );
    assert_eq!(
        fs::read_to_string(account_dir.join("skills").join("SKILL.md")).unwrap(),
        "skill-body\n"
    );
    assert_eq!(
        fs::read_to_string(account_dir.join("agents").join("agent.md")).unwrap(),
        "agent-body\n"
    );
    assert_eq!(
        fs::read_to_string(account_dir.join("hooks.json")).unwrap(),
        "{\"hook\":1}"
    );
    // 核心凭据绝不落副本；config.toml 一次性真实种子（不软链）。
    assert!(fs::symlink_metadata(account_dir.join("auth.json")).is_err());
    let config = account_dir.join("config.toml");
    let config_meta = fs::symlink_metadata(&config).unwrap();
    assert!(config_meta.is_file() && !config_meta.file_type().is_symlink());
    assert_eq!(fs::read_to_string(&config).unwrap(), "model = \"host-model\"\n");
    // 副本顶层零指向宿主 `.codex` 的软链；宿主凭据原样。
    #[cfg(unix)]
    {
        let mut links = Vec::new();
        codex_collect_symlinks(&account_dir, &mut links);
        let host_canonical = fs::canonicalize(&host_codex).unwrap();
        for link in &links {
            let target = fs::read_link(link).unwrap();
            let resolved = if target.is_absolute() {
                target
            } else {
                link.parent().unwrap().join(target)
            };
            let canonical = fs::canonicalize(&resolved).unwrap_or(resolved);
            assert!(
                !canonical.starts_with(&host_canonical),
                "symlink {} must not point into host .codex",
                link.display()
            );
        }
    }
    assert_eq!(
        fs::read_to_string(host_codex.join("auth.json")).unwrap(),
        r#"{"tokens":{"access_token":"host-secret"}}"#
    );
    assert_eq!(
        fs::read_to_string(host_codex.join("sessions").join("rollout-1.jsonl")).unwrap(),
        "{}\n"
    );
}

#[test]
fn codex_config_toml_mode_0600_via_apply_and_runtime_channels() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let payload = SecretPayload {
        api_key: Some("sk-openai-mode-6000".into()),
        base_url: Some("https://openai-relay.example.com/v1".into()),
        model: Some("gpt-5-codex".into()),
        ..Default::default()
    };
    CodexProvider.apply_to_default(&home, &payload).unwrap();
    let config_path = home.join(".codex/config.toml");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&config_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(home.join(".codex/auth.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    // Runtime-settings channel rewrites the same file at 0600.
    let settings = ProfileRuntimeSettings {
        default_model: Some("gpt-5-codex-mini".into()),
        ..Default::default()
    };
    let ctx = RuntimeApplyContext {
        is_third_party_api: true,
        provider_id: None,
        model_windows: HashMap::new(),
        ..Default::default()
    };
    CodexProvider
        .apply_runtime_settings_only(&home, &settings, &ctx)
        .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&config_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
