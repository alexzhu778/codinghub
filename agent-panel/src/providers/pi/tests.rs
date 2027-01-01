use super::*;
use crate::models::RuntimeModelOption;
use tempfile::tempdir;

#[test]
fn pi_apply_updates_models_and_auth_and_isolates_leaf_dir() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let agent_dir = home.join(".pi").join("agent");
    fs::create_dir_all(&agent_dir).unwrap();
    fs::write(
        agent_dir.join("models.json"),
        r#"{"providers":{"existing":{"baseUrl":"https://keep.test"}}}"#,
    )
    .unwrap();

    let payload = SecretPayload {
        api_key: Some("sk-ant-pi-1234".into()),
        base_url: Some("https://anthropic-relay.example.com".into()),
        model: Some("claude-sonnet-4".into()),
        extra_env: HashMap::new(),
        files: HashMap::new(),
        ..Default::default()
    };

    let provider = PiProvider;
    provider.apply_to_default(&home, &payload).unwrap();
    let models: Value =
        serde_json::from_str(&fs::read_to_string(agent_dir.join("models.json")).unwrap())
            .unwrap();
    assert_eq!(models["providers"]["existing"]["baseUrl"], "https://keep.test");
    assert_eq!(models["providers"]["anthropic"]["api"], "anthropic-messages");
    assert_eq!(models["providers"]["anthropic"]["apiKey"], "sk-ant-pi-1234");

    let inst_dir = tmp.path().join("inst-pi");
    let env = provider
        .prepare_isolated_dir(&inst_dir, &home, &payload)
        .unwrap();
    assert_eq!(
        env.get("PI_CODING_AGENT_DIR").map(String::as_str),
        Some(inst_dir.join("agent").to_string_lossy().as_ref())
    );
    assert_eq!(
        env.get("ANTHROPIC_API_KEY").map(String::as_str),
        Some("sk-ant-pi-1234")
    );
    assert!(inst_dir.join("agent/auth.json").exists());
}

#[test]
fn pi_provider_options_custom_id_protocol_and_extra_models() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");

    let mut provider_options = HashMap::new();
    provider_options.insert("piProviderId".into(), "zenmux".into());
    provider_options.insert("piApiProtocol".into(), "openai-responses".into());
    provider_options.insert(
        "piExtraModels".into(),
        "gpt-5-codex, deepseek-r1\nclaude-sonnet-4, gpt-5-codex".into(),
    );

    let payload = SecretPayload {
        api_key: Some("sk-zm-test-123".into()),
        base_url: Some("https://zenmux.ai/api/v1".into()),
        model: Some("gpt-5".into()),
        provider_options,
        ..Default::default()
    };

    let provider = PiProvider;
    provider.apply_to_default(&home, &payload).unwrap();

    let models: Value = serde_json::from_str(
        &fs::read_to_string(home.join(".pi/agent/models.json")).unwrap(),
    )
    .unwrap();
    let p = &models["providers"]["zenmux"];
    assert_eq!(p["baseUrl"], "https://zenmux.ai/api/v1");
    assert_eq!(p["api"], "openai-responses");
    assert_eq!(p["apiKey"], "sk-zm-test-123");
    let ids: Vec<&str> = p["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        vec!["gpt-5", "gpt-5-codex", "deepseek-r1", "claude-sonnet-4"]
    );

    let auth: Value = serde_json::from_str(
        &fs::read_to_string(home.join(".pi/agent/auth.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(auth["zenmux"]["key"], "sk-zm-test-123");

    let settings: Value = serde_json::from_str(
        &fs::read_to_string(home.join(".pi/agent/settings.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(settings["defaultProvider"], "zenmux");
    assert_eq!(settings["defaultModel"], "gpt-5");

    // Re-applying with a narrowed model list must remove deselected models and update defaultModel.
    let mut updated_options = HashMap::new();
    updated_options.insert("piProviderId".into(), "zenmux".into());
    updated_options.insert("piApiProtocol".into(), "openai-responses".into());
    updated_options.insert("piExtraModels".into(), "claude-sonnet-4".into());
    let updated_payload = SecretPayload {
        api_key: Some("sk-zm-test-123".into()),
        base_url: Some("https://zenmux.ai/api/v1".into()),
        model: Some("deepseek-r1".into()),
        provider_options: updated_options,
        ..Default::default()
    };
    provider.apply_to_default(&home, &updated_payload).unwrap();

    let models_after: Value = serde_json::from_str(
        &fs::read_to_string(home.join(".pi/agent/models.json")).unwrap(),
    )
    .unwrap();
    let ids_after: Vec<&str> = models_after["providers"]["zenmux"]["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids_after, vec!["deepseek-r1", "claude-sonnet-4"]);

    let settings_after: Value = serde_json::from_str(
        &fs::read_to_string(home.join(".pi/agent/settings.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(settings_after["defaultProvider"], "zenmux");
    assert_eq!(settings_after["defaultModel"], "deepseek-r1");
}

#[test]
fn pi_infer_native_builtin_domains() {
    let cases: Vec<(&str, (&str, &str))> = vec![
        (
            "https://open.bigmodel.cn/api/coding/paas/v4",
            ("zai-coding-cn", "openai-completions"),
        ),
        (
            "https://open.bigmodel.cn/api/paas/v4",
            ("zai-coding-cn", "openai-completions"),
        ),
        ("https://api.z.ai/api/coding/paas/v4", ("zai", "openai-completions")),
        ("https://api.deepseek.com", ("deepseek", "openai-completions")),
        ("https://api.moonshot.cn/v1", ("moonshotai-cn", "openai-completions")),
        ("https://api.moonshot.ai/v1", ("moonshotai", "openai-completions")),
        (
            "https://api.kimi.com/coding/v1",
            ("kimi-coding", "openai-completions"),
        ),
        (
            "https://api.kimi.ai/coding/v1",
            ("kimi-coding", "openai-completions"),
        ),
        (
            "https://opencode.ai/zen/go/v1",
            ("opencode-go", "openai-completions"),
        ),
        (
            "https://opencode.ai/inference/go/v1",
            ("opencode-go", "openai-completions"),
        ),
        ("https://opencode.ai/zen/v1", ("opencode", "openai-completions")),
        (
            "https://opencode.ai/inference/v1",
            ("opencode", "openai-completions"),
        ),
        (
            "https://ark.cn-beijing.volces.com/api/v3",
            ("volcengine", "openai-completions"),
        ),
    ];
    for (url, expected) in cases {
        assert_eq!(
            infer_provider_and_api(Some(url), Some("m")),
            expected,
            "url: {url}"
        );
    }
    // /anthropic endpoints keep the generic anthropic mapping.
    assert_eq!(
        infer_provider_and_api(Some("https://open.bigmodel.cn/api/anthropic"), Some("glm-5.3")),
        ("anthropic", "anthropic-messages")
    );
    assert_eq!(
        infer_provider_and_api(Some("https://api.deepseek.com/anthropic"), Some("m")),
        ("anthropic", "anthropic-messages")
    );
    // ark /api/plan (no /v3): protocol stays controlled by explicit piApiProtocol;
    // default inference is openai-completions and resolve_provider_and_api applies
    // the explicit override.
    assert_eq!(
        infer_provider_and_api(Some("https://ark.cn-beijing.volces.com/api/plan"), Some("m")),
        ("volcengine", "openai-completions")
    );
    let mut opts = HashMap::new();
    opts.insert(
        "piApiProtocol".to_string(),
        "anthropic-messages".to_string(),
    );
    let payload = SecretPayload {
        base_url: Some("https://ark.cn-beijing.volces.com/api/plan".into()),
        provider_options: opts,
        ..Default::default()
    };
    let (id, api) = resolve_provider_and_api(&payload);
    assert_eq!((id.as_str(), api.as_str()), ("volcengine", "anthropic-messages"));
    // kimi-coding defaults to openai-completions; explicit anthropic-messages wins.
    let mut kimi_opts = HashMap::new();
    kimi_opts.insert(
        "piApiProtocol".to_string(),
        "anthropic-messages".to_string(),
    );
    let kimi_payload = SecretPayload {
        base_url: Some("https://api.kimi.com/coding/v1".into()),
        provider_options: kimi_opts,
        ..Default::default()
    };
    let (id, api) = resolve_provider_and_api(&kimi_payload);
    assert_eq!((id.as_str(), api.as_str()), ("kimi-coding", "anthropic-messages"));
}

#[test]
fn pi_native_builtin_multi_protocol_skips_models_json_node() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let agent_dir = home.join(".pi").join("agent");
    fs::create_dir_all(&agent_dir).unwrap();
    fs::write(
        agent_dir.join("models.json"),
        r#"{"providers":{"keepme":{"baseUrl":"https://keep.test"}}}"#,
    )
    .unwrap();

    let mut provider_options = HashMap::new();
    provider_options.insert("piNativeBuiltin".to_string(), "true".to_string());
    let payload = SecretPayload {
        api_key: Some("sk-zen-go-1111".into()),
        base_url: Some("https://opencode.ai/zen/go/v1".into()),
        model: Some("deepseek-v4.1-flash".into()),
        provider_options,
        ..Default::default()
    };

    let provider = PiProvider;
    provider.apply_to_default(&home, &payload).unwrap();

    let models: Value =
        serde_json::from_str(&fs::read_to_string(agent_dir.join("models.json")).unwrap())
            .unwrap();
    // No single-protocol node for the multi-protocol builtin provider:
    // its builtin multi-protocol routing stays untouched.
    assert!(models["providers"].get("opencode-go").is_none());
    assert_eq!(models["providers"]["keepme"]["baseUrl"], "https://keep.test");

    let auth: Value =
        serde_json::from_str(&fs::read_to_string(agent_dir.join("auth.json")).unwrap())
            .unwrap();
    assert_eq!(auth["opencode-go"]["key"], "sk-zen-go-1111");

    let settings: Value =
        serde_json::from_str(&fs::read_to_string(agent_dir.join("settings.json")).unwrap())
            .unwrap();
    assert_eq!(settings["defaultProvider"], "opencode-go");
    assert_eq!(settings["defaultModel"], "deepseek-v4.1-flash");
}

#[test]
fn pi_native_builtin_skip_requires_builtin_defaults() {
    // A custom (non-default) baseUrl breaks the skip gate: the provider node
    // is written with only the relay override, no models key.
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let mut provider_options = HashMap::new();
    provider_options.insert("piNativeBuiltin".to_string(), "true".to_string());
    provider_options.insert("piProviderId".to_string(), "opencode-go".to_string());
    let payload = SecretPayload {
        api_key: Some("sk-zen-go-2222".into()),
        base_url: Some("https://relay.example.com/v1".into()),
        model: Some("deepseek-v4.1-flash".into()),
        provider_options,
        ..Default::default()
    };
    PiProvider.apply_to_default(&home, &payload).unwrap();
    let models: Value = serde_json::from_str(
        &fs::read_to_string(home.join(".pi/agent/models.json")).unwrap(),
    )
    .unwrap();
    let entry = &models["providers"]["opencode-go"];
    assert_eq!(entry["baseUrl"], "https://relay.example.com/v1");
    assert_eq!(entry["apiKey"], "sk-zen-go-2222");
    assert!(entry.get("models").is_none());

    // C675: without piNativeBuiltin=true the builtin-default gate still
    // applies — provider identity + official default endpoint are
    // sufficient, and a fresh home gains no models.json at all.
    let tmp2 = tempdir().unwrap();
    let home2 = tmp2.path().join("home");
    let payload2 = SecretPayload {
        api_key: Some("sk-zen-go-3333".into()),
        base_url: Some("https://opencode.ai/zen/go/v1".into()),
        model: Some("deepseek-v4.1-flash".into()),
        ..Default::default()
    };
    PiProvider.apply_to_default(&home2, &payload2).unwrap();
    assert!(
        !home2.join(".pi/agent/models.json").exists(),
        "builtin provider on default endpoint must zero-write models.json"
    );
    let auth2: Value = serde_json::from_str(
        &fs::read_to_string(home2.join(".pi/agent/auth.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(auth2["opencode-go"]["key"], "sk-zen-go-3333");
}

#[test]
fn pi_model_configs_full_capabilities_and_builtin_inherit() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let agent_dir = home.join(".pi").join("agent");
    fs::create_dir_all(&agent_dir).unwrap();
    // Existing entry for glm-5.4 with unknown fields that must survive.
    fs::write(
        agent_dir.join("models.json"),
        r#"{"providers":{"zai-coding-cn":{"baseUrl":"https://old.test","apiKey":"old","models":[{"id":"glm-5.4","unknownKeep":true}]}}}"#,
    )
    .unwrap();

    let model_configs = serde_json::json!([
        {
            "id": "glm-5.3",
            "name": "GLM 5.3",
            "builtinInherit": true
        },
        {
            "id": "glm-5.4",
            "name": "GLM 5.4",
            "reasoning": true,
            "input": ["text", "image"],
            "contextWindow": 1048576,
            "maxTokens": 131072,
            "thinkingLevelMap": {
                "off": null,
                "low": "low",
                "high": "high",
                "max": "max"
            },
            "compat": {
                "thinkingFormat": "zai",
                "supportsReasoningEffort": true
            },
            "cost": {"input": 2, "output": 8}
        },
        {
            "id": "empty-maps",
            "thinkingLevelMap": {},
            "compat": {}
        }
    ])
    .to_string();

    let mut provider_options = HashMap::new();
    provider_options.insert("piModelConfigs".to_string(), model_configs);
    provider_options.insert("piDisplayName".to_string(), "Zhipu GLM".to_string());
    let payload = SecretPayload {
        api_key: Some("sk-zai-coding-4444".into()),
        base_url: Some("https://open.bigmodel.cn/api/coding/paas/v4".into()),
        model: Some("glm-5.3".into()),
        provider_options,
        ..Default::default()
    };

    let provider = PiProvider;
    provider.apply_to_default(&home, &payload).unwrap();

    let models: Value =
        serde_json::from_str(&fs::read_to_string(agent_dir.join("models.json")).unwrap())
            .unwrap();
    let entry = &models["providers"]["zai-coding-cn"];
    // C675 supplemental path: builtin provider on its official default
    // endpoint writes only `models` — no baseUrl/apiKey/api/name, and
    // the key lives solely in auth.json.
    assert!(entry.get("name").is_none());
    assert!(entry.get("baseUrl").is_none());
    assert!(entry.get("apiKey").is_none());
    assert!(entry.get("api").is_none());
    let arr = entry["models"].as_array().unwrap();
    let ids: Vec<&str> = arr.iter().map(|m| m["id"].as_str().unwrap()).collect();
    // builtinInherit glm-5.3 must NOT be written into the models array;
    // default model glm-5.3 is inherited from the builtin catalog too.
    assert_eq!(ids, vec!["glm-5.4", "empty-maps"]);

    let glm = arr.iter().find(|m| m["id"] == "glm-5.4").unwrap();
    assert_eq!(glm["name"], "GLM 5.4");
    assert_eq!(glm["reasoning"], true);
    assert_eq!(glm["input"], serde_json::json!(["text", "image"]));
    assert_eq!(glm["contextWindow"], 1048576);
    assert_eq!(glm["maxTokens"], 131072);
    assert_eq!(glm["cost"]["input"], 2);
    assert_eq!(glm["cost"]["output"], 8);
    assert_eq!(glm["cost"]["cacheRead"], 0);
    assert_eq!(
        glm["thinkingLevelMap"],
        serde_json::json!({"off": null, "low": "low", "high": "high", "max": "max"})
    );
    assert_eq!(
        glm["compat"],
        serde_json::json!({"thinkingFormat": "zai", "supportsReasoningEffort": true})
    );
    // Unknown field from the previous models.json entry must be preserved.
    assert_eq!(glm["unknownKeep"], true);

    let empty = arr.iter().find(|m| m["id"] == "empty-maps").unwrap();
    assert!(empty.get("thinkingLevelMap").is_none());
    assert!(empty.get("compat").is_none());

    let settings: Value =
        serde_json::from_str(&fs::read_to_string(agent_dir.join("settings.json")).unwrap())
            .unwrap();
    assert_eq!(settings["defaultProvider"], "zai-coding-cn");
    assert_eq!(settings["defaultModel"], "glm-5.3");
}

#[test]
fn pi_model_entry_never_persists_zero_window_or_tokens() {
    // Previous entries carry a stale 0 for one id and positive values for
    // another; configs cover absent, explicit 0 and explicit positive
    // window/token values. models.json must never contain a `0` under
    // contextWindow/maxTokens.
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let agent_dir = home.join(".pi").join("agent");
    fs::create_dir_all(&agent_dir).unwrap();
    fs::write(
        agent_dir.join("models.json"),
        r#"{"providers":{"my-relay":{"baseUrl":"https://old.test","apiKey":"old","api":"openai-completions","models":[{"id":"stale-zero","contextWindow":0,"maxTokens":0},{"id":"kept-positive","contextWindow":200000,"maxTokens":8192}]}}}"#,
    )
    .unwrap();

    let model_configs = serde_json::json!([
        { "id": "stale-zero" },
        { "id": "kept-positive" },
        { "id": "explicit-zero", "contextWindow": 0, "maxTokens": 0 },
        {
            "id": "explicit-positive",
            "contextWindow": 1048576,
            "maxTokens": 131072
        }
    ])
    .to_string();

    let mut provider_options = HashMap::new();
    provider_options.insert("piModelConfigs".to_string(), model_configs);
    provider_options.insert("piProviderId".to_string(), "my-relay".to_string());
    let payload = SecretPayload {
        api_key: Some("sk-relay-6001".into()),
        base_url: Some("https://relay.example.com/v1".into()),
        model: Some("stale-zero".into()),
        provider_options,
        ..Default::default()
    };
    PiProvider.apply_to_default(&home, &payload).unwrap();

    let raw = fs::read_to_string(agent_dir.join("models.json")).unwrap();
    assert!(!raw.contains("\"contextWindow\": 0"));
    assert!(!raw.contains("\"maxTokens\": 0"));

    let models: Value = serde_json::from_str(&raw).unwrap();
    let arr = models["providers"]["my-relay"]["models"].as_array().unwrap();
    let stale = arr.iter().find(|m| m["id"] == "stale-zero").unwrap();
    // Stale 0 inherited from the previous entry must be removed.
    assert!(stale.get("contextWindow").is_none());
    assert!(stale.get("maxTokens").is_none());
    let kept = arr.iter().find(|m| m["id"] == "kept-positive").unwrap();
    // Positive inherited values survive an unset config.
    assert_eq!(kept["contextWindow"], 200000);
    assert_eq!(kept["maxTokens"], 8192);
    let explicit_zero = arr.iter().find(|m| m["id"] == "explicit-zero").unwrap();
    assert!(explicit_zero.get("contextWindow").is_none());
    assert!(explicit_zero.get("maxTokens").is_none());
    let explicit_positive = arr
        .iter()
        .find(|m| m["id"] == "explicit-positive")
        .unwrap();
    assert_eq!(explicit_positive["contextWindow"], 1048576);
    assert_eq!(explicit_positive["maxTokens"], 131072);
}

#[test]
fn pi_builtin_provider_overrides_url_only_omits_models_key() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    // Non-default (relay) endpoint: the URL-override path still writes
    // baseUrl/apiKey/api and omits models. The official default URL
    // now takes the C675 zero-write path (see matrix test below).
    let payload = SecretPayload {
        api_key: Some("sk-moonshot-5555".into()),
        base_url: Some("https://relay.example.com/v1".into()),
        model: Some("kimi-k3".into()),
        provider_options: HashMap::from([(
            "piProviderId".to_string(),
            "moonshotai-cn".to_string(),
        )]),
        ..Default::default()
    };
    PiProvider.apply_to_default(&home, &payload).unwrap();
    let models: Value = serde_json::from_str(
        &fs::read_to_string(home.join(".pi/agent/models.json")).unwrap(),
    )
    .unwrap();
    let entry = &models["providers"]["moonshotai-cn"];
    assert_eq!(entry["baseUrl"], "https://relay.example.com/v1");
    assert_eq!(entry["api"], "openai-completions");
    assert!(entry.get("models").is_none());

    let auth: Value = serde_json::from_str(
        &fs::read_to_string(home.join(".pi/agent/auth.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(auth["moonshotai-cn"]["key"], "sk-moonshot-5555");
}

#[test]
fn pi_exclusive_provider_clears_stale_providers_in_models_and_auth() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let agent_dir = home.join(".pi").join("agent");
    fs::create_dir_all(&agent_dir).unwrap();
    fs::write(
        agent_dir.join("models.json"),
        r#"{"providers":{"zai-coding-cn":{"baseUrl":"https://old.test","apiKey":"stale-key","api":"openai-completions"},"also-stale":{"baseUrl":"https://out.test"}}}"#,
    )
    .unwrap();
    fs::write(
        agent_dir.join("auth.json"),
        r#"{"zai-coding-cn":{"type":"api_key","key":"stale-key"}}"#,
    )
    .unwrap();

    let mut provider_options = HashMap::new();
    // Case-insensitive "true" per contract.
    provider_options.insert("piExclusiveProvider".into(), "TRUE".into());
    let payload = SecretPayload {
        api_key: Some("sk-moon-excl-7777".into()),
        base_url: Some("https://api.moonshot.cn/v1".into()),
        model: Some("kimi-k3".into()),
        provider_options,
        ..Default::default()
    };

    PiProvider.apply_to_default(&home, &payload).unwrap();

    let models: Value = serde_json::from_str(
        &fs::read_to_string(agent_dir.join("models.json")).unwrap(),
    )
    .unwrap();
    let providers = models["providers"].as_object().unwrap();
    // C675: exclusive switch to a builtin provider on its official
    // default endpoint leaves no models.json node at all (zero-write).
    assert!(providers.is_empty(), "expected no provider nodes: {providers:?}");
    assert!(providers.get("moonshotai-cn").is_none());
    assert!(providers.get("zai-coding-cn").is_none());
    assert!(providers.get("also-stale").is_none());

    let auth: Value = serde_json::from_str(
        &fs::read_to_string(agent_dir.join("auth.json")).unwrap(),
    )
    .unwrap();
    let auth_obj = auth.as_object().unwrap();
    assert_eq!(auth_obj.len(), 1);
    assert_eq!(auth["moonshotai-cn"]["key"], "sk-moon-excl-7777");
}

#[test]
fn pi_exclusive_provider_unset_or_false_keeps_merge_behavior() {
    // Unset: previous providers must survive alongside the new one.
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let agent_dir = home.join(".pi").join("agent");
    fs::create_dir_all(&agent_dir).unwrap();
    fs::write(
        agent_dir.join("models.json"),
        r#"{"providers":{"existing":{"baseUrl":"https://keep.test"}}}"#,
    )
    .unwrap();
    fs::write(
        agent_dir.join("auth.json"),
        r#"{"existing":{"type":"api_key","key":"old"}}"#,
    )
    .unwrap();
    let payload = SecretPayload {
        api_key: Some("sk-anth-pi-9000".into()),
        base_url: Some("https://anthropic-relay.example.com".into()),
        model: Some("claude-sonnet-4".into()),
        ..Default::default()
    };
    PiProvider.apply_to_default(&home, &payload).unwrap();
    let models: Value = serde_json::from_str(
        &fs::read_to_string(agent_dir.join("models.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(models["providers"]["existing"]["baseUrl"], "https://keep.test");
    assert!(models["providers"]["anthropic"].is_object());
    let auth: Value = serde_json::from_str(
        &fs::read_to_string(agent_dir.join("auth.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(auth["existing"]["key"], "old");
    assert_eq!(auth["anthropic"]["key"], "sk-anth-pi-9000");

    // Explicit "false": identical merge behavior.
    let tmp2 = tempdir().unwrap();
    let home2 = tmp2.path().join("home");
    let agent_dir2 = home2.join(".pi").join("agent");
    fs::create_dir_all(&agent_dir2).unwrap();
    fs::write(
        agent_dir2.join("auth.json"),
        r#"{"existing":{"type":"api_key","key":"old"}}"#,
    )
    .unwrap();
    let mut provider_options = HashMap::new();
    provider_options.insert("piExclusiveProvider".into(), "false".into());
    let payload2 = SecretPayload {
        api_key: Some("sk-anth-pi-9001".into()),
        base_url: Some("https://anthropic-relay.example.com".into()),
        model: Some("claude-sonnet-4".into()),
        provider_options,
        ..Default::default()
    };
    PiProvider.apply_to_default(&home2, &payload2).unwrap();
    let auth2: Value = serde_json::from_str(
        &fs::read_to_string(agent_dir2.join("auth.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(auth2.as_object().unwrap().len(), 2);
    assert_eq!(auth2["existing"]["key"], "old");
    assert_eq!(auth2["anthropic"]["key"], "sk-anth-pi-9001");
}

#[test]
fn pi_subagent_model_strips_prefix_and_preserves_user_keys() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let agent_dir = home.join(".pi").join("agent");
    fs::create_dir_all(&agent_dir).unwrap();
    fs::write(
        agent_dir.join("settings.json"),
        r#"{"theme":"dark","compaction":{"keepSystemPrompt":true},"defaultProjectTrust":"all","modelThinkingLevels":{"glm-5.4":"high"},"subagents":{"defaultModel":"old-model","defaultProvider":"zai-coding-cn","defaultThinking":"low","agentOverrides":{"explore":{"model":"keep"}}}}"#,
    )
    .unwrap();

    let mut provider_options = HashMap::new();
    provider_options.insert("piSubagentModel".into(), "zhipu/glm-5.3-flash".into());
    let payload = SecretPayload {
        api_key: Some("sk-zai-sub-8000".into()),
        base_url: Some("https://open.bigmodel.cn/api/coding/paas/v4".into()),
        model: Some("glm-5.4".into()),
        provider_options,
        ..Default::default()
    };
    PiProvider.apply_to_default(&home, &payload).unwrap();

    let settings: Value = serde_json::from_str(
        &fs::read_to_string(agent_dir.join("settings.json")).unwrap(),
    )
    .unwrap();
    let sub = &settings["subagents"];
    assert_eq!(sub["defaultModel"], "glm-5.3-flash");
    assert!(sub.get("defaultProvider").is_none());
    // User-owned keys must survive untouched.
    assert_eq!(sub["defaultThinking"], "low");
    assert_eq!(sub["agentOverrides"]["explore"]["model"], "keep");
    assert_eq!(settings["compaction"]["keepSystemPrompt"], true);
    assert_eq!(settings["defaultProjectTrust"], "all");
    assert_eq!(settings["modelThinkingLevels"]["glm-5.4"], "high");
    assert_eq!(settings["defaultProvider"], "zai-coding-cn");
    assert_eq!(settings["defaultModel"], "glm-5.4");

    // Generic fallback key `subagentModel` (bare id, no prefix to strip).
    let tmp2 = tempdir().unwrap();
    let home2 = tmp2.path().join("home");
    let mut generic = HashMap::new();
    generic.insert("subagentModel".into(), "deepseek-chat".into());
    let payload2 = SecretPayload {
        api_key: Some("sk-deepseek-sub-8001".into()),
        base_url: Some("https://api.deepseek.com".into()),
        model: Some("deepseek-reasoner".into()),
        provider_options: generic,
        ..Default::default()
    };
    PiProvider.apply_to_default(&home2, &payload2).unwrap();
    let settings2: Value = serde_json::from_str(
        &fs::read_to_string(home2.join(".pi/agent/settings.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(settings2["subagents"]["defaultModel"], "deepseek-chat");
    assert!(settings2["subagents"].get("defaultProvider").is_none());
}

#[test]
fn pi_subagent_model_clear_removes_defaults_and_keeps_other_keys() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let agent_dir = home.join(".pi").join("agent");
    fs::create_dir_all(&agent_dir).unwrap();
    fs::write(
        agent_dir.join("settings.json"),
        r#"{"subagents":{"defaultModel":"glm-5.3-flash","defaultProvider":"zai-coding-cn","agentOverrides":{"plan":{"model":"x"}},"defaultThinking":"high"}}"#,
    )
    .unwrap();

    let mut provider_options = HashMap::new();
    provider_options.insert("subagentModelClear".into(), "true".into());
    let payload = SecretPayload {
        api_key: Some("sk-clear-pi-8002".into()),
        base_url: Some("https://api.moonshot.cn/v1".into()),
        model: Some("kimi-k3".into()),
        provider_options,
        ..Default::default()
    };
    PiProvider.apply_to_default(&home, &payload).unwrap();

    let settings: Value = serde_json::from_str(
        &fs::read_to_string(agent_dir.join("settings.json")).unwrap(),
    )
    .unwrap();
    let sub = &settings["subagents"];
    assert!(sub.get("defaultModel").is_none());
    assert!(sub.get("defaultProvider").is_none());
    assert_eq!(sub["agentOverrides"]["plan"]["model"], "x");
    assert_eq!(sub["defaultThinking"], "high");
    // Top-level defaults still follow the payload provider.
    assert_eq!(settings["defaultProvider"], "moonshotai-cn");
    assert_eq!(settings["defaultModel"], "kimi-k3");
}

fn file_stamp(path: &Path) -> (Vec<u8>, Option<std::time::SystemTime>) {
    let bytes = fs::read(path).unwrap_or_default();
    let mtime = fs::metadata(path).ok().and_then(|m| m.modified().ok());
    (bytes, mtime)
}

fn assert_untouched(before: &(Vec<u8>, Option<std::time::SystemTime>), path: &Path) {
    let after = file_stamp(path);
    assert_eq!(before.0, after.0, "{} content must be byte-identical", path.display());
    assert_eq!(before.1, after.1, "{} mtime must be unchanged", path.display());
}

#[test]
fn pi_runtime_settings_only_writes_keys_and_never_touches_auth_or_models() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let agent_dir = home.join(".pi").join("agent");
    fs::create_dir_all(&agent_dir).unwrap();
    fs::write(agent_dir.join("auth.json"), r#"{"zai-coding-cn":{"key":"sk-secret-0001"}}"#).unwrap();
    fs::write(
        agent_dir.join("models.json"),
        r#"{"providers":{"zai-coding-cn":{"baseUrl":"https://keep.test"}}}"#,
    )
    .unwrap();
    let auth_before = file_stamp(&agent_dir.join("auth.json"));
    let models_before = file_stamp(&agent_dir.join("models.json"));

    let settings = ProfileRuntimeSettings {
        default_model: Some("glm-5.4".into()),
        default_thinking_level: Some("high".into()),
        model_thinking_levels: HashMap::from([
            ("glm-5.4".to_string(), "high".to_string()),
            ("zai/glm-5.3".to_string(), "low".to_string()),
        ]),
        subagent_model: Some("zhipu/glm-5.3-flash".into()),
        subagent_thinking_level: Some("low".into()),
        auto_compact_enabled: Some(true),
        auto_compact_trigger_tokens: Some(600_000),
        auto_compact_keep_recent_tokens: Some(20_000),
        model_compact_overrides: HashMap::new(),
        ..Default::default()
    };
    let ctx = RuntimeApplyContext {
        is_third_party_api: true,
        provider_id: Some("zai-coding-cn".into()),
        model_windows: HashMap::from([
            ("glm-5.4".to_string(), 1_048_576),
            ("glm-5.3-flash".to_string(), 128_000),
        ]),
        ..Default::default()
    };

    let touched = PiProvider
        .apply_runtime_settings_only(&home, &settings, &ctx)
        .unwrap();
    assert_eq!(touched, vec![agent_dir.join("settings.json")]);

    let settings_val: Value = serde_json::from_str(
        &fs::read_to_string(agent_dir.join("settings.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(settings_val["defaultModel"], "glm-5.4");
    assert_eq!(settings_val["defaultThinkingLevel"], "high");
    assert_eq!(settings_val["modelThinkingLevels"]["zai-coding-cn/glm-5.4"], "high");
    assert_eq!(settings_val["modelThinkingLevels"]["zai/glm-5.3"], "low");
    let sub = &settings_val["subagents"];
    assert_eq!(sub["defaultModel"], "glm-5.3-flash");
    assert!(sub.get("defaultProvider").is_none());
    assert_eq!(sub["defaultThinking"], "low");
    assert_eq!(sub["agentOverrides"]["scout"]["thinking"], "low");
    assert_eq!(sub["agentOverrides"]["researcher"]["thinking"], "low");
    let comp = &settings_val["compaction"];
    assert_eq!(comp["enabled"], true);
    assert_eq!(comp["keepRecentTokens"], 20_000);
    // glm-5.4 window 1048576 - trigger 600000 = 448576; the small-window
    // model (128000 <= 448576) forces the global reserve to Pi's floor and
    // per-model overrides carry the derived reserves.
    assert_eq!(comp["reserveTokens"], 16_384);
    assert_eq!(comp["modelOverrides"]["zai-coding-cn/glm-5.4"]["reserveTokens"], 448_576);
    assert!(comp["modelOverrides"]
        .as_object()
        .unwrap()
        .keys()
        .all(|k| k != "zai-coding-cn/glm-5.3-flash"));

    // AT2 red line: auth.json / models.json untouched byte-for-byte + mtime.
    assert_untouched(&auth_before, &agent_dir.join("auth.json"));
    assert_untouched(&models_before, &agent_dir.join("models.json"));
}

#[test]
fn pi_runtime_settings_single_window_writes_reserve_and_clears_on_none() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let agent_dir = home.join(".pi").join("agent");
    fs::create_dir_all(&agent_dir).unwrap();
    fs::write(
        agent_dir.join("settings.json"),
        r#"{"defaultProjectTrust":"all","packages":["p1"],"defaultTools":{"keep":true},"extensionChangelogVersions":{"x":"1"},"defaultThinkingLevel":"stale","modelThinkingLevels":{"stale":"low"},"subagents":{"defaultModel":"stale","defaultProvider":"old","defaultThinking":"high","agentOverrides":{"scout":{"thinking":"high"},"plan":{"model":"keep"}}},"compaction":{"reserveTokens":999999,"modelOverrides":{"stale":{"reserveTokens":1}},"keepSystemPrompt":true}}"#,
    )
    .unwrap();

    // Trigger with a single window: reserve = window - trigger.
    let settings = ProfileRuntimeSettings {
        default_model: Some("glm-5.4".into()),
        auto_compact_trigger_tokens: Some(600_000),
        ..Default::default()
    };
    let ctx = RuntimeApplyContext {
        is_third_party_api: true,
        provider_id: Some("zai-coding-cn".into()),
        model_windows: HashMap::from([("glm-5.4".to_string(), 1_048_576)]),
        ..Default::default()
    };
    PiProvider
        .apply_runtime_settings_only(&home, &settings, &ctx)
        .unwrap();
    let val: Value = serde_json::from_str(
        &fs::read_to_string(agent_dir.join("settings.json")).unwrap(),
    )
    .unwrap();
    // Unknown window (default 1M) - trigger = 400000 for the global reserve
    // here: glm-5.4 IS in model_windows so reserve = 1048576-600000 = 448576.
    assert_eq!(val["compaction"]["reserveTokens"], 448_576);
    assert!(val["compaction"].get("modelOverrides").is_none());

    // D3 (S6): manual per-model values are TRIGGER tokens; with no known
    // window for glm-5.3 the 1M default applies, so reserve =
    // 1_000_000 - 120_000 = 880_000 (never written verbatim).
    let with_overrides = ProfileRuntimeSettings {
        auto_compact_trigger_tokens: Some(600_000),
        model_compact_overrides: HashMap::from([("glm-5.3".to_string(), 120_000)]),
        ..Default::default()
    };
    PiProvider
        .apply_runtime_settings_only(&home, &with_overrides, &ctx)
        .unwrap();
    let val: Value = serde_json::from_str(
        &fs::read_to_string(agent_dir.join("settings.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(val["compaction"]["reserveTokens"], 16_384);
    assert_eq!(
        val["compaction"]["modelOverrides"]["zai-coding-cn/glm-5.3"]["reserveTokens"],
        880_000
    );

    // All-clear settings remove the managed keys but preserve user blocks.
    let cleared = ProfileRuntimeSettings::default();
    assert!(cleared.is_empty());
    PiProvider
        .apply_runtime_settings_only(&home, &cleared, &ctx)
        .unwrap();
    let val: Value = serde_json::from_str(
        &fs::read_to_string(agent_dir.join("settings.json")).unwrap(),
    )
    .unwrap();
    assert!(val.get("defaultThinkingLevel").is_none());
    assert!(val.get("modelThinkingLevels").is_none());
    let sub = &val["subagents"];
    assert!(sub.get("defaultModel").is_none());
    assert!(sub.get("defaultProvider").is_none());
    assert!(sub.get("defaultThinking").is_none());
    assert!(sub["agentOverrides"]["scout"].get("thinking").is_none());
    assert_eq!(sub["agentOverrides"]["plan"]["model"], "keep");
    let comp = &val["compaction"];
    assert!(comp.get("reserveTokens").is_none());
    assert!(comp.get("modelOverrides").is_none());
    assert_eq!(comp["keepSystemPrompt"], true);
    // User-owned top-level blocks must survive untouched.
    assert_eq!(val["defaultProjectTrust"], "all");
    assert_eq!(val["packages"], serde_json::json!(["p1"]));
    assert_eq!(val["defaultTools"]["keep"], true);
    assert_eq!(val["extensionChangelogVersions"]["x"], "1");

    // No default_model anywhere: fresh home stays file-free (no auth.json).
    let fresh = tempdir().unwrap();
    let auth_path = fresh.path().join("home").join(".pi").join("agent").join("auth.json");
    PiProvider
        .apply_runtime_settings_only(
            &fresh.path().join("home"),
            &ProfileRuntimeSettings {
                default_thinking_level: Some("low".into()),
                ..Default::default()
            },
            &ctx,
        )
        .unwrap();
    assert!(!auth_path.exists());
    assert!(!fresh.path().join("home").join(".pi").join("agent").join("auth.json").exists());
}

// D3 (S6) red line 5：面板无表态（autoCompactEnabled=None）时，用户手设的
// `compaction.enabled: false` 必须原样保留（true/缺省同样不动），
// 非托管兄弟键保留；只有面板显式 Some(bool) 才覆盖。
#[test]
fn pi_runtime_settings_none_preserves_manual_compaction_enabled_false() {
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("settings.json");
    let ctx = RuntimeApplyContext {
        is_third_party_api: true,
        provider_id: Some("zai-coding-cn".into()),
        model_windows: HashMap::new(),
        ..Default::default()
    };

    // ① 用户手设的 false 保留；Pi 自有键 keepSystemPrompt 也保留。
    fs::write(
        &path,
        r#"{"compaction":{"enabled":false,"keepSystemPrompt":true},"defaultProjectTrust":"keep"}"#,
    )
    .unwrap();
    assert!(apply_runtime_settings_to_settings_path(
        &path,
        &ProfileRuntimeSettings::default(),
        &ctx
    )
    .unwrap());
    let val: Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(val["compaction"]["enabled"], false);
    assert_eq!(val["compaction"]["keepSystemPrompt"], true);
    assert_eq!(val["defaultProjectTrust"], "keep");

    // ② 只有 enabled:false 的 compaction 也原样保留（绝不整键移除）。
    fs::write(&path, r#"{"compaction":{"enabled":false}}"#).unwrap();
    assert!(apply_runtime_settings_to_settings_path(
        &path,
        &ProfileRuntimeSettings::default(),
        &ctx
    )
    .unwrap());
    let val: Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(val["compaction"]["enabled"], false);

    // ③ 原值 true 不动。
    fs::write(&path, r#"{"compaction":{"enabled":true}}"#).unwrap();
    apply_runtime_settings_to_settings_path(
        &path,
        &ProfileRuntimeSettings::default(),
        &ctx,
    )
    .unwrap();
    let val: Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(val["compaction"]["enabled"], true);

    // ④ 面板显式 Some(false) 仍写 enabled=false（面板表态优先）。
    fs::write(&path, r#"{"compaction":{"enabled":true}}"#).unwrap();
    let explicit_off = ProfileRuntimeSettings {
        auto_compact_enabled: Some(false),
        ..Default::default()
    };
    apply_runtime_settings_to_settings_path(&path, &explicit_off, &ctx).unwrap();
    let val: Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(val["compaction"]["enabled"], false);

    // ⑤ 面板显式 Some(true) 可重新打开用户手设的 false。
    let explicit_on = ProfileRuntimeSettings {
        auto_compact_enabled: Some(true),
        ..Default::default()
    };
    apply_runtime_settings_to_settings_path(&path, &explicit_on, &ctx).unwrap();
    let val: Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(val["compaction"]["enabled"], true);
}

#[test]
fn pi_runtime_settings_isolated_dir_gets_same_channel() {
    let tmp = tempdir().unwrap();
    let inst_dir = tmp.path().join("inst-rt");
    let settings = ProfileRuntimeSettings {
        default_model: Some("glm-5.4".into()),
        subagent_model: Some("glm-5.3-flash".into()),
        ..Default::default()
    };
    let ctx = RuntimeApplyContext {
        is_third_party_api: true,
        provider_id: Some("zai-coding-cn".into()),
        model_windows: HashMap::new(),
        ..Default::default()
    };
    PiProvider
        .apply_runtime_settings_to_isolated_dir(&inst_dir, &settings, &ctx)
        .unwrap();
    let val: Value = serde_json::from_str(
        &fs::read_to_string(inst_dir.join("agent").join("settings.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(val["defaultModel"], "glm-5.4");
    assert_eq!(val["subagents"]["defaultModel"], "glm-5.3-flash");
    assert!(!inst_dir.join("agent").join("auth.json").exists());
    assert!(!inst_dir.join("agent").join("models.json").exists());
}

#[test]
fn pi_runtime_settings_enabled_models_syncs_models_json_in_place() {
    // D-155: platform never writes pi models.json or auth.json from enabled_models.
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let agent_dir = home.join(".pi").join("agent");
    fs::create_dir_all(&agent_dir).unwrap();
    fs::write(agent_dir.join("auth.json"), r#"{"zai-coding-cn":{"key":"sk-secret-keep"}}"#).unwrap();
    let orig_models = r#"{"providers":{"zai-coding-cn":{"baseUrl":"https://keep.test","apiKey":"sk-keep-123456","api":"anthropic-messages","models":[{"id":"glm-5.4"},{"id":"glm-5.3"}]}}}"#;
    fs::write(agent_dir.join("models.json"), orig_models).unwrap();
    let auth_before = file_stamp(&agent_dir.join("auth.json"));
    let models_before = file_stamp(&agent_dir.join("models.json"));
    let ctx = RuntimeApplyContext { is_third_party_api: true, provider_id: Some("zai-coding-cn".into()), ..Default::default() };
    let settings = ProfileRuntimeSettings { enabled_models: Some(vec![RuntimeModelOption { id: "glm-new".into(), ..Default::default() }]), ..Default::default() };
    let touched = PiProvider.apply_runtime_settings_only(&home, &settings, &ctx).unwrap();
    assert!(touched.is_empty());
    assert_untouched(&auth_before, &agent_dir.join("auth.json"));
    assert_untouched(&models_before, &agent_dir.join("models.json"));
}

/// I-071 (AT1 ①, C038 R1a): global-channel ctx (`is_third_party_api =
/// false`, `provider_id = None` — the only shape the gate opens) three
/// states on `settings.json["enabledModels"]`: a 5-entry multi-vendor
/// list with one duplicate writes exactly the order-preserving deduped
/// array; `None` preserves the written key; a list that filters to empty
/// (blank ids / `Some(vec![])`) removes the key — an empty array is never
/// written; bare ids stay bare while qualified ids stay verbatim in the
/// provider-less global ctx; any single-card ctx (official or
/// third-party, both bind a provider id) never touches the shared key.
#[test]
fn pi_global_runtime_settings_enabled_models_write_clear_none_preserve() {
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("settings.json");
    fs::write(&path, r#"{"defaultProjectTrust":"keep"}"#).unwrap();
    let ctx = RuntimeApplyContext {
        is_third_party_api: false,
        provider_id: None,
        model_windows: HashMap::new(),
        ..Default::default()
    };
    let om = |id: &str| RuntimeModelOption {
        id: id.to_string(),
        ..Default::default()
    };
    let expected = serde_json::json!([
        "zai-coding-cn/glm-5.4",
        "kimi-coding/kimi-k3",
        "deepseek/deepseek-chat",
        "kimi-coding/kimi-k2",
    ]);

    // ① 5 entries (1 duplicate) → exact order-preserving dedup write.
    let write_five = ProfileRuntimeSettings {
        enabled_models: Some(vec![
            om("zai-coding-cn/glm-5.4"),
            om("kimi-coding/kimi-k3"),
            om("deepseek/deepseek-chat"),
            om("zai-coding-cn/glm-5.4"),
            om("kimi-coding/kimi-k2"),
        ]),
        ..Default::default()
    };
    assert!(apply_runtime_settings_to_settings_path(&path, &write_five, &ctx).unwrap());
    let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(val["enabledModels"], expected);
    assert_eq!(val["defaultProjectTrust"], "keep");

    // ② `None` leaves the written key untouched.
    assert!(apply_runtime_settings_to_settings_path(
        &path,
        &ProfileRuntimeSettings::default(),
        &ctx
    )
    .unwrap());
    let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(val["enabledModels"], expected);

    // ③ Blank ids filter to empty → key removed; the same holds for
    // `Some(vec![])` even though the key is already absent (no empty
    // array is ever written).
    let blanks = ProfileRuntimeSettings {
        enabled_models: Some(vec![om(""), om("   ")]),
        ..Default::default()
    };
    assert!(apply_runtime_settings_to_settings_path(&path, &blanks, &ctx).unwrap());
    let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert!(val.get("enabledModels").is_none());
    let empty = ProfileRuntimeSettings {
        enabled_models: Some(Vec::new()),
        ..Default::default()
    };
    assert!(apply_runtime_settings_to_settings_path(&path, &empty, &ctx).unwrap());
    let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert!(val.get("enabledModels").is_none());
    assert_eq!(val["defaultProjectTrust"], "keep");

    // ④ Provider-less global ctx: bare ids stay bare, qualified ids stay
    // verbatim; order follows the snapshot.
    let mixed = ProfileRuntimeSettings {
        enabled_models: Some(vec![om("glm-5.3"), om("zai-coding-cn/glm-5.4")]),
        ..Default::default()
    };
    assert!(apply_runtime_settings_to_settings_path(&path, &mixed, &ctx).unwrap());
    let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        val["enabledModels"],
        serde_json::json!(["glm-5.3", "zai-coding-cn/glm-5.4"])
    );

    // ⑤ C038 R1a gate: single-card contexts bind a provider id and never
    // touch the shared key — official (false, Some) and third-party
    // (true, Some) both stay silent (stage-028 models.json channel owns
    // the per-card enabled list).
    fs::write(&path, r#"{"defaultProjectTrust":"keep"}"#).unwrap();
    for (is_third_party, label) in [(false, "official"), (true, "third-party")] {
        let card_ctx = RuntimeApplyContext {
            is_third_party_api: is_third_party,
            provider_id: Some("zai-coding-cn".into()),
            model_windows: HashMap::new(),
            ..Default::default()
        };
        assert!(
            apply_runtime_settings_to_settings_path(&path, &write_five, &card_ctx).unwrap(),
            "{label} card must keep rewriting the untouched file"
        );
        let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert!(val.get("enabledModels").is_none(), "{label} card leaked enabledModels");
        assert_eq!(val["defaultProjectTrust"], "keep");
    }
}


#[test]
fn pi_runtime_settings_isolated_dir_syncs_enabled_models_json() {
    // D-155: isolated dir models.json is never rewritten by enabled_models.
    let tmp = tempdir().unwrap();
    let inst_dir = tmp.path().join("inst-enabled");
    let agent_dir = inst_dir.join("agent");
    fs::create_dir_all(&agent_dir).unwrap();
    let orig = r#"{"providers":{"zai-coding-cn":{"apiKey":"sk-iso-keep","models":[{"id":"glm-old","name":"Old"}]}}}"#;
    fs::write(agent_dir.join("models.json"), orig).unwrap();
    let settings = ProfileRuntimeSettings { enabled_models: Some(vec![RuntimeModelOption { id: "glm-5.4".into(), ..Default::default() }]), ..Default::default() };
    let ctx = RuntimeApplyContext { is_third_party_api: true, provider_id: Some("zai-coding-cn".into()), ..Default::default() };
    PiProvider.apply_runtime_settings_to_isolated_dir(&inst_dir, &settings, &ctx).unwrap();
    assert_eq!(fs::read_to_string(agent_dir.join("models.json")).unwrap(), orig);
    assert!(!agent_dir.join("auth.json").exists());
}

// ==================== I-064：零写 models.json 与多厂商共存 ====================

/// 门禁扩为 `provider_is_builtin` 后：全部原生内置 id（含 6 个
/// 单协议厂商）在 `piNativeBuiltin=true` + 默认端点 + 无显式模型时，
/// models.json 绝不写入该厂商节点（零写不变式，含已有 keepme 节点
/// 原样保留）。
#[test]
fn pi_native_builtin_skip_gate_zero_writes_for_all_native_ids() {
    let cases: Vec<(&str, &str)> = vec![
        ("zai-coding-cn", "https://open.bigmodel.cn/api/coding/paas/v4"),
        ("zai", "https://api.z.ai/api/coding/paas/v4"),
        ("deepseek", "https://api.deepseek.com"),
        ("moonshotai", "https://api.moonshot.ai/v1"),
        ("moonshotai-cn", "https://api.moonshot.cn/v1"),
        ("kimi-coding", "https://api.kimi.com/coding/v1"),
        ("opencode", "https://opencode.ai/zen/v1"),
        ("opencode-go", "https://opencode.ai/zen/go/v1"),
    ];
    for (pid, base_url) in cases {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let agent_dir = home.join(".pi").join("agent");
        fs::create_dir_all(&agent_dir).unwrap();
        fs::write(
            agent_dir.join("models.json"),
            r#"{"providers":{"keepme":{"baseUrl":"https://keep.test"}}}"#,
        )
        .unwrap();
        let mut provider_options = HashMap::new();
        provider_options.insert("piNativeBuiltin".to_string(), "true".to_string());
        provider_options.insert("piProviderId".to_string(), pid.to_string());
        let payload = SecretPayload {
            api_key: Some(format!("sk-s048-{pid}")),
            base_url: Some(base_url.to_string()),
            model: Some("glm-5.3-flash".into()),
            provider_options,
            ..Default::default()
        };
        PiProvider.apply_to_default(&home, &payload).unwrap();
        let models: Value = serde_json::from_str(
            &fs::read_to_string(agent_dir.join("models.json")).unwrap(),
        )
        .unwrap();
        assert!(
            models["providers"].get(pid).is_none(),
            "native builtin {pid} must never gain a models.json node"
        );
        assert_eq!(models["providers"]["keepme"]["baseUrl"], "https://keep.test");
        let auth: Value = serde_json::from_str(
            &fs::read_to_string(agent_dir.join("auth.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(auth[pid]["key"], format!("sk-s048-{pid}"));
    }
}

/// I-072 (AT1 ③, C037 R1): the native-builtin zero-write gate
/// self-heals a stale `models.json.providers[pid]` node left by an older
/// non-zero-write run — zai-coding-cn / kimi-coding / deepseek all clear
/// exactly their own node via the coexist channel while other vendors'
/// nodes survive; a clean dir never gains a models.json.
#[test]
fn pi_native_builtin_zero_write_gate_self_heals_stale_provider_nodes() {
    let cases: Vec<(&str, &str)> = vec![
        ("zai-coding-cn", "https://open.bigmodel.cn/api/coding/paas/v4"),
        ("kimi-coding", "https://api.kimi.com/coding/v1"),
        ("deepseek", "https://api.deepseek.com"),
    ];
    for (pid, base_url) in cases {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("agent");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("models.json"),
            format!(
                r#"{{"providers":{{"{pid}":{{"baseUrl":"https://stale.example.com","apiKey":"sk-stale","api":"openai-completions","models":[{{"id":"stale-model"}}]}},"keepme":{{"baseUrl":"https://keep.test"}}}}}}"#
            ),
        )
        .unwrap();
        let mut provider_options = HashMap::new();
        provider_options.insert("piNativeBuiltin".to_string(), "true".to_string());
        provider_options.insert("piProviderId".to_string(), pid.to_string());
        let payload = SecretPayload {
            api_key: Some(format!("sk-s052-{pid}")),
            base_url: Some(base_url.to_string()),
            model: Some("glm-5.3-flash".into()),
            provider_options,
            ..Default::default()
        };
        apply_pi_provider_coexist_in(&dir, &payload).unwrap();
        let models: Value = serde_json::from_str(
            &fs::read_to_string(dir.join("models.json")).unwrap(),
        )
        .unwrap();
        assert!(
            models["providers"].get(pid).is_none(),
            "stale node for {pid} must self-heal away"
        );
        assert_eq!(
            models["providers"]["keepme"]["baseUrl"],
            "https://keep.test",
            "other vendors must survive for {pid}"
        );
        assert_eq!(models["providers"].as_object().unwrap().len(), 1);
        // The coexist channel still attaches the key in auth.json.
        let auth: Value =
            serde_json::from_str(&fs::read_to_string(dir.join("auth.json")).unwrap())
                .unwrap();
        assert_eq!(auth[pid]["key"], format!("sk-s052-{pid}"));
    }

    // Clean dir: the zero-write invariant holds — no models.json is
    // created, auth.json still carries the key.
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("agent");
    fs::create_dir_all(&dir).unwrap();
    let mut provider_options = HashMap::new();
    provider_options.insert("piNativeBuiltin".to_string(), "true".to_string());
    provider_options.insert("piProviderId".to_string(), "zai-coding-cn".to_string());
    let payload = SecretPayload {
        api_key: Some("sk-s052-clean".into()),
        base_url: Some("https://open.bigmodel.cn/api/coding/paas/v4".into()),
        model: Some("glm-5.3-flash".into()),
        provider_options,
        ..Default::default()
    };
    apply_pi_provider_coexist_in(&dir, &payload).unwrap();
    assert!(
        !dir.join("models.json").exists(),
        "clean dir must stay zero-create for models.json"
    );
    assert!(dir.join("auth.json").exists());
}

/// opencode / opencode-go 多端点白名单：精确等值（归一化 trim/小写/去尾
/// 斜杠），非前缀包含 —— `/zen/go` 绝不误配 `/zen/goofy`；opencode 不吃
/// opencode-go 的端点，反之亦然。
#[test]
fn pi_builtin_default_base_url_opencode_multi_url_whitelist() {
    for url in [
        "https://opencode.ai/zen/go",
        "https://opencode.ai/zen/go/v1",
        "https://opencode.ai/inference/go",
        "https://opencode.ai/zen/go/",
        "HTTPS://OPENCODE.AI/ZEN/GO/V1",
    ] {
        assert!(
            is_builtin_default_base_url("opencode-go", Some(url)),
            "opencode-go should accept {url}"
        );
    }
    for url in [
        "https://opencode.ai/zen",
        "https://opencode.ai/zen/v1",
        "https://opencode.ai/inference",
        "https://opencode.ai/zen/",
    ] {
        assert!(
            is_builtin_default_base_url("opencode", Some(url)),
            "opencode should accept {url}"
        );
    }
    // 反例：非白名单端点、前缀近似、跨厂商端点。
    assert!(!is_builtin_default_base_url("opencode-go", Some("https://opencode.ai/zen/goofy")));
    assert!(!is_builtin_default_base_url("opencode-go", Some("https://opencode.ai/zen")));
    assert!(!is_builtin_default_base_url("opencode", Some("https://opencode.ai/zen/go")));
    assert!(!is_builtin_default_base_url("opencode", Some("https://relay.example.com/zen")));
    assert!(!is_builtin_default_base_url("kimi-coding", Some("https://relay.example.com")));
    // 缺省（None）仍视为默认端点。
    assert!(is_builtin_default_base_url("opencode-go", None));
}

/// C675/C676 全矩阵：全部原生自带 provider × 官方/空/自定义地址
/// × 有无补充模型 × 旧节点带受管三项与用户自加字段（`headers`）。
/// 断言官方/空地址自愈清理、无补充且无用户字段时删节点、有用户字段
/// 时保留、其他供应商不变、幂等、永不落回 OpenAI 默认、auth.json
/// key 完整；自定义中转地址照旧写入。
#[test]
fn pi_c675_builtin_matrix_official_empty_custom_supplement_user_fields() {
    let vendors: Vec<(&str, &str)> = vec![
        ("zai-coding-cn", "https://open.bigmodel.cn/api/coding/paas/v4"),
        ("zai", "https://api.z.ai/api/coding/paas/v4"),
        ("deepseek", "https://api.deepseek.com"),
        ("kimi-coding", "https://api.kimi.com/coding/v1"),
        ("opencode-go", "https://opencode.ai/zen/go/v1"),
        ("opencode", "https://opencode.ai/zen/v1"),
        ("moonshotai", "https://api.moonshot.ai/v1"),
        ("moonshotai-cn", "https://api.moonshot.cn/v1"),
    ];
    for (pid, official) in &vendors {
        for (addr_label, addr) in [
            ("official", Some(official.to_string())),
            ("empty", None),
            ("custom", Some("https://relay.example.com/v1".to_string())),
        ] {
            for supplement in [false, true] {
                for with_user_fields in [false, true] {
                    let tmp = tempdir().unwrap();
                    let home = tmp.path().join("home");
                    let agent_dir = home.join(".pi").join("agent");
                    fs::create_dir_all(&agent_dir).unwrap();
                    let other = json!({
                        "baseUrl": "https://keep.test",
                        "apiKey": "keep-key",
                        "api": "openai-completions",
                        "models": [{"id": "keep-model"}]
                    });
                    let mut node = json!({
                        "baseUrl": official,
                        "apiKey": "sk-old-stale",
                        "api": "openai-completions",
                        "name": "Old Name",
                        "models": [{"id": "stale-model"}]
                    });
                    if with_user_fields {
                        node["headers"] = json!({"X-Test": "1"});
                        node["authHeader"] = json!(true);
                    }
                    fs::write(
                        agent_dir.join("models.json"),
                        serde_json::to_string_pretty(
                            &json!({"providers": {*pid: node, "keepme": other.clone()}}),
                        )
                        .unwrap(),
                    )
                    .unwrap();

                    let mut provider_options = HashMap::new();
                    provider_options.insert("piProviderId".to_string(), pid.to_string());
                    provider_options.insert("piNativeBuiltin".to_string(), "true".to_string());
                    if supplement {
                        provider_options.insert(
                            "piModelConfigs".to_string(),
                            json!([
                                {"id": "extra-supplement-model"},
                                {"id": "builtin-inherit-model", "builtinInherit": true}
                            ])
                            .to_string(),
                        );
                    }
                    let api_key = format!("sk-matrix-{pid}");
                    let payload = SecretPayload {
                        api_key: Some(api_key.clone()),
                        base_url: addr.clone(),
                        model: Some("some-default-model".into()),
                        provider_options,
                        ..Default::default()
                    };
                    let label = format!(
                        "{pid}/{addr_label}/supplement={supplement}/user={with_user_fields}"
                    );
                    PiProvider.apply_to_default(&home, &payload).unwrap();

                    let auth: Value = serde_json::from_str(
                        &fs::read_to_string(agent_dir.join("auth.json")).unwrap(),
                    )
                    .unwrap();
                    assert_eq!(auth[*pid]["key"], api_key, "{label} auth key");
                    assert_eq!(auth[*pid]["type"], "api_key", "{label}");

                    let raw_after =
                        fs::read_to_string(agent_dir.join("models.json")).unwrap();
                    assert!(
                        !raw_after.contains("https://api.openai.com/v1"),
                        "{label} must never fall back to OpenAI default"
                    );
                    assert!(
                        !raw_after.contains("sk-old-stale"),
                        "{label} stale apiKey must be gone"
                    );
                    let models: Value = serde_json::from_str(&raw_after).unwrap();
                    assert_eq!(
                        models["providers"]["keepme"], other,
                        "{label} other vendor must be unchanged"
                    );
                    let entry = models["providers"].get(*pid);
                    if addr_label == "custom" {
                        let entry = entry.expect("custom node must exist");
                        assert_eq!(entry["baseUrl"], "https://relay.example.com/v1", "{label}");
                        assert_eq!(entry["apiKey"], api_key, "{label}");
                        assert_eq!(entry["api"], "openai-completions", "{label}");
                        if supplement {
                            let ids: Vec<&str> = entry["models"]
                                .as_array()
                                .unwrap()
                                .iter()
                                .map(|m| m["id"].as_str().unwrap())
                                .collect();
                            assert_eq!(ids, vec!["extra-supplement-model"], "{label}");
                            assert!(entry["models"][0].get("apiKey").is_none(), "{label}");
                        } else {
                            assert!(entry.get("models").is_none(), "{label}");
                        }
                    } else if supplement {
                        let entry = entry.expect("supplement node must exist");
                        for key in ["baseUrl", "apiKey", "api"] {
                            assert!(entry.get(key).is_none(), "{label} must not write {key}");
                        }
                        let ids: Vec<&str> = entry["models"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|m| m["id"].as_str().unwrap())
                            .collect();
                        assert_eq!(ids, vec!["extra-supplement-model"], "{label}");
                        assert!(entry["models"][0].get("apiKey").is_none(), "{label}");
                    } else if with_user_fields {
                        let entry = entry.expect("user-field node must survive");
                        for key in ["baseUrl", "apiKey", "api", "models"] {
                            assert!(entry.get(key).is_none(), "{label} must delete {key}");
                        }
                    } else {
                        assert!(entry.is_none(), "{label} node must be deleted");
                    }
                    if with_user_fields && addr_label != "custom" || with_user_fields && addr_label == "custom" {
                        if let Some(entry) = entry {
                            assert_eq!(entry["headers"]["X-Test"], "1", "{label}");
                        } else if addr_label != "custom" && !supplement {
                            panic!("{label} user fields lost");
                        }
                    }

                    // Idempotent: second identical apply is byte-stable.
                    PiProvider.apply_to_default(&home, &payload).unwrap();
                    let raw_second =
                        fs::read_to_string(agent_dir.join("models.json")).unwrap();
                    assert_eq!(raw_second, raw_after, "{label} must be idempotent");
                }
            }
        }
    }

    // kimi coding-global: api.kimi.ai is a non-default endpoint for
    // kimi-coding (pi builtin only points at api.kimi.com) — written
    // verbatim with piNativeBuiltin=false, models key omitted.
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let agent_dir = home.join(".pi").join("agent");
    fs::create_dir_all(&agent_dir).unwrap();
    fs::write(
        agent_dir.join("models.json"),
        r#"{"providers":{"kimi-coding":{"baseUrl":"https://api.kimi.com/coding/v1","apiKey":"sk-old","api":"openai-completions","models":[{"id":"stale"}],"headers":{"X-Test":"1"}},"keepme":{"baseUrl":"https://keep.test"}}}"#,
    )
    .unwrap();
    let payload = SecretPayload {
        api_key: Some("sk-kimi-global-1".into()),
        base_url: Some("https://api.kimi.ai/coding/v1".into()),
        model: Some("kimi-for-coding".into()),
        provider_options: HashMap::from([
            ("piProviderId".to_string(), "kimi-coding".to_string()),
            ("piNativeBuiltin".to_string(), "false".to_string()),
        ]),
        ..Default::default()
    };
    PiProvider.apply_to_default(&home, &payload).unwrap();
    let models: Value =
        serde_json::from_str(&fs::read_to_string(agent_dir.join("models.json")).unwrap())
            .unwrap();
    let entry = &models["providers"]["kimi-coding"];
    assert_eq!(entry["baseUrl"], "https://api.kimi.ai/coding/v1");
    assert_eq!(entry["apiKey"], "sk-kimi-global-1");
    assert_eq!(entry["api"], "openai-completions");
    assert!(entry.get("models").is_none());
    assert_eq!(entry["headers"]["X-Test"], "1");
    assert_eq!(models["providers"]["keepme"]["baseUrl"], "https://keep.test");

    // Fresh home: official/empty without supplement creates no
    // models.json at all; with supplement it creates a models-only node.
    for (addr, supplement, expect_file) in [
        (None::<String>, false, false),
        (Some("https://opencode.ai/zen/go/v1".to_string()), false, false),
        (None::<String>, true, true),
    ] {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let mut opts = HashMap::new();
        opts.insert("piProviderId".to_string(), "opencode-go".to_string());
        if supplement {
            opts.insert(
                "piModelConfigs".to_string(),
                json!([{"id": "extra-supplement-model"}]).to_string(),
            );
        }
        let payload = SecretPayload {
            api_key: Some("sk-fresh-1".into()),
            base_url: addr,
            model: Some("deepseek-v4.1-flash".into()),
            provider_options: opts,
            ..Default::default()
        };
        PiProvider.apply_to_default(&home, &payload).unwrap();
        let models_path = home.join(".pi/agent/models.json");
        assert_eq!(models_path.exists(), expect_file, "fresh supplement={supplement}");
        if expect_file {
            let models: Value =
                serde_json::from_str(&fs::read_to_string(&models_path).unwrap()).unwrap();
            let entry = &models["providers"]["opencode-go"];
            assert!(entry.get("baseUrl").is_none());
            assert!(entry.get("apiKey").is_none());
            assert!(entry.get("api").is_none());
            assert_eq!(entry["models"][0]["id"], "extra-supplement-model");
        }
    }
}

/// C675 §4.2: with a real `pi` binary on PATH, an isolated temp HOME +
/// fake key (auth.json + merge-generated models.json) must still list
/// the builtin provider's models and the supplemental model. Without
/// a `pi` binary the test prints an explicit skip and passes.
#[test]
fn pi_c675_real_pi_cli_list_models_shows_builtin_and_supplement() {
    let pi_bin = std::env::var_os("PATH")
        .map(|paths| {
            std::env::split_paths(&paths)
                .map(|dir| dir.join("pi"))
                .find(|candidate| candidate.is_file())
        })
        .unwrap_or(None);
    let Some(pi_bin) = pi_bin else {
        eprintln!("SKIP pi_c675_real_pi_cli_list_models: `pi` binary not found on PATH");
        return;
    };
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let agent_dir = home.join(".pi").join("agent");
    let payload = SecretPayload {
        api_key: Some("tk-fake-for-list-models".into()),
        base_url: None,
        model: Some("deepseek-v4.1-flash".into()),
        provider_options: HashMap::from([
            ("piProviderId".to_string(), "opencode-go".to_string()),
            (
                "piModelConfigs".to_string(),
                json!([{"id": "extra-supplement-model"}]).to_string(),
            ),
        ]),
        ..Default::default()
    };
    PiProvider.apply_to_default(&home, &payload).unwrap();
    let models: Value =
        serde_json::from_str(&fs::read_to_string(agent_dir.join("models.json")).unwrap())
            .unwrap();
    assert!(models["providers"]["opencode-go"].get("baseUrl").is_none());

    let mut child = std::process::Command::new(&pi_bin)
        .arg("--list-models")
        .env("HOME", &home)
        .env("PI_CODING_AGENT_DIR", &agent_dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn pi --list-models");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let output = loop {
        match child.try_wait() {
            Ok(Some(_)) => break child.wait_with_output().expect("pi output"),
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Ok(None) => {
                let _ = child.kill();
                panic!("pi --list-models timed out after 30s");
            }
            Err(e) => panic!("waiting for pi --list-models failed: {e}"),
        }
    };
    // wait_with_output after try_wait(Some) re-waits; normalize by
    // re-reading status through output.status when available.
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert!(
        output.status.success(),
        "pi --list-models must succeed in isolated HOME: {stderr}"
    );
    assert!(
        stdout.contains("opencode-go"),
        "builtin provider models must still list: {stdout}"
    );
    assert!(
        stdout.contains("extra-supplement-model"),
        "supplemental model must be visible: {stdout}"
    );
}

/// 非默认端点（如 kimi-coding 配 `https://api.kimi.ai/coding/v1`）：
/// 不满足门禁 → 走内置分支，节点仅含 `{baseUrl, apiKey, api}`（及可选
/// name）且删除 `models` 键（含清掉旧残留数组）。
#[test]
fn pi_native_builtin_custom_endpoint_writes_override_node_without_models() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let agent_dir = home.join(".pi").join("agent");
    fs::create_dir_all(&agent_dir).unwrap();
    fs::write(
        agent_dir.join("models.json"),
        r#"{"providers":{"kimi-coding":{"baseUrl":"https://old","apiKey":"old","api":"openai-completions","models":[{"id":"stale-model"}]}}}"#,
    )
    .unwrap();
    let mut provider_options = HashMap::new();
    provider_options.insert("piNativeBuiltin".to_string(), "true".to_string());
    let payload = SecretPayload {
        api_key: Some("sk-kimi-relay-9001".into()),
        base_url: Some("https://api.kimi.ai/coding/v1".into()),
        model: Some("kimi-k3".into()),
        provider_options,
        ..Default::default()
    };
    PiProvider.apply_to_default(&home, &payload).unwrap();
    let models: Value = serde_json::from_str(
        &fs::read_to_string(agent_dir.join("models.json")).unwrap(),
    )
    .unwrap();
    let entry = &models["providers"]["kimi-coding"];
    assert_eq!(entry["baseUrl"], "https://api.kimi.ai/coding/v1");
    assert_eq!(entry["apiKey"], "sk-kimi-relay-9001");
    assert_eq!(entry["api"], "openai-completions");
    assert!(entry.get("models").is_none(), "旧残留 models 数组必须清掉");
}

/// `read_pi_auth_providers` / `read_pi_auth_provider_keys`：多键并存、
/// oauth 与 `!command` 形态 → None、缺文件/坏 JSON/非对象 → 空。
#[test]
fn read_pi_auth_providers_and_keys_parse_shapes() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let agent_dir = home.join(".pi").join("agent");
    // 缺文件。
    assert!(read_pi_auth_providers(&home).is_empty());
    assert!(read_pi_auth_provider_keys(&home).is_empty());

    fs::create_dir_all(&agent_dir).unwrap();
    fs::write(
        agent_dir.join("auth.json"),
        r#"{
                "zai-coding-cn": {"type":"api_key","key":"sk-zai-live-1"},
                "kimi-coding": {"type":"oauth","access":"at","refresh":"rt","expires":123},
                "deepseek": {"type":"api_key","key":"!command pickup"},
                "opencode-go": {"type":"api_key","key":"  "},
                "broken": "not-an-object"
            }"#,
    )
    .unwrap();
    let providers = read_pi_auth_providers(&home);
    let expected: std::collections::BTreeSet<String> = [
        "zai-coding-cn",
        "kimi-coding",
        "deepseek",
        "opencode-go",
        "broken",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    assert_eq!(providers, expected);

    let keys = read_pi_auth_provider_keys(&home);
    assert_eq!(keys.get("zai-coding-cn"), Some(&Some("sk-zai-live-1".to_string())));
    assert_eq!(keys.get("kimi-coding"), Some(&None));
    assert_eq!(keys.get("deepseek"), Some(&None));
    assert_eq!(keys.get("opencode-go"), Some(&None));
    assert_eq!(keys.get("broken"), Some(&None));

    // 坏 JSON → 空。
    fs::write(agent_dir.join("auth.json"), "not json {{{").unwrap();
    assert!(read_pi_auth_providers(&home).is_empty());
    assert!(read_pi_auth_provider_keys(&home).is_empty());
}

/// I-164: `read_pi_auth_oauth_providers_in` 只读识别 OAuth 订阅供应商——
/// 仅 `access`、仅 `refresh`、双齐全均收录（`type` 大小写不敏感）；空/空白
/// token、`api_key` 条目不混入；缺文件/坏 JSON 安全返回空；结果去重排序
/// 且绝不透出 token 值。
#[test]
fn read_pi_auth_oauth_providers_in_recognizes_oauth_shapes_only() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("agent");
    // 缺文件 → 空。
    assert!(read_pi_auth_oauth_providers_in(&dir).is_empty());

    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("auth.json"),
        r#"{
                "openai-codex": {"type":"oauth","access":"acc-token-1"},
                "anthropic": {"type":"OAUTH","refresh":"ref-token-1"},
                "github-copilot": {"type":"OAuth","access":"acc-2","refresh":"ref-2"},
                "empty-access": {"type":"oauth","access":"   ","refresh":""},
                "no-tokens": {"type":"oauth","expires":123},
                "api-vendor": {"type":"api_key","key":"sk-api-1"},
                "oauth-bad-token-type": {"type":"oauth","access":123}
            }"#,
    )
    .unwrap();
    let providers = read_pi_auth_oauth_providers_in(&dir);
    assert_eq!(
        providers,
        vec![
            "anthropic".to_string(),
            "github-copilot".to_string(),
            "openai-codex".to_string()
        ],
        "仅 OAuth 且 access/refresh 至少一个非空才收录，去重排序: {providers:?}"
    );
    // token 值绝不出现在返回值中。
    let joined = providers.join(",");
    assert!(!joined.contains("acc-token-1") && !joined.contains("ref-token-1"));

    // 坏 JSON → 空。
    fs::write(dir.join("auth.json"), "not json {{{").unwrap();
    assert!(read_pi_auth_oauth_providers_in(&dir).is_empty());

    // 非对象根 → 空。
    fs::write(dir.join("auth.json"), r#"["openai-codex"]"#).unwrap();
    assert!(read_pi_auth_oauth_providers_in(&dir).is_empty());
}

/// `apply_pi_provider_coexist`：合并不清旧厂商；stage-049 红线 ——
/// settings.json 绝不创建也绝不修改（字节级 + mtime），老默认模型纹丝不动。
#[test]
fn apply_pi_provider_coexist_merges_and_never_overwrites_default_provider() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let agent_dir = home.join(".pi").join("agent");
    fs::create_dir_all(&agent_dir).unwrap();
    fs::write(
        agent_dir.join("auth.json"),
        r#"{"zai-coding-cn":{"type":"api_key","key":"sk-old-zai"},"extra-key":true}"#,
    )
    .unwrap();
    fs::write(
        agent_dir.join("settings.json"),
        r#"{"defaultProvider":"zai-coding-cn","defaultModel":"glm-5.4","theme":"dark"}"#,
    )
    .unwrap();
    let settings_before =
        (fs::read(agent_dir.join("settings.json")).unwrap(), {
            fs::metadata(agent_dir.join("settings.json"))
                .unwrap()
                .modified()
                .unwrap()
        });

    // 即使 payload 带 piExclusiveProvider=true，共存通道也强制视为 false。
    let mut provider_options = HashMap::new();
    provider_options.insert("piProviderId".to_string(), "kimi-coding".to_string());
    provider_options.insert("piNativeBuiltin".to_string(), "true".to_string());
    provider_options.insert("piExclusiveProvider".to_string(), "true".to_string());
    let payload = SecretPayload {
        api_key: Some("sk-kimi-live-2".into()),
        base_url: Some("https://api.kimi.com/coding/v1".into()),
        model: Some("kimi-k3".into()),
        provider_options,
        ..Default::default()
    };
    apply_pi_provider_coexist(&home, &payload).unwrap();

    let auth: Value = serde_json::from_str(
        &fs::read_to_string(agent_dir.join("auth.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(auth["zai-coding-cn"]["key"], "sk-old-zai");
    assert_eq!(auth["kimi-coding"]["key"], "sk-kimi-live-2");
    assert_eq!(auth["extra-key"], true, "未知字段原样保留");

    // settings.json 字节与 mtime 完全不动。
    let settings_after =
        (fs::read(agent_dir.join("settings.json")).unwrap(), {
            fs::metadata(agent_dir.join("settings.json"))
                .unwrap()
                .modified()
                .unwrap()
        });
    assert_eq!(settings_before.0, settings_after.0);
    assert_eq!(settings_before.1, settings_after.1);

    // 原生内置 + 默认端点 → models.json 零写入（文件保持不存在）。
    assert!(!agent_dir.join("models.json").exists());

    // Stage-049 红线：缺 settings.json 的干净 home 也绝不创建该文件
    // （新建/接入新供应商时老默认模型纹丝不动，全局默认走面板
    // pi-family-runtime-settings.json 通道）。
    let tmp2 = tempdir().unwrap();
    let home2 = tmp2.path().join("home");
    let mut opts2 = HashMap::new();
    opts2.insert("piProviderId".to_string(), "deepseek".to_string());
    let payload2 = SecretPayload {
        api_key: Some("sk-deepseek-live-3".into()),
        base_url: Some("https://api.deepseek.com".into()),
        model: Some("deepseek-chat".into()),
        provider_options: opts2,
        ..Default::default()
    };
    apply_pi_provider_coexist(&home2, &payload2).unwrap();
    assert!(
        !home2.join(".pi/agent/settings.json").exists(),
        "coexist 通道绝不创建 settings.json"
    );
    let auth2: Value = serde_json::from_str(
        &fs::read_to_string(home2.join(".pi/agent/auth.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(auth2["deepseek"]["key"], "sk-deepseek-live-3");

    // Stage-049 红线：已有（含空串 defaultProvider）settings.json 字节
    // 与 mtime 完全不动 —— 即便内容是空串默认也不覆写。
    fs::create_dir_all(home2.join(".pi/agent")).unwrap();
    fs::write(
        home2.join(".pi/agent/settings.json"),
        r#"{"defaultProvider":""}"#,
    )
    .unwrap();
    let settings_before = (
        fs::read(home2.join(".pi/agent/settings.json")).unwrap(),
        fs::metadata(home2.join(".pi/agent/settings.json"))
            .unwrap()
            .modified()
            .unwrap(),
    );
    apply_pi_provider_coexist(&home2, &payload2).unwrap();
    let settings_after = (
        fs::read(home2.join(".pi/agent/settings.json")).unwrap(),
        fs::metadata(home2.join(".pi/agent/settings.json"))
            .unwrap()
            .modified()
            .unwrap(),
    );
    assert_eq!(settings_before.0, settings_after.0);
    assert_eq!(settings_before.1, settings_after.1);
}

/// Stage-049：`pi_family_dir` 物理隔离 + `_in` 版本在 OMP 目录下的
/// 对称行为 —— Pi 写入绝不串写 `.omp/agent`，反之亦然；OMP 的
/// apply/remove 同样严守 settings.json 红线。
#[test]
fn pi_family_dir_isolates_pi_and_omp_and_in_variants_symmetric() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    assert_eq!(
        pi_family_dir(&home, AgentKind::Pi),
        home.join(".pi").join("agent")
    );
    assert_eq!(
        pi_family_dir(&home, AgentKind::Omp),
        home.join(".omp").join("agent")
    );

    let payload_pi = SecretPayload {
        api_key: Some("sk-omp-iso-pi-1".into()),
        base_url: Some("https://api.deepseek.com".into()),
        model: Some("deepseek-chat".into()),
        ..Default::default()
    };
    let mut omp_opts = HashMap::new();
    omp_opts.insert("piProviderId".to_string(), "kimi-coding".to_string());
    let payload_omp = SecretPayload {
        api_key: Some("sk-omp-iso-omp-1".into()),
        base_url: Some("https://api.kimi.com/coding/v1".into()),
        model: Some("kimi-k3".into()),
        provider_options: omp_opts,
        ..Default::default()
    };

    let pi_dir = pi_family_dir(&home, AgentKind::Pi);
    let omp_dir = pi_family_dir(&home, AgentKind::Omp);
    apply_pi_provider_coexist_in(&pi_dir, &payload_pi).unwrap();
    apply_pi_provider_coexist_in(&omp_dir, &payload_omp).unwrap();

    // 各自目录写入各自的 provider，物理零串写。
    let pi_auth: Value =
        serde_json::from_str(&fs::read_to_string(pi_dir.join("auth.json")).unwrap()).unwrap();
    let omp_auth: Value =
        serde_json::from_str(&fs::read_to_string(omp_dir.join("auth.json")).unwrap()).unwrap();
    assert_eq!(pi_auth["deepseek"]["key"], "sk-omp-iso-pi-1");
    assert!(pi_auth.get("kimi-coding").is_none());
    assert_eq!(omp_auth["kimi-coding"]["key"], "sk-omp-iso-omp-1");
    assert!(omp_auth.get("deepseek").is_none());

    // 两套目录都严守 settings.json 红线：文件绝不创建。
    assert!(!pi_dir.join("settings.json").exists());
    assert!(!omp_dir.join("settings.json").exists());

    // keys 读取同目录隔离。
    let pi_keys = read_pi_auth_provider_keys_in(&pi_dir);
    let omp_keys = read_pi_auth_provider_keys_in(&omp_dir);
    assert_eq!(pi_keys.get("deepseek"), Some(&Some("sk-omp-iso-pi-1".to_string())));
    assert!(pi_keys.get("kimi-coding").is_none());
    assert_eq!(
        omp_keys.get("kimi-coding"),
        Some(&Some("sk-omp-iso-omp-1".to_string()))
    );
    assert!(omp_keys.get("deepseek").is_none());

    // OMP detach：只删目标厂商，他厂与未知字段保留；settings.json 仍不存在。
    fs::write(
        omp_dir.join("auth.json"),
        r#"{"kimi-coding":{"type":"api_key","key":"sk-omp-iso-omp-1"},"zai-coding-cn":{"type":"api_key","key":"sk-keep-zai"},"meta":{"note":"keep"}}"#,
    )
    .unwrap();
    remove_pi_provider_in(&omp_dir, "kimi-coding").unwrap();
    let omp_auth_after: Value =
        serde_json::from_str(&fs::read_to_string(omp_dir.join("auth.json")).unwrap()).unwrap();
    assert!(omp_auth_after.get("kimi-coding").is_none());
    assert_eq!(omp_auth_after["zai-coding-cn"]["key"], "sk-keep-zai");
    assert_eq!(omp_auth_after["meta"]["note"], "keep");
    assert!(!omp_dir.join("settings.json").exists());
}

/// Stage-049：`read_runtime_settings_from_settings_path` 零写入回显 ——
/// defaultProvider+defaultModel 合并为限定 id、思考档位/子代理/compaction
/// 沿既有映射、缺失文件 → 全默认且 enabledModels=None；文件字节与 mtime
/// 完全不动。
#[test]
fn read_runtime_settings_from_settings_path_echoes_without_writing() {
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("settings.json");

    // 缺失文件 → 全默认。
    let echo = read_runtime_settings_from_settings_path(&path);
    assert!(echo.is_empty());
    assert!(echo.enabled_models.is_none());
    assert!(!path.exists(), "零写入：缺失文件绝不创建");

    fs::write(
        &path,
        r#"{
                "defaultProvider": "zai-coding-cn",
                "defaultModel": "glm-5.4",
                "defaultThinkingLevel": "high",
                "modelThinkingLevels": {"zai-coding-cn/glm-5.4": "low"},
                "subagents": {"defaultModel": "glm-5.3-flash", "defaultThinking": "low", "agentOverrides": {"plan": {"model": "keep"}}},
                "compaction": {"enabled": true, "keepRecentTokens": 20000, "reserveTokens": 448576},
                "defaultProjectTrust": "all"
            }"#,
    )
    .unwrap();
    let before = (
        fs::read(&path).unwrap(),
        fs::metadata(&path).unwrap().modified().unwrap(),
    );
    let echo = read_runtime_settings_from_settings_path(&path);
    assert_eq!(echo.default_model.as_deref(), Some("zai-coding-cn/glm-5.4"));
    assert_eq!(echo.default_thinking_level.as_deref(), Some("high"));
    assert_eq!(
        echo.model_thinking_levels.get("zai-coding-cn/glm-5.4"),
        Some(&"low".to_string())
    );
    assert_eq!(echo.subagent_model.as_deref(), Some("glm-5.3-flash"));
    assert_eq!(echo.subagent_thinking_level.as_deref(), Some("low"));
    assert_eq!(echo.auto_compact_enabled, Some(true));
    assert_eq!(echo.auto_compact_keep_recent_tokens, Some(20_000));
    // reserveTokens 是派生值，绝不回填 trigger 槽位。
    assert_eq!(echo.auto_compact_trigger_tokens, None);
    // 回显绝不自动灌入 enabledModels。
    assert!(echo.enabled_models.is_none());
    let after = (
        fs::read(&path).unwrap(),
        fs::metadata(&path).unwrap().modified().unwrap(),
    );
    assert_eq!(before.0, after.0);
    assert_eq!(before.1, after.1);

    // model 已含 `/` → 原样；provider 缺失 → 裸 id 原样。
    fs::write(&path, r#"{"defaultProvider":"p1","defaultModel":"p2/m3"}"#).unwrap();
    let echo = read_runtime_settings_from_settings_path(&path);
    assert_eq!(echo.default_model.as_deref(), Some("p2/m3"));
    fs::write(&path, r#"{"defaultModel":"bare-model"}"#).unwrap();
    let echo = read_runtime_settings_from_settings_path(&path);
    assert_eq!(echo.default_model.as_deref(), Some("bare-model"));

    // 坏 JSON → 全默认。
    fs::write(&path, "not json {{{").unwrap();
    let echo = read_runtime_settings_from_settings_path(&path);
    assert!(echo.is_empty());
    assert!(echo.enabled_models.is_none());
}

/// `remove_pi_provider_from_default`：只删目标厂商键，其余厂商与未知
/// 字段原样保留；settings.json 不动；文件缺失 → Ok(())。
#[test]
fn remove_pi_provider_from_default_keeps_other_providers_and_unknown_fields() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    // 文件缺失 → Ok。
    remove_pi_provider_from_default(&home, "zai-coding-cn").unwrap();

    let agent_dir = home.join(".pi").join("agent");
    fs::create_dir_all(&agent_dir).unwrap();
    fs::write(
        agent_dir.join("auth.json"),
        r#"{"zai-coding-cn":{"type":"api_key","key":"sk-gone"},"kimi-coding":{"type":"api_key","key":"sk-keep-kimi"},"meta":{"note":"keep"}}"#,
    )
    .unwrap();
    fs::write(
        agent_dir.join("models.json"),
        r#"{"providers":{"zai-coding-cn":{"baseUrl":"https://gone","apiKey":"sk-gone","models":[{"id":"glm-x"}]},"kimi-coding":{"baseUrl":"https://keep","apiKey":"sk-keep-kimi","models":[{"id":"kimi-y"}]},"unknown-node":{"custom":1}},"unknownTop":42}"#,
    )
    .unwrap();
    fs::write(
        agent_dir.join("settings.json"),
        r#"{"defaultProvider":"zai-coding-cn","defaultModel":"glm-x"}"#,
    )
    .unwrap();
    let settings_before = fs::read(agent_dir.join("settings.json")).unwrap();

    remove_pi_provider_from_default(&home, "zai-coding-cn").unwrap();

    let auth: Value = serde_json::from_str(
        &fs::read_to_string(agent_dir.join("auth.json")).unwrap(),
    )
    .unwrap();
    assert!(auth.get("zai-coding-cn").is_none());
    assert_eq!(auth["kimi-coding"]["key"], "sk-keep-kimi");
    assert_eq!(auth["meta"]["note"], "keep");

    let models: Value = serde_json::from_str(
        &fs::read_to_string(agent_dir.join("models.json")).unwrap(),
    )
    .unwrap();
    assert!(models["providers"].get("zai-coding-cn").is_none());
    assert_eq!(models["providers"]["kimi-coding"]["baseUrl"], "https://keep");
    assert_eq!(models["providers"]["unknown-node"]["custom"], 1);
    assert_eq!(models["unknownTop"], 42);

    assert_eq!(fs::read(agent_dir.join("settings.json")).unwrap(), settings_before);
}

/// `apply_runtime_settings_to_settings_path`：`default_model` 含 `/` 且
/// 左右均非空 → 拆分写 `defaultProvider` + `defaultModel`；不带 `/` 或
/// 有一侧为空 → 行为不变（不动 defaultProvider）。
#[test]
fn pi_runtime_settings_default_model_provider_split() {
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("settings.json");
    let ctx = RuntimeApplyContext {
        is_third_party_api: true,
        provider_id: None,
        model_windows: HashMap::new(),
        ..Default::default()
    };

    // ① 拆分。
    fs::write(&path, r#"{"defaultProvider":"old","defaultModel":"old-model"}"#).unwrap();
    apply_runtime_settings_to_settings_path(
        &path,
        &ProfileRuntimeSettings {
            default_model: Some("zai-coding-cn/glm-5.3-flash".into()),
            ..Default::default()
        },
        &ctx,
    )
    .unwrap();
    let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(val["defaultProvider"], "zai-coding-cn");
    assert_eq!(val["defaultModel"], "glm-5.3-flash");

    // ② 不带 / → 不拆分，defaultProvider 不动。
    fs::write(&path, r#"{"defaultProvider":"old","defaultModel":"x"}"#).unwrap();
    apply_runtime_settings_to_settings_path(
        &path,
        &ProfileRuntimeSettings {
            default_model: Some("glm-5.4".into()),
            ..Default::default()
        },
        &ctx,
    )
    .unwrap();
    let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(val["defaultProvider"], "old");
    assert_eq!(val["defaultModel"], "glm-5.4");

    // ③ 一侧为空 → 不拆分（原样写入 defaultModel）。
    for broken in ["/glm-5.4", "zai/"] {
        fs::write(&path, r#"{"defaultProvider":"old"}"#).unwrap();
        apply_runtime_settings_to_settings_path(
            &path,
            &ProfileRuntimeSettings {
                default_model: Some(broken.into()),
                ..Default::default()
            },
            &ctx,
        )
        .unwrap();
        let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(val["defaultProvider"], "old", "broken={broken}");
        assert_eq!(val["defaultModel"], broken, "broken={broken}");
    }
}

/// I-081：`prune_pi_provider_from_runtime_settings` 纯函数 —— 归属
/// `<pid>/*` 的 enabled 条目 / 思考档键 / 压缩覆盖键全部剔除，归属的
/// `default_model` / `subagent_model` 置空；其它厂商条目与裸 id 原样
/// 保留；重复 prune 幂等（返回 false）。
#[test]
fn prune_pi_provider_from_runtime_settings_prunes_owned_and_keeps_others() {
    let mut settings = ProfileRuntimeSettings {
        default_model: Some("zai-coding-cn/glm-5.4".into()),
        default_thinking_level: Some("high".into()),
        model_thinking_levels: HashMap::from([
            ("zai-coding-cn/glm-5.4".to_string(), "high".to_string()),
            ("kimi-coding/kimi-k3".to_string(), "low".to_string()),
            ("bare-model".to_string(), "medium".to_string()),
        ]),
        subagent_model: Some("zai-coding-cn/glm-5.3-flash".into()),
        subagent_thinking_level: Some("low".into()),
        auto_compact_enabled: Some(true),
        auto_compact_trigger_tokens: None,
        auto_compact_keep_recent_tokens: None,
        model_compact_overrides: HashMap::from([
            ("zai-coding-cn/glm-5.4".to_string(), 200_000),
            ("kimi-coding/kimi-k3".to_string(), 256_000),
        ]),
        enabled_models: Some(vec![
            RuntimeModelOption {
                id: "zai-coding-cn/glm-5.4".to_string(),
                ..Default::default()
            },
            RuntimeModelOption {
                id: "kimi-coding/kimi-k3".to_string(),
                ..Default::default()
            },
            RuntimeModelOption {
                id: "bare-model".to_string(),
                ..Default::default()
            },
        ]),
        ..Default::default()
    };

    assert!(prune_pi_provider_from_runtime_settings(&mut settings, "zai-coding-cn"));

    // 归属条目全部清掉。
    let enabled: Vec<String> = settings
        .enabled_models
        .as_ref()
        .unwrap()
        .iter()
        .map(|o| o.id.clone())
        .collect();
    assert_eq!(enabled, vec!["kimi-coding/kimi-k3".to_string(), "bare-model".to_string()]);
    assert!(settings.model_thinking_levels.get("zai-coding-cn/glm-5.4").is_none());
    assert_eq!(settings.model_thinking_levels.get("kimi-coding/kimi-k3").map(String::as_str), Some("low"));
    assert_eq!(settings.model_thinking_levels.get("bare-model").map(String::as_str), Some("medium"));
    assert!(settings.model_compact_overrides.get("zai-coding-cn/glm-5.4").is_none());
    assert_eq!(settings.model_compact_overrides.get("kimi-coding/kimi-k3"), Some(&256_000));
    // 归属的默认/子代理槽位置空，其它槽位（含思考档全局键）不动。
    assert_eq!(settings.default_model, None);
    assert_eq!(settings.subagent_model, None);
    assert_eq!(settings.default_thinking_level.as_deref(), Some("high"));
    assert_eq!(settings.subagent_thinking_level.as_deref(), Some("low"));
    assert_eq!(settings.auto_compact_enabled, Some(true));

    // 幂等：再 prune 一次无变化。
    assert!(!prune_pi_provider_from_runtime_settings(&mut settings, "zai-coding-cn"));

    // 空 provider id / 裸 id 不匹配任何归属。
    let mut minimal = ProfileRuntimeSettings {
        default_model: Some("bare-model".into()),
        ..Default::default()
    };
    assert!(!prune_pi_provider_from_runtime_settings(&mut minimal, "zai-coding-cn"));
    assert!(!prune_pi_provider_from_runtime_settings(&mut minimal, "  "));
    assert_eq!(minimal.default_model.as_deref(), Some("bare-model"));
}

/// I-081：`prune_pi_provider_from_settings_path` 落盘 twin ——
/// enabledModels / modelThinkingLevels / compaction.modelOverrides 剔除
/// `<pid>/*` 项且删空删键；`defaultProvider == pid` 或 `defaultModel`
/// 以 `<pid>/` 开头 → 两键同时移除；`subagents.defaultModel` 归属 →
/// 移除；其它厂商与用户自有键原样保留。
#[test]
fn prune_pi_provider_from_settings_path_prunes_qualified_entries_and_emptied_keys() {
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("settings.json");
    fs::write(
        &path,
        r#"{
  "theme": "dark",
  "enabledModels": ["zai-coding-cn/glm-5.4", "kimi-coding/kimi-k3", "bare-model"],
  "modelThinkingLevels": {"zai-coding-cn/glm-5.4": "high", "kimi-coding/kimi-k3": "low"},
  "defaultProvider": "zai-coding-cn",
  "defaultModel": "glm-5.4",
  "defaultThinkingLevel": "high",
  "subagents": {"defaultModel": "zai-coding-cn/glm-5.3-flash", "defaultThinking": "low"},
  "compaction": {"enabled": true, "keepRecentTokens": 20000, "modelOverrides": {"zai-coding-cn/glm-5.4": {"reserveTokens": 100000}, "kimi-coding/kimi-k3": {"reserveTokens": 60000}}}
}"#,
    )
    .unwrap();

    assert!(prune_pi_provider_from_settings_path(&path, "zai-coding-cn").unwrap());

    let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    // enabledModels 剔除归属项后保留其余（未删空）。
    assert_eq!(
        val["enabledModels"],
        json!(["kimi-coding/kimi-k3", "bare-model"])
    );
    // modelThinkingLevels 保留其它厂商键。
    assert!(val["modelThinkingLevels"].get("zai-coding-cn/glm-5.4").is_none());
    assert_eq!(val["modelThinkingLevels"]["kimi-coding/kimi-k3"], "low");
    // defaultProvider 命中 → defaultProvider + defaultModel 双双移除。
    assert!(val.get("defaultProvider").is_none());
    assert!(val.get("defaultModel").is_none());
    // subagents.defaultModel 归属 → 移除，defaultThinking 保留。
    assert!(val["subagents"].get("defaultModel").is_none());
    assert_eq!(val["subagents"]["defaultThinking"], "low");
    // compaction.modelOverrides 剔除归属项（未删空），compaction 兄弟键保留。
    assert!(val["compaction"]["modelOverrides"].get("zai-coding-cn/glm-5.4").is_none());
    assert_eq!(
        val["compaction"]["modelOverrides"]["kimi-coding/kimi-k3"]["reserveTokens"],
        60000
    );
    assert_eq!(val["compaction"]["enabled"], true);
    assert_eq!(val["compaction"]["keepRecentTokens"], 20000);
    // 用户自有键零触碰。
    assert_eq!(val["theme"], "dark");
    assert_eq!(val["defaultThinkingLevel"], "high");

    // 幂等：再 prune 无变化。
    assert!(!prune_pi_provider_from_settings_path(&path, "zai-coding-cn").unwrap());

    // defaultModel 以 `<pid>/` 开头（defaultProvider 缺席）→ 两键同删；
    // enabledModels 删空则整键删除；modelThinkingLevels 删空则整键删除。
    fs::write(
        &path,
        r#"{
  "enabledModels": ["kimi-coding/kimi-k3"],
  "modelThinkingLevels": {"kimi-coding/kimi-k3": "low"},
  "defaultModel": "kimi-coding/kimi-k3",
  "compaction": {"modelOverrides": {"kimi-coding/kimi-k3": {"reserveTokens": 60000}}}
}"#,
    )
    .unwrap();
    assert!(prune_pi_provider_from_settings_path(&path, "kimi-coding").unwrap());
    let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert!(val.get("enabledModels").is_none());
    assert!(val.get("modelThinkingLevels").is_none());
    assert!(val.get("defaultModel").is_none());
    assert!(val.get("defaultProvider").is_none());
    // 删空的 modelOverrides 键被删除；compaction 包装对象本身保留（契约
    // 只要求 modelOverrides 删空删键），变为空对象无害于 Pi 默认语义。
    let compaction = val.get("compaction").and_then(Value::as_object);
    assert!(compaction.is_some_and(|comp| comp.get("modelOverrides").is_none()));
}

/// I-081：prune 零写边界 —— 文件缺失不创建、无归属条目不重写（字节
/// 不变）、非对象/坏 JSON 不改写。
#[test]
fn prune_pi_provider_from_settings_path_noop_keeps_file_byte_identical() {
    let tmp = tempdir().unwrap();
    let missing = tmp.path().join("missing").join("settings.json");
    assert!(!prune_pi_provider_from_settings_path(&missing, "zai-coding-cn").unwrap());
    assert!(!missing.exists(), "missing file must not be created");

    let path = tmp.path().join("settings.json");
    let body = r#"{"theme":"dark","enabledModels":["kimi-coding/kimi-k3"],"modelThinkingLevels":{"kimi-coding/kimi-k3":"low"}}"#;
    fs::write(&path, body).unwrap();
    assert!(!prune_pi_provider_from_settings_path(&path, "zai-coding-cn").unwrap());
    assert_eq!(fs::read(&path).unwrap(), body.as_bytes());

    fs::write(&path, "not json at all").unwrap();
    assert!(!prune_pi_provider_from_settings_path(&path, "zai-coding-cn").unwrap());
    assert_eq!(fs::read(&path).unwrap(), b"not json at all");
}

/// I-084 回归（verifier R1 独立对抗复现）：生产写路径把
/// `subagents.defaultModel` 截成裸模型名落盘；默认厂商被撤时，裸名子代理
/// 模型必须随 `defaultProvider`/`defaultModel` 一并级联清除，
/// `subagents.defaultThinking` 等用户键原样保留。
#[test]
fn prune_pi_provider_settings_path_removes_bare_subagent_default_model_r1_regression() {
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("settings.json");
    // 完全复刻 verifier R1 输入：无全局运行配置文件、无 enabledModels。
    fs::write(
        &path,
        r#"{
  "defaultProvider": "zai-coding-cn",
  "defaultModel": "glm-5.4",
  "subagents": {"defaultModel": "glm-5.3-flash", "defaultThinking": "low"}
}"#,
    )
    .unwrap();

    assert!(prune_pi_provider_from_settings_path(&path, "zai-coding-cn").unwrap());

    let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert!(val.get("defaultProvider").is_none());
    assert!(val.get("defaultModel").is_none());
    // 裸 subagents.defaultModel 归属被撤默认厂商 → 随双键级联清除。
    assert!(val["subagents"].get("defaultModel").is_none());
    assert_eq!(val["subagents"]["defaultThinking"], "low");

    // 幂等：再 prune 无变化（零写入）。
    assert!(!prune_pi_provider_from_settings_path(&path, "zai-coding-cn").unwrap());
}

/// I-084 回归：跨厂商裸 `subagents.defaultModel` 保护 —— 裸名归属存留
/// 厂商（enabledModels / modelThinkingLevels 仍带其限定条目）时不得误删；
/// 同时 `subagents.defaultProvider == pid` 一并清除、defaultThinking 保留。
#[test]
fn prune_pi_provider_settings_path_keeps_bare_subagent_model_of_surviving_provider() {
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("settings.json");
    fs::write(
        &path,
        r#"{
  "defaultProvider": "zai-coding-cn",
  "defaultModel": "glm-5.4",
  "enabledModels": ["zai-coding-cn/glm-5.4", "deepseek/deepseek-chat"],
  "modelThinkingLevels": {"zai-coding-cn/glm-5.4": "high", "deepseek/deepseek-chat": "low"},
  "subagents": {"defaultModel": "deepseek-chat", "defaultProvider": "zai-coding-cn", "defaultThinking": "medium"}
}"#,
    )
    .unwrap();

    assert!(prune_pi_provider_from_settings_path(&path, "zai-coding-cn").unwrap());

    let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    // 被撤厂商默认双键与限定条目照旧清除。
    assert!(val.get("defaultProvider").is_none());
    assert!(val.get("defaultModel").is_none());
    assert_eq!(val["enabledModels"], json!(["deepseek/deepseek-chat"]));
    assert!(val["modelThinkingLevels"].get("zai-coding-cn/glm-5.4").is_none());
    assert_eq!(val["modelThinkingLevels"]["deepseek/deepseek-chat"], "low");
    // 裸 subagents.defaultModel 归属存留厂商 deepseek → 原样保留。
    assert_eq!(val["subagents"]["defaultModel"], "deepseek-chat");
    assert!(val["subagents"].get("defaultProvider").is_none());
    assert_eq!(val["subagents"]["defaultThinking"], "medium");
}

/// I-083 回归：`subagent_thinking_level` 写入/清空必须覆盖 pi-subagents
/// 全部 6 个内置 frontmatter 硬编码 `thinking:` 的角色，且不误伤自定义
/// 用户 `agentOverrides` 角色键。
#[test]
fn pi_runtime_settings_subagent_thinking_covers_all_six_builtin_slots() {
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("settings.json");
    let ctx = RuntimeApplyContext {
        is_third_party_api: true,
        provider_id: Some("zai-coding-cn".into()),
        model_windows: HashMap::new(),
        ..Default::default()
    };
    fs::write(
        &path,
        r#"{"subagents":{"agentOverrides":{"custom":{"model":"keep"}}}}"#,
    )
    .unwrap();

    // ① Some("max") → defaultThinking + 全 6 角色 thinking 写入。
    let with_level = ProfileRuntimeSettings {
        subagent_thinking_level: Some("max".into()),
        ..Default::default()
    };
    assert!(apply_runtime_settings_to_settings_path(&path, &with_level, &ctx).unwrap());
    let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    let sub = &val["subagents"];
    assert_eq!(sub["defaultThinking"], "max");
    for slot in PI_SUBAGENT_THINKING_OVERRIDE_SLOTS {
        assert_eq!(
            sub["agentOverrides"][slot]["thinking"], "max",
            "内置角色 '{slot}' 必须携带 thinking 覆盖"
        );
    }
    assert_eq!(sub["agentOverrides"]["custom"]["model"], "keep");

    // ② None → defaultThinking 与全 6 角色 thinking 清理；自定义角色键保留。
    assert!(
        apply_runtime_settings_to_settings_path(&path, &ProfileRuntimeSettings::default(), &ctx)
            .unwrap()
    );
    let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    let sub = &val["subagents"];
    assert!(sub.get("defaultThinking").is_none());
    for slot in PI_SUBAGENT_THINKING_OVERRIDE_SLOTS {
        assert!(
            sub["agentOverrides"][slot].get("thinking").is_none(),
            "内置角色 '{slot}' 的 thinking 必须被清理"
        );
    }
    assert_eq!(sub["agentOverrides"]["custom"]["model"], "keep");
}

// ==================== D3 (088 S6) AT6 pi regression ====================

/// D3 bug 1：`model_compact_overrides` 的值是「触发上限」，写入时必须
/// 换算出 `reserveTokens`（window - trigger，地板 PI_MIN_RESERVE_TOKENS），
/// 与全局触发值同一公式；带 provider 前缀的 key 也能剥离前缀找窗口。
#[test]
fn pi_runtime_settings_model_compact_override_converts_trigger_to_reserve() {
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("settings.json");
    let ctx = RuntimeApplyContext {
        is_third_party_api: true,
        provider_id: Some("zai-coding-cn".into()),
        model_windows: HashMap::from([
            ("glm-5.4".to_string(), 1_048_576),
            ("glm-5.3".to_string(), 200_000),
            ("tiny".to_string(), 100_000),
            ("below-floor".to_string(), 40_000),
        ]),
        ..Default::default()
    };
    let settings = ProfileRuntimeSettings {
        default_model: Some("zai-coding-cn/glm-5.4".into()),
        auto_compact_trigger_tokens: Some(600_000),
        model_compact_overrides: HashMap::from([
            ("glm-5.3".to_string(), 120_000),
            ("glm-5.4".to_string(), 500_000),
            ("tiny".to_string(), 50_000),
            ("below-floor".to_string(), 50_000),
        ]),
        ..Default::default()
    };
    assert!(apply_runtime_settings_to_settings_path(&path, &settings, &ctx).unwrap());
    let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    let comp = &val["compaction"];
    // Two small windows force the global reserve to Pi's floor.
    assert_eq!(comp["reserveTokens"], PI_MIN_RESERVE_TOKENS);
    let overrides = &comp["modelOverrides"];
    assert_eq!(overrides["zai-coding-cn/glm-5.3"]["reserveTokens"], 80_000);
    assert_eq!(overrides["zai-coding-cn/glm-5.4"]["reserveTokens"], 548_576);
    assert_eq!(overrides["zai-coding-cn/tiny"]["reserveTokens"], 50_000);
    assert_eq!(
        overrides["zai-coding-cn/below-floor"]["reserveTokens"],
        PI_MIN_RESERVE_TOKENS
    );
    // The raw trigger values must never leak verbatim.
    assert_ne!(overrides["zai-coding-cn/glm-5.3"]["reserveTokens"], 120_000);
    assert_ne!(overrides["zai-coding-cn/glm-5.4"]["reserveTokens"], 500_000);
}

/// D3 bug 4：逐模型 `keepRecentTokens` 与同一模型的 `reserveTokens` 合并
/// 到同一个对象；仅配置 keep 的模型也会被创建。
#[test]
fn pi_runtime_settings_model_keep_recent_merges_with_reserve_and_creates_object() {
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("settings.json");
    let ctx = RuntimeApplyContext {
        is_third_party_api: true,
        provider_id: Some("zai-coding-cn".into()),
        model_windows: HashMap::from([
            ("glm-5.4".to_string(), 1_048_576),
            ("glm-5.3".to_string(), 128_000),
        ]),
        ..Default::default()
    };
    let settings = ProfileRuntimeSettings {
        auto_compact_trigger_tokens: Some(600_000),
        model_compact_overrides: HashMap::from([("glm-5.4".to_string(), 500_000)]),
        model_keep_recent_overrides: HashMap::from([
            ("glm-5.4".to_string(), 12_000),
            ("glm-5.3".to_string(), 7_000),
        ]),
        ..Default::default()
    };
    assert!(apply_runtime_settings_to_settings_path(&path, &settings, &ctx).unwrap());
    let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    let overrides = &val["compaction"]["modelOverrides"];
    assert_eq!(overrides["zai-coding-cn/glm-5.4"]["reserveTokens"], 548_576);
    assert_eq!(overrides["zai-coding-cn/glm-5.4"]["keepRecentTokens"], 12_000);
    assert_eq!(overrides["zai-coding-cn/glm-5.3"]["keepRecentTokens"], 7_000);
    // Keep-only model: the key object exists and carries no reserve.
    assert!(overrides["zai-coding-cn/glm-5.3"].get("reserveTokens").is_none());
}

/// D3 / R27 P14：全局 ctx（provider_id=None）绝不批量写裸键；无法确定
/// provider 的裸模型键跳过，已限定的键正常写入且不会与裸键重复。
#[test]
fn pi_runtime_settings_global_ctx_never_writes_bare_model_override_keys() {
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("settings.json");
    let ctx = RuntimeApplyContext {
        is_third_party_api: false,
        provider_id: None,
        model_windows: HashMap::from([
            ("zai-coding-cn/glm-5.4".to_string(), 1_048_576),
            ("glm-5.4".to_string(), 1_048_576),
        ]),
        ..Default::default()
    };
    let settings = ProfileRuntimeSettings {
        default_model: Some("zai-coding-cn/glm-5.4".into()),
        auto_compact_trigger_tokens: Some(600_000),
        model_compact_overrides: HashMap::from([
            ("glm-5.3".to_string(), 120_000),
            ("kimi-coding/kimi-k3".to_string(), 100_000),
        ]),
        model_keep_recent_overrides: HashMap::from([
            ("glm-5.2".to_string(), 5_000),
            ("deepseek/deepseek-chat".to_string(), 9_000),
        ]),
        ..Default::default()
    };
    assert!(apply_runtime_settings_to_settings_path(&path, &settings, &ctx).unwrap());
    let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    let overrides = val["compaction"]["modelOverrides"].as_object().unwrap();
    assert!(
        overrides.keys().all(|key| key.contains('/')),
        "modelOverrides must never contain bare keys: {overrides:?}"
    );
    assert_eq!(overrides.len(), 3, "{overrides:?}");
    assert_eq!(
        overrides["zai-coding-cn/glm-5.4"]["reserveTokens"],
        448_576
    );
    assert_eq!(
        overrides["kimi-coding/kimi-k3"]["reserveTokens"],
        900_000
    );
    assert_eq!(
        overrides["deepseek/deepseek-chat"]["keepRecentTokens"],
        9_000
    );
    assert!(overrides.get("glm-5.3").is_none());
    assert!(overrides.get("glm-5.2").is_none());
    assert!(overrides.get("glm-5.4").is_none());
}

/// D3 bug 2：裸模型 id + 已知 provider → `defaultProvider` 与
/// `defaultModel` 成对写入；provider 未知时保持原有单键行为。
#[test]
fn pi_runtime_settings_bare_default_model_pairs_provider() {
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("settings.json");
    fs::write(
        &path,
        r#"{"defaultProvider":"moonshotai-cn","defaultModel":"old-model"}"#,
    )
    .unwrap();
    let with_provider = RuntimeApplyContext {
        is_third_party_api: true,
        provider_id: Some("zai-coding-cn".into()),
        model_windows: HashMap::new(),
        ..Default::default()
    };
    apply_runtime_settings_to_settings_path(
        &path,
        &ProfileRuntimeSettings {
            default_model: Some("glm-5.4".into()),
            ..Default::default()
        },
        &with_provider,
    )
    .unwrap();
    let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(val["defaultProvider"], "zai-coding-cn");
    assert_eq!(val["defaultModel"], "glm-5.4");

    // Provider-less ctx: historical single-key behavior, stale provider stays.
    let without_provider = RuntimeApplyContext {
        is_third_party_api: false,
        provider_id: None,
        model_windows: HashMap::new(),
        ..Default::default()
    };
    apply_runtime_settings_to_settings_path(
        &path,
        &ProfileRuntimeSettings {
            default_model: Some("kimi-k3".into()),
            ..Default::default()
        },
        &without_provider,
    )
    .unwrap();
    let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(val["defaultProvider"], "zai-coding-cn");
    assert_eq!(val["defaultModel"], "kimi-k3");
}

/// D3 bug 5：`pi_subagents_installed == Some(false)` 时整个 `subagents`
/// 块被门控（不创建、不改写）；`Some(true)` / `None` 照常写入。
#[test]
fn pi_runtime_settings_gates_subagents_on_extension_probe() {
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("settings.json");
    let settings = ProfileRuntimeSettings {
        subagent_model: Some("glm-5.3-flash".into()),
        subagent_thinking_level: Some("low".into()),
        ..Default::default()
    };
    let ctx_with = |installed: Option<bool>| RuntimeApplyContext {
        is_third_party_api: true,
        provider_id: Some("zai-coding-cn".into()),
        model_windows: HashMap::new(),
        pi_subagents_installed: installed,
        ..Default::default()
    };

    // Missing extension: no subagents block is created.
    fs::write(&path, r#"{"theme":"dark"}"#).unwrap();
    apply_runtime_settings_to_settings_path(&path, &settings, &ctx_with(Some(false))).unwrap();
    let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert!(val.get("subagents").is_none());
    assert_eq!(val["theme"], "dark");

    // Missing extension: existing user values stay byte-for-value untouched.
    fs::write(
        &path,
        r#"{"subagents":{"defaultModel":"old","defaultProvider":"old-provider","defaultThinking":"high","agentOverrides":{"plan":{"model":"keep"}}}}"#,
    )
    .unwrap();
    apply_runtime_settings_to_settings_path(&path, &settings, &ctx_with(Some(false))).unwrap();
    let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    let sub = &val["subagents"];
    assert_eq!(sub["defaultModel"], "old");
    assert_eq!(sub["defaultProvider"], "old-provider");
    assert_eq!(sub["defaultThinking"], "high");
    assert_eq!(sub["agentOverrides"]["plan"]["model"], "keep");

    // Installed (true) and not-probed (None) both write normally.
    for installed in [Some(true), None] {
        fs::write(&path, r#"{"theme":"dark"}"#).unwrap();
        apply_runtime_settings_to_settings_path(&path, &settings, &ctx_with(installed)).unwrap();
        let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(val["subagents"]["defaultModel"], "glm-5.3-flash", "{installed:?}");
        assert_eq!(val["subagents"]["defaultThinking"], "low", "{installed:?}");
        assert!(val["subagents"].get("defaultProvider").is_none());
    }
}

/// D3 / R27 P13：7 档思考档位全量 passthrough（全局与逐模型）。
#[test]
fn pi_runtime_settings_all_seven_thinking_levels_round_trip() {
    assert_eq!(
        PI_THINKING_LEVELS,
        &["off", "minimal", "low", "medium", "high", "xhigh", "max"]
    );
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("settings.json");
    let ctx = RuntimeApplyContext {
        is_third_party_api: true,
        provider_id: Some("zai-coding-cn".into()),
        model_windows: HashMap::new(),
        ..Default::default()
    };
    for level in PI_THINKING_LEVELS {
        let settings = ProfileRuntimeSettings {
            default_thinking_level: Some((*level).to_string()),
            model_thinking_levels: HashMap::from([
                ("glm-5.4".to_string(), (*level).to_string()),
            ]),
            ..Default::default()
        };
        apply_runtime_settings_to_settings_path(&path, &settings, &ctx).unwrap();
        let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(val["defaultThinkingLevel"], *level, "level={level}");
        assert_eq!(
            val["modelThinkingLevels"]["zai-coding-cn/glm-5.4"],
            *level,
            "level={level}"
        );
    }
}

/// D3 bug 3 回显：`compaction.enabled`（含 false）与逐模型
/// `keepRecentTokens` 读回；派生 `reserveTokens` 仍不回填 trigger。
#[test]
fn read_runtime_settings_echoes_compaction_false_and_per_model_keep_recent() {
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("settings.json");
    fs::write(
        &path,
        r#"{
                "compaction": {
                    "enabled": false,
                    "keepRecentTokens": 1000,
                    "modelOverrides": {
                        "zai-coding-cn/glm-5.4": {"reserveTokens": 448576, "keepRecentTokens": 20000},
                        "kimi-coding/kimi-k3": {"reserveTokens": 60000},
                        "bare": {"keepRecentTokens": 5}
                    }
                }
            }"#,
    )
    .unwrap();
    let echo = read_runtime_settings_from_settings_path(&path);
    assert_eq!(echo.auto_compact_enabled, Some(false));
    assert_eq!(echo.auto_compact_keep_recent_tokens, Some(1_000));
    assert_eq!(
        echo.model_keep_recent_overrides.get("zai-coding-cn/glm-5.4"),
        Some(&20_000)
    );
    assert_eq!(echo.model_keep_recent_overrides.get("bare"), Some(&5));
    assert!(echo
        .model_keep_recent_overrides
        .get("kimi-coding/kimi-k3")
        .is_none());
    assert!(echo.model_compact_overrides.is_empty());
    assert_eq!(echo.auto_compact_trigger_tokens, None);
}

/// D3 bug 5：4 类只读安装证据的正负用例；`settings.json.subagents`
/// 本身绝不作为安装证据（仅回填 runtime_config_present）。
#[test]
fn detect_pi_subagents_in_agent_dir_evidence_matrix() {
    let tmp = tempdir().unwrap();

    // 空目录 + 仅 subagents 运行时配置 → 未安装。
    let only_runtime = tmp.path().join("only-runtime");
    fs::create_dir_all(&only_runtime).unwrap();
    fs::write(
        only_runtime.join("settings.json"),
        r#"{"subagents":{"defaultModel":"glm-5.3-flash"}}"#,
    )
    .unwrap();
    let probe = detect_pi_subagents_in_agent_dir(&only_runtime);
    assert!(!probe.installed);
    assert!(probe.runtime_config_present);
    assert!(probe.version.is_none());

    // ① settings.json packages：字符串。
    let packages_string = tmp.path().join("packages-string");
    fs::create_dir_all(&packages_string).unwrap();
    fs::write(
        packages_string.join("settings.json"),
        r#"{"packages":["npm:pi-subagents@0.90.0"]}"#,
    )
    .unwrap();
    let probe = detect_pi_subagents_in_agent_dir(&packages_string);
    assert!(probe.installed);
    assert_eq!(probe.version.as_deref(), Some("0.90.0"));
    assert_eq!(probe.source.as_deref(), Some("settings.packages"));
    assert!(!probe.runtime_config_present);

    // ① settings.json packages：{ source } 对象。
    let packages_object = tmp.path().join("packages-object");
    fs::create_dir_all(&packages_object).unwrap();
    fs::write(
        packages_object.join("settings.json"),
        r#"{"packages":[{"source":"pi-subagents"},{"source":"other-package"}]}"#,
    )
    .unwrap();
    let probe = detect_pi_subagents_in_agent_dir(&packages_object);
    assert!(probe.installed);
    assert!(probe.version.is_none());

    // ② npm/package.json dependencies。
    let npm_dependency = tmp.path().join("npm-dependency");
    fs::create_dir_all(npm_dependency.join("npm")).unwrap();
    fs::write(
        npm_dependency.join("npm/package.json"),
        r#"{"dependencies":{"pi-subagents":"^0.91.0"}}"#,
    )
    .unwrap();
    let probe = detect_pi_subagents_in_agent_dir(&npm_dependency);
    assert!(probe.installed);
    assert_eq!(probe.version.as_deref(), Some("^0.91.0"));
    assert_eq!(probe.source.as_deref(), Some("npm.package.json"));

    // ③ npm/node_modules manifest：name 不匹配 → 非证据；匹配 → 证据。
    let node_modules = tmp.path().join("node-modules");
    let manifest_dir = node_modules.join("npm/node_modules/pi-subagents");
    fs::create_dir_all(&manifest_dir).unwrap();
    fs::write(
        manifest_dir.join("package.json"),
        r#"{"name":"not-pi-subagents","version":"9.9.9"}"#,
    )
    .unwrap();
    assert!(!detect_pi_subagents_in_agent_dir(&node_modules).installed);
    fs::write(
        manifest_dir.join("package.json"),
        r#"{"name":"pi-subagents","version":"0.92.1"}"#,
    )
    .unwrap();
    let probe = detect_pi_subagents_in_agent_dir(&node_modules);
    assert!(probe.installed);
    assert_eq!(probe.version.as_deref(), Some("0.92.1"));
    assert_eq!(probe.source.as_deref(), Some("npm.node_modules"));

    // ④ last-seen-version.json 文件存在即安装。
    let last_seen = tmp.path().join("last-seen");
    fs::create_dir_all(last_seen.join("pi-subagents")).unwrap();
    fs::write(
        last_seen.join("pi-subagents/last-seen-version.json"),
        r#"{"version":"0.93.0"}"#,
    )
    .unwrap();
    let probe = detect_pi_subagents_in_agent_dir(&last_seen);
    assert!(probe.installed);
    assert_eq!(probe.version.as_deref(), Some("0.93.0"));
    assert_eq!(probe.source.as_deref(), Some("last-seen-version"));

    // ④ extensionChangelogVersions 必须与 extensions/subagent/config.json
    // 同时存在；只有 changelog 不构成安装证据。
    let changelog = tmp.path().join("changelog");
    fs::create_dir_all(&changelog).unwrap();
    fs::write(
        changelog.join("settings.json"),
        r#"{"extensionChangelogVersions":{"pi-subagents":"0.94.0"}}"#,
    )
    .unwrap();
    assert!(!detect_pi_subagents_in_agent_dir(&changelog).installed);
    fs::create_dir_all(changelog.join("extensions/subagent")).unwrap();
    fs::write(changelog.join("extensions/subagent/config.json"), "{}").unwrap();
    let probe = detect_pi_subagents_in_agent_dir(&changelog);
    assert!(probe.installed);
    assert_eq!(probe.version.as_deref(), Some("0.94.0"));
    assert_eq!(probe.source.as_deref(), Some("extension-changelog"));

    // user_home 委托走 `~/.pi/agent`。
    let home = tmp.path().join("home");
    let agent_dir = home.join(".pi/agent");
    fs::create_dir_all(&agent_dir).unwrap();
    assert!(!detect_pi_subagents_extension(&home));
    fs::write(
        agent_dir.join("settings.json"),
        r#"{"packages":["pi-subagents"]}"#,
    )
    .unwrap();
    assert!(detect_pi_subagents_extension(&home));
}

#[test]
fn pi_models_json_mode_0600_and_corrupt_existing_rejected_without_overwrite() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let payload = SecretPayload {
        api_key: Some("sk-pi-mode-6000".into()),
        base_url: Some("https://anthropic-relay.example.com".into()),
        model: Some("claude-sonnet-4".into()),
        ..Default::default()
    };
    PiProvider.apply_to_default(&home, &payload).unwrap();
    let agent_dir = home.join(".pi/agent");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for name in ["models.json", "auth.json", "settings.json"] {
            let path = agent_dir.join(name);
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600,
                "{name}"
            );
        }
    }

    // Corrupt non-empty existing JSON: Err and models bytes intact.
    let models_path = agent_dir.join("models.json");
    fs::write(&models_path, "{not json").unwrap();
    let corrupt_before = fs::read(&models_path).unwrap();
    assert!(PiProvider.apply_to_default(&home, &payload).is_err());
    assert_eq!(fs::read(&models_path).unwrap(), corrupt_before);

    // Direct merge helpers: corrupt existing errors, whitespace-only
    // existing initializes safely.
    assert!(merge_models_json(Some(b" {oops"), &payload).is_err());
    assert!(merge_models_json(Some(b"  \n\t"), &payload).is_ok());
    assert!(merge_auth_json(Some(b" {oops"), &payload).is_err());
    assert!(merge_settings_json(Some(b" {oops"), &payload).is_err());
}

#[test]
fn pi_sync_enabled_models_json_mode_0600_and_corrupt_rejected() {
    let tmp = tempdir().unwrap();
    let models_path = tmp.path().join("models.json");
    fs::write(
        &models_path,
        r#"{"providers":{"custom":{"apiKey":"sk-keep","models":[{"id":"old-model"}]}}}"#,
    )
    .unwrap();
    let settings = ProfileRuntimeSettings {
        enabled_models: Some(vec![RuntimeModelOption {
            id: "new-model".into(),
            ..Default::default()
        }]),
        ..Default::default()
    };
    let ctx = RuntimeApplyContext {
        is_third_party_api: true,
        provider_id: Some("custom".into()),
        model_windows: HashMap::new(),
        ..Default::default()
    };
    assert!(sync_enabled_models_json(&models_path, &settings, &ctx).unwrap());
    let val: Value = serde_json::from_str(&fs::read_to_string(&models_path).unwrap()).unwrap();
    assert_eq!(val["providers"]["custom"]["apiKey"], "sk-keep");
    assert_eq!(val["providers"]["custom"]["models"][0]["id"], "new-model");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&models_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    fs::write(&models_path, "{broken").unwrap();
    let corrupt_before = fs::read(&models_path).unwrap();
    assert!(sync_enabled_models_json(&models_path, &settings, &ctx).is_err());
    assert_eq!(fs::read(&models_path).unwrap(), corrupt_before);
}

#[test]
fn t890_counterexample_1_save_preserves_enabled_models_auth_and_models_byte_for_byte() {
    let dir = tempdir().unwrap();
    let pi_dir = dir.path().join(".pi").join("agent");
    fs::create_dir_all(&pi_dir).unwrap();
    let settings_path = pi_dir.join("settings.json");
    let auth_path = pi_dir.join("auth.json");
    let models_path = pi_dir.join("models.json");

    let initial_enabled = r#"["command-code/deepseek/deepseek-v4.1-flash:high","opencode-go/deepseek-v4.1-flash"]"#;
    fs::write(
        &settings_path,
        format!(r#"{{"defaultModel":"old","enabledModels":{initial_enabled},"unrelated":{{"k":1}}}}"#),
    )
    .unwrap();
    let auth_bytes = br#"{"command-code":{"type":"api_key","key":"fixture-secret-do-not-touch"}}"#;
    let models_bytes = br#"{"providers":{"command-code":{"apiKey":"fixture-model-secret","models":[{"id":"deepseek/deepseek-v4.1-flash"}]}}}"#;
    fs::write(&auth_path, auth_bytes).unwrap();
    fs::write(&models_path, models_bytes).unwrap();

    let settings = ProfileRuntimeSettings { default_model: Some("opencode-go/deepseek-v4.1-flash".into()), default_thinking_level: Some("high".into()), subagent_model: Some("opencode-go/deepseek-v4.1-flash".into()), enabled_models: Some(Vec::new()), ..Default::default() };
    let ctx = RuntimeApplyContext {
        is_third_party_api: false,
        provider_id: None,
        pi_subagents_installed: Some(true),
        ..Default::default()
    };
    apply_pi_runtime_settings_to_settings_path(&settings_path, &settings, &ctx).unwrap();
    let touched = PiProvider.apply_runtime_settings_only(dir.path(), &settings, &ctx).unwrap();
    assert!(!touched.contains(&models_path));

    let updated: Value = serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert_eq!(updated["enabledModels"], serde_json::from_str::<Value>(initial_enabled).unwrap());
    assert_eq!(updated["unrelated"]["k"], 1);
    assert_eq!(fs::read(&auth_path).unwrap(), auth_bytes);
    assert_eq!(fs::read(&models_path).unwrap(), models_bytes);
}

#[test]
fn t890_counterexample_2_and_3_scoped_models_five_cases_and_multi_slash() {
    use crate::api::profiles::{resolve_pi_scoped_models, strip_pi_thinking_suffix};

    let dir = tempdir().unwrap();
    let pi_dir = dir.path().join(".pi").join("agent");
    fs::create_dir_all(&pi_dir).unwrap();
    fs::write(
        pi_dir.join("models.json"),
        r#"{"providers":{"command-code":{"models":[{"id":"deepseek/deepseek-v4.1-flash","name":"CC DeepSeek"},{"id":"other","name":"CC Other"}]},"opencode-go":{"models":[{"id":"deepseek-v4.1-flash","name":"OC DeepSeek"}]}}}"#,
    )
    .unwrap();

    // Case 1: enabledModels absent -> empty list (no fallback)
    fs::write(pi_dir.join("settings.json"), r#"{"defaultModel":"keep-me"}"#).unwrap();
    assert!(resolve_pi_scoped_models(dir.path()).is_empty());

    // Case 2: enabledModels empty [] -> empty list (no fallback)
    fs::write(pi_dir.join("settings.json"), r#"{"enabledModels":[]}"#).unwrap();
    assert!(resolve_pi_scoped_models(dir.path()).is_empty());

    // Case 3/4/5 + counterexample #3: glob wildcard + thinking suffix + delisted + multi-slash coexistence
    assert_eq!(
        strip_pi_thinking_suffix("command-code/deepseek/deepseek-v4.1-flash:high"),
        ("command-code/deepseek/deepseek-v4.1-flash", Some("high"))
    );
    fs::write(
        pi_dir.join("settings.json"),
        r#"{"enabledModels":["command-code/*","opencode-go/deepseek-v4.1-flash:low","ghost/delisted-model"]}"#,
    )
    .unwrap();
    let resolved = resolve_pi_scoped_models(dir.path());
    let ids: Vec<&str> = resolved.iter().map(|m| m.id.as_str()).collect();
    assert!(ids.contains(&"command-code/deepseek/deepseek-v4.1-flash"));
    assert!(ids.contains(&"command-code/other"));
    assert!(ids.contains(&"opencode-go/deepseek-v4.1-flash"));
    assert!(ids.contains(&"ghost/delisted-model"));
    assert_eq!(ids.len(), 4);
}

#[test]
fn t890_counterexample_6_pi_providers_never_leaks_secrets() {
    use crate::api::profiles::collect_pi_providers;

    let dir = tempdir().unwrap();
    let pi_dir = dir.path().join(".pi").join("agent");
    fs::create_dir_all(&pi_dir).unwrap();
    let secret_auth = "fixture-auth-TOPSECRET-987654";
    let secret_refresh = "rt-refresh-TOPSECRET-123456";
    let secret_models = "fixture-models-TOPSECRET-555555";
    fs::write(
        pi_dir.join("auth.json"),
        format!(
            r#"{{"command-code":{{"type":"api_key","key":"{secret_auth}","refresh":"{secret_refresh}","access":"at-secret"}}}}"#
        ),
    )
    .unwrap();
    fs::write(
        pi_dir.join("models.json"),
        format!(
            r#"{{"providers":{{"command-code":{{"name":"Command Code","apiKey":"{secret_models}","baseUrl":"https://user:urlpass-TOPSECRET@api.example.com/provider/v1?qparam1=query-TOPSECRET#frag-TOPSECRET","models":[{{"id":"deepseek/deepseek-v4.1-flash"}}]}},"custom-only":{{"apiKey":"fixture-custom-SECRET","models":[{{"id":"m1"}}]}}}}}}"#
        ),
    )
    .unwrap();
    fs::write(
        pi_dir.join("settings.json"),
        r#"{"defaultModel":"command-code/deepseek/deepseek-v4.1-flash","enabledModels":["command-code/deepseek/deepseek-v4.1-flash:high"]}"#,
    )
    .unwrap();

    let resp = collect_pi_providers(&pi_dir);
    let json = serde_json::to_string(&resp).unwrap();
    for forbidden in [secret_auth, secret_refresh, secret_models, "at-secret", "fixture-custom-SECRET", "TOPSECRET", "apiKey"] {
        assert!(!json.contains(forbidden), "leaked secret token `{forbidden}` in {json}");
    }
    assert_eq!(resp.providers.len(), 2);
    assert_eq!(resp.providers[0].provider_id, "command-code");
    assert_eq!(resp.providers[0].base_url.as_deref(), Some("https://api.example.com/provider/v1"));
    assert_eq!(resp.providers[0].auth_type, "api_key");
    assert_eq!(resp.providers[1].provider_id, "custom-only");
}


#[test]
fn c1962_omp_enabled_models_write_and_clear_unchanged_from_baseline() {
    let dir = tempdir().unwrap();
    let omp_dir = dir.path().join(".omp").join("agent");
    fs::create_dir_all(&omp_dir).unwrap();
    let settings_path = omp_dir.join("settings.json");
    fs::write(&settings_path, r#"{"defaultProjectTrust":"keep"}"#).unwrap();
    let ctx = RuntimeApplyContext { is_third_party_api: false, provider_id: None, ..Default::default() };
    let write_s = ProfileRuntimeSettings { enabled_models: Some(vec![RuntimeModelOption { id: "zai-coding-cn/glm-5.4".into(), ..Default::default() }]), ..Default::default() };
    crate::providers::omp::OmpProvider.apply_runtime_settings_only(dir.path(), &write_s, &ctx).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&fs::read_to_string(&settings_path).unwrap()).unwrap()["enabledModels"], serde_json::json!(["zai-coding-cn/glm-5.4"]));
    let clear_s = ProfileRuntimeSettings { enabled_models: Some(Vec::new()), ..Default::default() };
    crate::providers::omp::OmpProvider.apply_runtime_settings_only(dir.path(), &clear_s, &ctx).unwrap();
    let after: Value = serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert!(after.get("enabledModels").is_none());
    assert_eq!(after["defaultProjectTrust"], "keep");
}
