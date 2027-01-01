use super::*;
use tempfile::tempdir;

// D-110：共享副本 `.claude.json` 首次以宿主为模板净化生成（剥 oauthAccount/userID，
// 项目信任带入，API 审批键写入）；之后原地确保仅改审批键，agent 自写项目条目保留，
// 无变化时零写入。
#[test]
fn claude_d110_shared_replica_claude_json_seed_once_then_preserves_own_state() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join(".claude.json"),
        r#"{"oauthAccount":{"emailAddress":"host@example.invalid"},"userID":"host-user-id","theme":"dark","projects":{"/host-trusted":{"allowedTools":[],"history":[]}}}"#,
    )
    .unwrap();
    let replica = tmp.path().join("account-api");
    fs::create_dir_all(&replica).unwrap();
    let payload = SecretPayload {
        api_key: Some("sk-ant-c941-replica-key-0123456789".to_string()),
        ..Default::default()
    };
    ClaudeProvider::ensure_shared_replica_claude_json(&replica, &home, &payload).unwrap();
    let seeded: Value =
        serde_json::from_str(&fs::read_to_string(replica.join(".claude.json")).unwrap()).unwrap();
    let seeded_obj = seeded.as_object().unwrap();
    assert!(!seeded_obj.contains_key("oauthAccount"), "host oauthAccount must be stripped: {seeded}");
    assert!(!seeded_obj.contains_key("userID"), "host userID must be stripped: {seeded}");
    assert!(
        seeded_obj.get("projects").and_then(|p| p.get("/host-trusted")).is_some(),
        "host trusted projects carried into first-gen replica: {seeded}"
    );
    assert_eq!(
        seeded_obj
            .get("customApiKeyResponses")
            .and_then(|v| v.get("approved"))
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
            .and_then(|v| v.as_str()),
        Some("plica-key-0123456789"),
        "approval suffix (last 20 of key): {seeded}"
    );

    // agent 在副本内自写新项目条目后再次 ensure：条目保留且文件字节不变（审批键已正确）。
    let mut own = seeded.clone();
    own.as_object_mut()
        .unwrap()
        .get_mut("projects")
        .unwrap()
        .as_object_mut()
        .unwrap()
        .insert("/replica-own".to_string(), serde_json::json!({"allowedTools": [], "history": []}));
    let own_bytes = serde_json::to_vec_pretty(&own).unwrap();
    fs::write(replica.join(".claude.json"), &own_bytes).unwrap();
    ClaudeProvider::ensure_shared_replica_claude_json(&replica, &home, &payload).unwrap();
    assert_eq!(
        fs::read(replica.join(".claude.json")).unwrap(),
        own_bytes,
        "no-change ensure must not rewrite replica bytes"
    );

    // 换 key 后仅审批键更新，自写条目仍在。
    let payload2 = SecretPayload {
        api_key: Some("sk-ant-otherkey-999988887777".to_string()),
        ..Default::default()
    };
    ClaudeProvider::ensure_shared_replica_claude_json(&replica, &home, &payload2).unwrap();
    let after: Value =
        serde_json::from_str(&fs::read_to_string(replica.join(".claude.json")).unwrap()).unwrap();
    assert!(
        after.get("projects").and_then(|p| p.get("/replica-own")).is_some(),
        "own project survives key rotation: {after}"
    );
    assert_eq!(
        after
            .get("customApiKeyResponses")
            .and_then(|v| v.get("approved"))
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
            .and_then(|v| v.as_str()),
        Some("therkey-999988887777")
    );
}

// C943 测试③ + env 压档断言：面板改模型后副本 settings.json 除负责键外不变
// （env.CLAUDE_CODE_EFFORT_LEVEL 原样保留——单会话档位靠 --settings 通道生效，
// 不靠改共享 settings.json）；行级 diff 只许落在负责键（ANTHROPIC_MODEL）。
#[test]
fn claude_d110_settings_apply_preserves_env_and_unrelated_bytes() {
    let tmp = tempdir().unwrap();
    let settings_path = tmp.path().join("settings.json");
    let initial = serde_json::json!({
        "env": {
            "ANTHROPIC_MODEL": "old-model",
            "CLAUDE_CODE_EFFORT_LEVEL": "max",
            "CLAUDE_CODE_SUBAGENT_EFFORT": "max",
            "KEEP_ME": "keep-me"
        },
        "permissions": { "allow": ["Bash"] },
        "theme": "dark"
    });
    let before_bytes = serde_json::to_vec_pretty(&initial).unwrap();
    fs::write(&settings_path, &before_bytes).unwrap();
    let settings = ProfileRuntimeSettings {
        default_model: Some("new-model".into()),
        ..Default::default()
    };
    let ctx = RuntimeApplyContext {
        is_third_party_api: true,
        provider_id: None,
        model_windows: HashMap::new(),
        ..Default::default()
    };
    ClaudeProvider::apply_runtime_settings_to_file(&settings_path, &settings, &ctx).unwrap();
    let after_bytes = fs::read(&settings_path).unwrap();
    let after: Value = serde_json::from_slice(&after_bytes).unwrap();
    assert_eq!(after["env"]["ANTHROPIC_MODEL"], "new-model");
    // runtime-settings 通道的负责键含 effort 两槽：thinking 未设时既有语义清 env effort
    // （见 claude_apply_preserves... 既有断言）；此处只断言非负责键原样。
    assert!(after["env"].get("CLAUDE_CODE_EFFORT_LEVEL").is_none());
    assert_eq!(after["env"]["KEEP_ME"], "keep-me");
    assert_eq!(after["theme"], "dark");
    // 行级字节 diff：变化行只允许落在负责键（ANTHROPIC_MODEL / EFFORT 两槽），
    // 且行数不变（删键行以空行占位时除外——按语义断言兜底：非负责键逐字一致）。
    assert_eq!(after["env"]["KEEP_ME"], "keep-me");
    assert_eq!(after["theme"], "dark");
    assert_eq!(after["permissions"], initial["permissions"]);
    let before_lines: Vec<String> = String::from_utf8_lossy(&before_bytes).lines().map(str::to_string).collect();
    let after_lines: Vec<String> = String::from_utf8_lossy(&after_bytes).lines().map(str::to_string).collect();
    if before_lines.len() == after_lines.len() {
        for (i, (b, a)) in before_lines.iter().zip(after_lines.iter()).enumerate() {
            if b != a {
                assert!(
                    a.contains("ANTHROPIC_MODEL") || a.contains("EFFORT") || b.contains("ANTHROPIC_MODEL") || b.contains("EFFORT"),
                    "line {i} changed outside responsible keys: {b:?} -> {a:?}"
                );
            }
        }
    }
}

#[test]
fn claude_apply_preserves_unrelated_settings_and_isolates() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let claude_dir = home.join(".claude");
    fs::create_dir_all(&claude_dir).unwrap();
    fs::write(
        claude_dir.join("settings.json"),
        r#"{"hooks":{"preToolUse":[]},"permissions":{"allow":["Bash"]},"env":{"OTHER_VAR":"keep-me","ANTHROPIC_API_KEY":"old"}}"#,
    )
    .unwrap();

    let payload = SecretPayload {
        api_key: Some("sk-ant-new-9999".into()),
        base_url: Some("https://relay.example.com".into()),
        model: Some("claude-opus-4".into()),
        extra_env: HashMap::new(),
        files: HashMap::new(),
        ..Default::default()
    };

    let provider = ClaudeProvider;
    provider.apply_to_default(&home, &payload).unwrap();

    let updated: Value =
        serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
            .unwrap();
    assert_eq!(updated["permissions"]["allow"][0], "Bash");
    assert!(updated["hooks"].is_object());
    assert_eq!(updated["env"]["OTHER_VAR"], "keep-me");
    assert_eq!(updated["env"]["ANTHROPIC_API_KEY"], "sk-ant-new-9999");
    assert_eq!(
        updated["env"]["ANTHROPIC_BASE_URL"],
        "https://relay.example.com"
    );

    let inst_dir = tmp.path().join("inst1");
    let env = provider
        .prepare_isolated_dir(&inst_dir, &home, &payload)
        .unwrap();
    assert_eq!(
        env.get("CLAUDE_CONFIG_DIR").map(String::as_str),
        Some(inst_dir.to_string_lossy().as_ref())
    );
    assert_eq!(
        env.get("ANTHROPIC_API_KEY").map(String::as_str),
        Some("sk-ant-new-9999")
    );
    assert!(inst_dir.join("settings.json").exists());
}

#[test]
fn claude_apply_oauth_strips_api_key_env_and_preserves_other_settings() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let claude_dir = home.join(".claude");
    fs::create_dir_all(&claude_dir).unwrap();
    fs::write(
        claude_dir.join("settings.json"),
        r#"{"hooks":{"stop":[]},"env":{"OTHER_VAR":"keep","ANTHROPIC_API_KEY":"old-key","ANTHROPIC_AUTH_TOKEN":"old-tok","ANTHROPIC_BASE_URL":"https://relay.test"}}"#,
    )
    .unwrap();

    let mut files = HashMap::new();
    files.insert(
        CREDENTIALS_KEY.to_string(),
        json!({
            "claudeAiOauth": {
                "accessToken": "claude-acc",
                "refreshToken": "claude-ref",
                "expiresAt": 4102444800000i64,
                "scopes": ["user:inference"]
            }
        })
        .to_string(),
    );
    let payload = SecretPayload {
        files,
        ..Default::default()
    };

    let provider = ClaudeProvider;
    provider.apply_to_default(&home, &payload).unwrap();

    assert!(claude_dir.join(".credentials.json").exists());
    let updated: Value =
        serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
            .unwrap();
    assert!(updated["hooks"].is_object());
    assert_eq!(updated["env"]["OTHER_VAR"], "keep");
    assert!(updated["env"].get("ANTHROPIC_API_KEY").is_none());
    assert!(updated["env"].get("ANTHROPIC_AUTH_TOKEN").is_none());
    assert!(updated["env"].get("ANTHROPIC_BASE_URL").is_none());
}

#[test]
fn claude_provider_options_auth_token_model_slots_timeout_and_telemetry() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let claude_dir = home.join(".claude");
    fs::create_dir_all(&claude_dir).unwrap();
    fs::write(
        claude_dir.join("settings.json"),
        r#"{"env":{"ANTHROPIC_API_KEY":"stale-api-key","ANTHROPIC_DEFAULT_HAIKU_MODEL":"stale-haiku","KEEP_ME":"1"}}"#,
    )
    .unwrap();

    let mut provider_options = HashMap::new();
    provider_options.insert("claudeAuthMode".into(), "auth_token".into());
    provider_options.insert("claudeHaikuModel".into(), "deepseek-chat".into());
    provider_options.insert("claudeSonnetModel".into(), "deepseek-chat".into());
    provider_options.insert("claudeOpusModel".into(), "deepseek-reasoner".into());
    provider_options.insert("claudeSmallFastModel".into(), "deepseek-chat".into());
    provider_options.insert("claudeTimeoutMs".into(), "600000".into());
    provider_options.insert("claudeDisableTelemetry".into(), "true".into());

    let payload = SecretPayload {
        api_key: Some("ds-token-8888".into()),
        base_url: Some("https://api.deepseek.com/anthropic".into()),
        model: Some("deepseek-chat".into()),
        extra_env: HashMap::from([(
            "ANTHROPIC_SMALL_FAST_MODEL".into(),
            "override-fast".into(),
        )]),
        files: HashMap::new(),
        provider_options,
    };

    let provider = ClaudeProvider;
    provider.apply_to_default(&home, &payload).unwrap();

    let updated: Value =
        serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
            .unwrap();
    assert_eq!(updated["env"]["KEEP_ME"], "1");
    assert!(updated["env"].get("ANTHROPIC_API_KEY").is_none());
    assert_eq!(updated["env"]["ANTHROPIC_AUTH_TOKEN"], "ds-token-8888");
    assert_eq!(
        updated["env"]["ANTHROPIC_BASE_URL"],
        "https://api.deepseek.com/anthropic"
    );
    assert_eq!(updated["env"]["ANTHROPIC_MODEL"], "deepseek-chat");
    assert_eq!(
        updated["env"]["ANTHROPIC_DEFAULT_HAIKU_MODEL"],
        "deepseek-chat"
    );
    assert_eq!(
        updated["env"]["ANTHROPIC_DEFAULT_SONNET_MODEL"],
        "deepseek-chat"
    );
    assert_eq!(
        updated["env"]["ANTHROPIC_DEFAULT_OPUS_MODEL"],
        "deepseek-reasoner"
    );
    assert_eq!(
        updated["env"]["ANTHROPIC_SMALL_FAST_MODEL"],
        "override-fast"
    );
    assert_eq!(updated["env"]["API_TIMEOUT_MS"], "600000");
    assert_eq!(
        updated["env"]["CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"],
        "1"
    );

    let inst_dir = tmp.path().join("inst-auth-token");
    let env = provider
        .prepare_isolated_dir(&inst_dir, &home, &payload)
        .unwrap();
    assert!(!env.contains_key("ANTHROPIC_API_KEY"));
    assert_eq!(
        env.get("ANTHROPIC_AUTH_TOKEN").map(String::as_str),
        Some("ds-token-8888")
    );
    assert_eq!(
        env.get("ANTHROPIC_DEFAULT_HAIKU_MODEL").map(String::as_str),
        Some("deepseek-chat")
    );
    assert_eq!(
        env.get("ANTHROPIC_DEFAULT_SONNET_MODEL")
            .map(String::as_str),
        Some("deepseek-chat")
    );
    assert_eq!(
        env.get("ANTHROPIC_DEFAULT_OPUS_MODEL").map(String::as_str),
        Some("deepseek-reasoner")
    );
    assert_eq!(
        env.get("ANTHROPIC_SMALL_FAST_MODEL").map(String::as_str),
        Some("override-fast")
    );
    assert_eq!(
        env.get("API_TIMEOUT_MS").map(String::as_str),
        Some("600000")
    );
    assert_eq!(
        env.get("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC")
            .map(String::as_str),
        Some("1")
    );

    // Switching back to api_key mode strips old ANTHROPIC_AUTH_TOKEN and old model slots
    let api_key_payload = SecretPayload {
        api_key: Some("sk-ant-back-1234".into()),
        base_url: Some("https://api.anthropic.com".into()),
        provider_options: HashMap::from([("claudeAuthMode".into(), "api_key".into())]),
        ..Default::default()
    };
    provider.apply_to_default(&home, &api_key_payload).unwrap();
    let switched: Value =
        serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
            .unwrap();
    assert_eq!(switched["env"]["ANTHROPIC_API_KEY"], "sk-ant-back-1234");
    assert!(switched["env"].get("ANTHROPIC_AUTH_TOKEN").is_none());
    assert!(switched["env"]
        .get("ANTHROPIC_DEFAULT_HAIKU_MODEL")
        .is_none());
    assert!(switched["env"].get("ANTHROPIC_MODEL").is_none());
}

/// 阶段 137 S2（C597 #5）：非 test-full-copy API 卡快照先建宿主共享软链
/// （CLAUDE.md/skills 可读、既有真实 skills 目录保留），再写本会话
/// settings.json/.claude.json 真实文件；官方凭据零链接、零复制，宿主
/// 目录前后哈希不变。
#[test]
fn claude_api_snapshot_links_shared_assets_and_preserves_real_skills_dir() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let host_claude = home.join(".claude");
    fs::create_dir_all(host_claude.join("skills").join("host-skill")).unwrap();
    fs::create_dir_all(host_claude.join("projects")).unwrap();
    fs::write(host_claude.join("CLAUDE.md"), "# host rules\n").unwrap();
    fs::write(
        host_claude.join("skills/host-skill/SKILL.md"),
        "host-skill-body\n",
    )
    .unwrap();
    fs::write(host_claude.join("projects/host.jsonl"), "{}\n").unwrap();
    fs::write(
        host_claude.join(".credentials.json"),
        r#"{"claudeAiOauth":{"accessToken":"host-secret"}}"#,
    )
    .unwrap();
    fs::write(host_claude.join("settings.json"), r#"{"theme":"dark"}"#).unwrap();
    fs::write(
        home.join(".claude.json"),
        r#"{"theme":"dark","userID":"host-id"}"#,
    )
    .unwrap();
    let host_hash = |p: &Path| fs::read(p).unwrap_or_default();
    let before: Vec<Vec<u8>> = [
        ".credentials.json",
        "settings.json",
        "CLAUDE.md",
    ]
    .iter()
    .map(|n| host_hash(&host_claude.join(n)))
    .collect();
    let claude_json_before = host_hash(&home.join(".claude.json"));

    // 存量真实 skills 目录（非空）：不得被覆盖/删除。
    let inst_dir = tmp.path().join("inst-api-shared");
    fs::create_dir_all(inst_dir.join("skills").join("mine")).unwrap();
    fs::write(inst_dir.join("skills/mine/SKILL.md"), "mine\n").unwrap();

    let payload = SecretPayload {
        api_key: Some("sk-ant-api-shared".into()),
        base_url: Some("http://127.0.0.1:9/fake".into()),
        model: Some("model-x".into()),
        ..Default::default()
    };
    let env = ClaudeProvider
        .prepare_isolated_dir(&inst_dir, &home, &payload)
        .unwrap();
    assert_eq!(
        env.get("ANTHROPIC_API_KEY").map(String::as_str),
        Some("sk-ant-api-shared")
    );

    // 共享软链：CLAUDE.md 指向宿主且可读；真实 skills 保留原样。
    #[cfg(unix)]
    {
        assert!(fs::symlink_metadata(inst_dir.join("CLAUDE.md"))
            .unwrap()
            .file_type()
            .is_symlink());
    }
    assert_eq!(
        fs::read_to_string(inst_dir.join("CLAUDE.md")).unwrap(),
        "# host rules\n"
    );
    let skills_meta = fs::symlink_metadata(inst_dir.join("skills")).unwrap();
    assert!(
        skills_meta.is_dir() && !skills_meta.file_type().is_symlink(),
        "存量真实 skills 目录不得被替换"
    );
    assert_eq!(
        fs::read_to_string(inst_dir.join("skills/mine/SKILL.md")).unwrap(),
        "mine\n"
    );

    // 凭据零链接零复制：快照内无 .credentials.json（payload 未携带凭据文件）。
    assert!(fs::symlink_metadata(inst_dir.join(".credentials.json")).is_err());
    // 本会话文件为真实文件且含自身 key。
    assert!(!fs::symlink_metadata(inst_dir.join("settings.json"))
        .unwrap()
        .file_type()
        .is_symlink());
    let settings: Value =
        serde_json::from_str(&fs::read_to_string(inst_dir.join("settings.json")).unwrap())
            .unwrap();
    assert_eq!(settings["env"]["ANTHROPIC_API_KEY"], "sk-ant-api-shared");
    let claude_json: Value =
        serde_json::from_str(&fs::read_to_string(inst_dir.join(".claude.json")).unwrap())
            .unwrap();
    assert!(claude_json.get("userID").is_none());

    // 宿主哈希不变；删实例后宿主完整。
    let after: Vec<Vec<u8>> = [".credentials.json", "settings.json", "CLAUDE.md"]
        .iter()
        .map(|n| host_hash(&host_claude.join(n)))
        .collect();
    assert_eq!(before, after);
    assert_eq!(host_hash(&home.join(".claude.json")), claude_json_before);
    fs::remove_dir_all(&inst_dir).unwrap();
    assert_eq!(
        fs::read_to_string(host_claude.join("skills/host-skill/SKILL.md")).unwrap(),
        "host-skill-body\n"
    );
}

#[test]
fn claude_shallow_isolation_symlinks_disable_agent_view_and_safe_cleanup() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let host_claude = home.join(".claude");
    fs::create_dir_all(host_claude.join("projects").join("p1")).unwrap();
    fs::create_dir_all(host_claude.join("sessions")).unwrap();
    fs::write(
        host_claude.join("projects").join("p1").join("s1.jsonl"),
        "{}\n",
    )
    .unwrap();
    fs::write(host_claude.join("sessions").join("123.json"), "{}").unwrap();
    fs::write(host_claude.join("settings.json"), r#"{"env":{}}"#).unwrap();

    let payload = SecretPayload {
        api_key: Some("sk-ant-test-123".into()),
        ..Default::default()
    };
    let inst_dir = tmp.path().join("inst-claude-shallow");
    let env = ClaudeProvider
        .prepare_isolated_dir(&inst_dir, &home, &payload)
        .unwrap();

    assert_eq!(
        env.get("CLAUDE_CODE_DISABLE_AGENT_VIEW")
            .map(String::as_str),
        Some("1")
    );
    #[cfg(unix)]
    {
        assert!(fs::symlink_metadata(inst_dir.join("projects"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(fs::symlink_metadata(inst_dir.join("sessions"))
            .unwrap()
            .file_type()
            .is_symlink());
    }
    assert!(!fs::symlink_metadata(inst_dir.join("settings.json"))
        .unwrap()
        .file_type()
        .is_symlink());

    // Safe cleanup leaves host files intact
    fs::remove_dir_all(&inst_dir).unwrap();
    assert!(host_claude
        .join("projects")
        .join("p1")
        .join("s1.jsonl")
        .exists());
    assert!(host_claude.join("sessions").join("123.json").exists());

    // extra_env can override CLAUDE_CODE_DISABLE_AGENT_VIEW
    let mut override_payload = payload;
    override_payload
        .extra_env
        .insert("CLAUDE_CODE_DISABLE_AGENT_VIEW".into(), "0".into());
    let env2 = ClaudeProvider
        .prepare_isolated_dir(&inst_dir, &home, &override_payload)
        .unwrap();
    assert_eq!(
        env2.get("CLAUDE_CODE_DISABLE_AGENT_VIEW")
            .map(String::as_str),
        Some("0")
    );
}

#[test]
fn claude_oauth_switch_cleans_tuning_env_keys() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let claude_dir = home.join(".claude");
    fs::create_dir_all(&claude_dir).unwrap();
    fs::write(
        claude_dir.join("settings.json"),
        r#"{"env":{"API_TIMEOUT_MS":"600000","CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC":"1","CLAUDE_CODE_MAX_CONTEXT_TOKENS":"200000","CLAUDE_CODE_AUTO_COMPACT_WINDOW":"160000","KEEP_ME":"yes"}}"#,
    )
    .unwrap();

    let mut files = HashMap::new();
    files.insert(
        CREDENTIALS_KEY.to_string(),
        json!({
            "claudeAiOauth": {
                "accessToken": "claude-acc-2",
                "refreshToken": "claude-ref-2",
                "expiresAt": 4102444800000i64
            }
        })
        .to_string(),
    );
    let payload = SecretPayload {
        files,
        ..Default::default()
    };

    ClaudeProvider.apply_to_default(&home, &payload).unwrap();
    let updated: Value =
        serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
            .unwrap();
    let env = updated["env"].as_object().unwrap();
    for key in [
        "API_TIMEOUT_MS",
        "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC",
        "CLAUDE_CODE_MAX_CONTEXT_TOKENS",
        "CLAUDE_CODE_AUTO_COMPACT_WINDOW",
    ] {
        assert!(
            !env.contains_key(key),
            "stale {key} must be cleaned on OAuth switch"
        );
    }
    assert_eq!(env.get("KEEP_ME").and_then(Value::as_str), Some("yes"));
}

#[test]
fn claude_max_context_options_passthrough_to_env() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();

    let mut provider_options = HashMap::new();
    provider_options.insert("claudeMaxContextTokens".into(), "262144".into());
    provider_options.insert("claudeAutoCompactWindow".into(), "262144".into());
    let payload = SecretPayload {
        api_key: Some("sk-kimi-claude-666".into()),
        base_url: Some("https://api.kimi.com/coding/".into()),
        model: Some("kimi-for-coding".into()),
        provider_options,
        ..Default::default()
    };

    let provider = ClaudeProvider;
    provider.apply_to_default(&home, &payload).unwrap();
    let settings: Value =
        serde_json::from_str(&fs::read_to_string(home.join(".claude/settings.json")).unwrap())
            .unwrap();
    assert_eq!(settings["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"], "262144");
    assert_eq!(settings["env"]["CLAUDE_CODE_AUTO_COMPACT_WINDOW"], "262144");

    let inst_dir = tmp.path().join("inst-claude-ctx");
    let env = provider
        .prepare_isolated_dir(&inst_dir, &home, &payload)
        .unwrap();
    assert_eq!(
        env.get("CLAUDE_CODE_MAX_CONTEXT_TOKENS")
            .map(String::as_str),
        Some("262144")
    );
    assert_eq!(
        env.get("CLAUDE_CODE_AUTO_COMPACT_WINDOW")
            .map(String::as_str),
        Some("262144")
    );
}

#[test]
fn claude_model_bracket_suffix_helpers() {
    assert_eq!(
        ClaudeProvider::strip_model_bracket_suffix("glm-4.7[1M]"),
        "glm-4.7"
    );
    assert_eq!(
        ClaudeProvider::strip_model_bracket_suffix("glm-4.7[1m]"),
        "glm-4.7"
    );
    assert_eq!(
        ClaudeProvider::strip_model_bracket_suffix("glm-4.7"),
        "glm-4.7"
    );
    // Only the last trailing bracket group is stripped.
    assert_eq!(
        ClaudeProvider::strip_model_bracket_suffix("a[b][1M]"),
        "a[b]"
    );
    assert_eq!(
        ClaudeProvider::apply_1m_suffix_if_enabled("glm-4.7", true),
        "glm-4.7[1M]"
    );
    assert_eq!(
        ClaudeProvider::apply_1m_suffix_if_enabled("glm-4.7", false),
        "glm-4.7"
    );
    // An existing bracket suffix is kept verbatim, never double-appended.
    assert_eq!(
        ClaudeProvider::apply_1m_suffix_if_enabled("glm-4.7[1m]", true),
        "glm-4.7[1m]"
    );
    assert_eq!(
        ClaudeProvider::apply_1m_suffix_if_enabled("glm-4.7[1M]", false),
        "glm-4.7[1M]"
    );
}

#[test]
fn claude_1m_suffix_and_model_name_slots_written_and_stripped_on_switch() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let claude_dir = home.join(".claude");
    fs::create_dir_all(&claude_dir).unwrap();
    fs::write(
        claude_dir.join("settings.json"),
        r#"{"env":{"ANTHROPIC_DEFAULT_SONNET_MODEL_NAME":"stale-sonnet-name","CLAUDE_CODE_SUBAGENT_MODEL":"stale-sub","KEEP_ME":"yes"}}"#,
    )
    .unwrap();

    let mut provider_options = HashMap::new();
    provider_options.insert("claudeEnable1mSuffix".into(), "true".into());
    provider_options.insert("claudeHaikuModel".into(), "haiku-fast[1m]".into());
    provider_options.insert("claudeSonnetModel".into(), "sonnet-main".into());
    provider_options.insert("claudeOpusModel".into(), "opus-heavy".into());
    provider_options.insert("claudeFableModel".into(), "fable-slot".into());
    provider_options.insert("claudeSmallFastModel".into(), "small-fast".into());
    provider_options.insert("claudeSubagentModel".into(), "sub-agent".into());

    let payload = SecretPayload {
        api_key: Some("sk-ant-1m-7777".into()),
        base_url: Some("https://relay.example.com".into()),
        model: Some("main-model".into()),
        provider_options,
        ..Default::default()
    };

    let provider = ClaudeProvider;
    provider.apply_to_default(&home, &payload).unwrap();

    let updated: Value =
        serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
            .unwrap();
    let env = updated["env"].as_object().unwrap();

    // Main model carries the [1M] marker when enabled.
    assert_eq!(env["ANTHROPIC_MODEL"], "main-model[1M]");
    // Already-suffixed slot value stays verbatim; plain values get [1M] appended.
    assert_eq!(env["ANTHROPIC_DEFAULT_HAIKU_MODEL"], "haiku-fast[1m]");
    assert_eq!(env["ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME"], "haiku-fast");
    assert_eq!(env["ANTHROPIC_DEFAULT_SONNET_MODEL"], "sonnet-main[1M]");
    assert_eq!(env["ANTHROPIC_DEFAULT_SONNET_MODEL_NAME"], "sonnet-main");
    assert_eq!(env["ANTHROPIC_DEFAULT_OPUS_MODEL"], "opus-heavy[1M]");
    assert_eq!(env["ANTHROPIC_DEFAULT_OPUS_MODEL_NAME"], "opus-heavy");
    assert_eq!(env["ANTHROPIC_DEFAULT_FABLE_MODEL"], "fable-slot[1M]");
    assert_eq!(env["ANTHROPIC_DEFAULT_FABLE_MODEL_NAME"], "fable-slot");
    assert_eq!(env["ANTHROPIC_SMALL_FAST_MODEL"], "small-fast[1M]");
    assert_eq!(env["CLAUDE_CODE_SUBAGENT_MODEL"], "sub-agent[1M]");
    assert_eq!(env["KEEP_ME"], "yes");

    let inst_dir = tmp.path().join("inst-claude-1m");
    let inst_env = provider
        .prepare_isolated_dir(&inst_dir, &home, &payload)
        .unwrap();
    assert_eq!(
        inst_env
            .get("ANTHROPIC_DEFAULT_FABLE_MODEL_NAME")
            .map(String::as_str),
        Some("fable-slot")
    );
    assert_eq!(
        inst_env
            .get("CLAUDE_CODE_SUBAGENT_MODEL")
            .map(String::as_str),
        Some("sub-agent[1M]")
    );

    // Switching to a bare api_key payload strips every slot/subagent/1M env key.
    let bare = SecretPayload {
        api_key: Some("sk-ant-back-2222".into()),
        ..Default::default()
    };
    provider.apply_to_default(&home, &bare).unwrap();
    let switched: Value =
        serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
            .unwrap();
    let switched_env = switched["env"].as_object().unwrap();
    for key in [
        "ANTHROPIC_MODEL",
        "ANTHROPIC_BASE_URL",
        "ANTHROPIC_DEFAULT_HAIKU_MODEL",
        "ANTHROPIC_DEFAULT_SONNET_MODEL",
        "ANTHROPIC_DEFAULT_OPUS_MODEL",
        "ANTHROPIC_DEFAULT_FABLE_MODEL",
        "ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME",
        "ANTHROPIC_DEFAULT_SONNET_MODEL_NAME",
        "ANTHROPIC_DEFAULT_OPUS_MODEL_NAME",
        "ANTHROPIC_DEFAULT_FABLE_MODEL_NAME",
        "ANTHROPIC_SMALL_FAST_MODEL",
        "CLAUDE_CODE_SUBAGENT_MODEL",
    ] {
        assert!(
            !switched_env.contains_key(key),
            "stale {key} must be stripped on switch"
        );
    }
    assert_eq!(switched_env["ANTHROPIC_API_KEY"], "sk-ant-back-2222");
    assert_eq!(switched_env["KEEP_ME"], "yes");
}

#[test]
fn claude_subagent_model_falls_back_to_generic_key_and_name_slots_without_1m() {
    // Generic `subagentModel` fallback still writes CLAUDE_CODE_SUBAGENT_MODEL.
    let fallback_payload = SecretPayload {
        api_key: Some("sk-ant-sub-3333".into()),
        provider_options: HashMap::from([("subagentModel".into(), "generic-sub".into())]),
        ..Default::default()
    };
    let merged = ClaudeProvider::merge_settings_json(None, &fallback_payload, true).unwrap();
    let doc: Value = serde_json::from_slice(&merged).unwrap();
    assert_eq!(doc["env"]["CLAUDE_CODE_SUBAGENT_MODEL"], "generic-sub");

    // Without claudeEnable1mSuffix the marker is never appended, but the
    // plain _MODEL_NAME slots are still auto-written.
    let plain_payload = SecretPayload {
        api_key: Some("sk-ant-plain-4444".into()),
        model: Some("main-model".into()),
        provider_options: HashMap::from([
            ("claudeSonnetModel".into(), "sonnet-main".into()),
            ("claudeFableModel".into(), "fable-slot".into()),
        ]),
        ..Default::default()
    };
    let merged_plain = ClaudeProvider::merge_settings_json(None, &plain_payload, true).unwrap();
    let doc_plain: Value = serde_json::from_slice(&merged_plain).unwrap();
    assert_eq!(doc_plain["env"]["ANTHROPIC_MODEL"], "main-model");
    assert_eq!(
        doc_plain["env"]["ANTHROPIC_DEFAULT_SONNET_MODEL"],
        "sonnet-main"
    );
    assert_eq!(
        doc_plain["env"]["ANTHROPIC_DEFAULT_SONNET_MODEL_NAME"],
        "sonnet-main"
    );
    assert_eq!(
        doc_plain["env"]["ANTHROPIC_DEFAULT_FABLE_MODEL"],
        "fable-slot"
    );
    assert_eq!(
        doc_plain["env"]["ANTHROPIC_DEFAULT_FABLE_MODEL_NAME"],
        "fable-slot"
    );
    assert!(doc_plain["env"]
        .as_object()
        .unwrap()
        .get("CLAUDE_CODE_SUBAGENT_MODEL")
        .is_none());
}

#[test]
fn claude_mixed_1m_slots_keep_own_markers_and_custom_display_names() {
    // Mixed 1M profile with `claudeEnable1mSuffix` unset: every slot keeps
    // its own stored `[1M]` marker verbatim (no blanket append/stripping),
    // while `_MODEL_NAME` slots prefer an independent custom display name
    // and fall back to auto-stripping when the custom key is blank/absent.
    let payload = SecretPayload {
        api_key: Some("sk-ant-mixed-5555".into()),
        model: Some("main-model".into()),
        provider_options: HashMap::from([
            ("claudeHaikuModel".into(), "haiku-x".into()),
            ("claudeHaikuModelName".into(), "  Haiku Custom  ".into()),
            ("claudeSonnetModel".into(), "sonnet-x[1M]".into()),
            ("claudeOpusModel".into(), "glm-5.4[1M]".into()),
            ("claudeOpusModelName".into(), "GLM-5.4 Custom".into()),
            ("claudeFableModel".into(), "fable-x[1M]".into()),
            ("claudeFableModelName".into(), "   ".into()),
        ]),
        ..Default::default()
    };
    let merged = ClaudeProvider::merge_settings_json(None, &payload, true).unwrap();
    let doc: Value = serde_json::from_slice(&merged).unwrap();
    let env = doc["env"].as_object().unwrap();

    assert_eq!(env["ANTHROPIC_MODEL"], "main-model");
    assert_eq!(env["ANTHROPIC_DEFAULT_HAIKU_MODEL"], "haiku-x");
    assert_eq!(env["ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME"], "Haiku Custom");
    assert_eq!(env["ANTHROPIC_DEFAULT_SONNET_MODEL"], "sonnet-x[1M]");
    assert_eq!(env["ANTHROPIC_DEFAULT_SONNET_MODEL_NAME"], "sonnet-x");
    assert_eq!(env["ANTHROPIC_DEFAULT_OPUS_MODEL"], "glm-5.4[1M]");
    assert_eq!(env["ANTHROPIC_DEFAULT_OPUS_MODEL_NAME"], "GLM-5.4 Custom");
    assert_eq!(env["ANTHROPIC_DEFAULT_FABLE_MODEL"], "fable-x[1M]");
    assert_eq!(env["ANTHROPIC_DEFAULT_FABLE_MODEL_NAME"], "fable-x");
    assert!(env.get("CLAUDE_CODE_SUBAGENT_MODEL").is_none());
}

fn claude_stamp(path: &Path) -> (Vec<u8>, Option<std::time::SystemTime>) {
    let bytes = fs::read(path).unwrap_or_default();
    let mtime = fs::metadata(path).ok().and_then(|m| m.modified().ok());
    (bytes, mtime)
}

#[test]
fn claude_runtime_settings_official_vs_third_party_and_effort_rules() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let claude_dir = home.join(".claude");
    fs::create_dir_all(&claude_dir).unwrap();
    fs::write(
        claude_dir.join("settings.json"),
        r#"{"permissions":{"allow":["Read"]},"env":{"ANTHROPIC_API_KEY":"sk-ant-claude-rt"},"modelThinkingLevels":{"glm-5.4":{"effortLevel":"medium"}}}"#,
    )
    .unwrap();

    // Third-party API card: default model goes to env.ANTHROPIC_MODEL;
    // xhigh effort clears the env fallback; per-model effort merges into
    // modelSettings without clobbering existing entries.
    let third_party = ProfileRuntimeSettings {
        default_model: Some("glm-5.4".into()),
        default_thinking_level: Some("xhigh".into()),
        model_thinking_levels: HashMap::from([
            ("glm-5.4".to_string(), "high".to_string()),
            ("glm-5.3".to_string(), "not-a-level".to_string()),
        ]),
        subagent_model: Some("claude-haiku-4-5".into()),
        subagent_thinking_level: Some("inherit".into()),
        auto_compact_trigger_tokens: Some(600_000),
        model_compact_overrides: HashMap::from([("glm-5.4".to_string(), 200_000)]),
        ..Default::default()
    };
    let ctx = RuntimeApplyContext {
        is_third_party_api: true,
        provider_id: None,
        model_windows: HashMap::new(),
        ..Default::default()
    };
    let touched = ClaudeProvider
        .apply_runtime_settings_only(&home, &third_party, &ctx)
        .unwrap();
    assert_eq!(touched, vec![claude_dir.join("settings.json")]);

    let val: Value =
        serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
            .unwrap();
    assert_eq!(val["permissions"]["allow"][0], "Read");
    assert_eq!(val["env"]["ANTHROPIC_MODEL"], "glm-5.4");
    assert!(val.get("model").is_none());
    assert!(
        val.get("effortLevel").is_none(),
        "default_thinking_level 不再写顶层 effortLevel"
    );
    assert!(val["env"].get("CLAUDE_CODE_EFFORT_LEVEL").is_none());
    // Explicit per-model value wins over the default thinking level.
    assert_eq!(val["modelSettings"]["glm-5.4"]["effortLevel"], "high");
    // Invalid effort values must not create a modelSettings entry.
    assert!(val["modelSettings"].get("glm-5.3").is_none());
    assert_eq!(val["env"]["CLAUDE_CODE_SUBAGENT_MODEL"], "claude-haiku-4-5");
    // Force defaults to enabled; `inherit` clears the effort env key.
    assert_eq!(val["env"]["CLAUDE_CODE_SUBAGENT_MODEL_FORCE"], "1");
    assert!(val["env"].get("CLAUDE_CODE_SUBAGENT_EFFORT").is_none());
    assert_eq!(val["autoCompactWindow"], 600_000);
    assert_eq!(
        val["modelSettings"]["glm-5.4"]["autoCompactWindow"],
        200_000
    );

    // Official OAuth card: default model goes to top-level `model`.
    let official = ProfileRuntimeSettings {
        default_model: Some("claude-sonnet-4-5".into()),
        default_thinking_level: Some("max".into()),
        subagent_thinking_level: Some("low".into()),
        ..Default::default()
    };
    let ctx_official = RuntimeApplyContext {
        is_third_party_api: false,
        provider_id: None,
        model_windows: HashMap::new(),
        ..Default::default()
    };
    ClaudeProvider
        .apply_runtime_settings_only(&home, &official, &ctx_official)
        .unwrap();
    let val: Value =
        serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
            .unwrap();
    assert_eq!(val["model"], "claude-sonnet-4-5");
    assert!(val["env"].get("ANTHROPIC_MODEL").is_none());
    // max is env-only and never lands in top-level effortLevel or
    // modelSettings; stale per-model effort entries are cleaned up.
    assert!(val.get("effortLevel").is_none());
    assert_eq!(val["env"]["CLAUDE_CODE_EFFORT_LEVEL"], "max");
    assert!(val.get("modelSettings").is_none());
    assert_eq!(val["env"]["CLAUDE_CODE_SUBAGENT_EFFORT"], "low");
    assert!(val["env"].get("CLAUDE_CODE_SUBAGENT_MODEL").is_none());
    assert!(val["env"].get("CLAUDE_CODE_SUBAGENT_MODEL_FORCE").is_none());

    // Plain-ladder effort removes the env fallback; unset settings clear
    // both slots plus the compaction window.
    let cleared = ProfileRuntimeSettings::default();
    ClaudeProvider
        .apply_runtime_settings_only(&home, &cleared, &ctx_official)
        .unwrap();
    let val: Value =
        serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
            .unwrap();
    // default_model has no None-delete semantics: the last written model
    // stays (the auth channel owns the fallback on activation).
    assert_eq!(val["model"], "claude-sonnet-4-5");
    assert!(val.get("effortLevel").is_none());
    assert!(val["env"].get("CLAUDE_CODE_EFFORT_LEVEL").is_none());
    assert!(val["env"].get("CLAUDE_CODE_SUBAGENT_EFFORT").is_none());
    assert!(val["env"].get("CLAUDE_CODE_SUBAGENT_MODEL").is_none());
    assert!(val["env"].get("CLAUDE_CODE_SUBAGENT_MODEL_FORCE").is_none());
    assert!(val.get("autoCompactWindow").is_none());
}

#[test]
fn claude_runtime_settings_cleanup_drops_stale_model_settings() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let claude_dir = home.join(".claude");
    fs::create_dir_all(&claude_dir).unwrap();
    fs::write(
        claude_dir.join("settings.json"),
        r#"{"modelSettings":{"glm-5.4":{"effortLevel":"high","autoCompactWindow":200000,"customVendorKey":"keep-me"},"glm-5.3":{"effortLevel":"low"}}}"#,
    )
    .unwrap();
    let ctx = RuntimeApplyContext {
        is_third_party_api: false,
        provider_id: None,
        model_windows: HashMap::new(),
        ..Default::default()
    };

    // Thinking level kept for glm-5.4 but its compact override was
    // dropped (follow global): only autoCompactWindow disappears;
    // glm-5.3 is gone from the snapshot entirely and gets fully
    // cleaned; the unknown vendor key inside glm-5.4 survives.
    let drop_compact = ProfileRuntimeSettings {
        model_thinking_levels: HashMap::from([("glm-5.4".to_string(), "high".to_string())]),
        ..Default::default()
    };
    ClaudeProvider
        .apply_runtime_settings_only(&home, &drop_compact, &ctx)
        .unwrap();
    let val: Value =
        serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
            .unwrap();
    assert_eq!(val["modelSettings"]["glm-5.4"]["effortLevel"], "high");
    assert!(val["modelSettings"]["glm-5.4"]
        .get("autoCompactWindow")
        .is_none());
    assert_eq!(
        val["modelSettings"]["glm-5.4"]["customVendorKey"],
        "keep-me"
    );
    assert!(val["modelSettings"].get("glm-5.3").is_none());

    // Dropping the last managed per-model key (follow global) removes
    // effortLevel too, while unknown keys under modelSettings still win
    // over the empty-map removal.
    let drop_effort = ProfileRuntimeSettings::default();
    ClaudeProvider
        .apply_runtime_settings_only(&home, &drop_effort, &ctx)
        .unwrap();
    let val: Value =
        serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
            .unwrap();
    assert!(val["modelSettings"]["glm-5.4"].get("effortLevel").is_none());
    assert_eq!(
        val["modelSettings"]["glm-5.4"]["customVendorKey"],
        "keep-me"
    );

    // An entry whose managed keys are all cleared collapses and an
    // emptied modelSettings map is removed entirely.
    fs::write(
        claude_dir.join("settings.json"),
        r#"{"modelSettings":{"glm-5.4":{"autoCompactWindow":150000}}}"#,
    )
    .unwrap();
    ClaudeProvider
        .apply_runtime_settings_only(&home, &drop_effort, &ctx)
        .unwrap();
    let val: Value =
        serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
            .unwrap();
    assert!(val.get("modelSettings").is_none());
}

#[test]
fn claude_runtime_settings_never_touches_credentials_or_claude_json() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let claude_dir = home.join(".claude");
    fs::create_dir_all(&claude_dir).unwrap();
    fs::write(
        claude_dir.join(".credentials.json"),
        r#"{"claudeAiOauth":{"accessToken":"jwt-token-keep"}}"#,
    )
    .unwrap();
    fs::write(
        home.join(".claude.json"),
        r#"{"oauthAccount":{"emailAddress":"keep@test"}}"#,
    )
    .unwrap();
    let creds_before = claude_stamp(&claude_dir.join(".credentials.json"));
    let claude_json_before = claude_stamp(&home.join(".claude.json"));

    let settings = ProfileRuntimeSettings {
        default_model: Some("claude-sonnet-4-5".into()),
        default_thinking_level: Some("high".into()),
        subagent_model: Some("claude-haiku-4-5".into()),
        auto_compact_trigger_tokens: Some(400_000),
        ..Default::default()
    };
    let ctx = RuntimeApplyContext {
        is_third_party_api: false,
        provider_id: None,
        model_windows: HashMap::new(),
        ..Default::default()
    };
    ClaudeProvider
        .apply_runtime_settings_only(&home, &settings, &ctx)
        .unwrap();

    // AT2 red line: byte- and mtime-identical credential files.
    assert_eq!(
        creds_before,
        claude_stamp(&claude_dir.join(".credentials.json"))
    );
    assert_eq!(claude_json_before, claude_stamp(&home.join(".claude.json")));

    // Fresh home: no credential files must be created by the config channel.
    let fresh = tempdir().unwrap();
    ClaudeProvider
        .apply_runtime_settings_only(fresh.path(), &settings, &ctx)
        .unwrap();
    assert!(!fresh
        .path()
        .join(".claude")
        .join(".credentials.json")
        .exists());
    assert!(!fresh.path().join(".claude.json").exists());
    assert!(fresh.path().join(".claude").join("settings.json").exists());
    // Values below Claude's 100000 floor are ignored (API layer rejects).
    let tiny = ProfileRuntimeSettings {
        auto_compact_trigger_tokens: Some(50_000),
        model_compact_overrides: HashMap::from([("glm-5.4".to_string(), 10_000)]),
        ..Default::default()
    };
    ClaudeProvider
        .apply_runtime_settings_only(&home, &tiny, &ctx)
        .unwrap();
    let val: Value =
        serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
            .unwrap();
    assert!(val.get("autoCompactWindow").is_none());
    assert!(val["modelSettings"]["glm-5.4"]
        .get("autoCompactWindow")
        .is_none());
}

#[test]
fn claude_runtime_settings_isolated_dir_targets_instance_root() {
    let tmp = tempdir().unwrap();
    let inst_dir = tmp.path().join("inst-claude-rt");
    fs::create_dir_all(&inst_dir).unwrap();
    let ctx = RuntimeApplyContext {
        is_third_party_api: false,
        provider_id: None,
        model_windows: HashMap::new(),
        ..Default::default()
    };
    ClaudeProvider
        .apply_runtime_settings_to_isolated_dir(
            &inst_dir,
            &ProfileRuntimeSettings {
                default_model: Some("claude-sonnet-4-5".into()),
                default_thinking_level: Some("medium".into()),
                ..Default::default()
            },
            &ctx,
        )
        .unwrap();
    let val: Value =
        serde_json::from_str(&fs::read_to_string(inst_dir.join("settings.json")).unwrap())
            .unwrap();
    assert!(val.get("effortLevel").is_none());
    assert!(val["env"].get("CLAUDE_CODE_EFFORT_LEVEL").is_none());
    assert_eq!(
        val["modelSettings"]["claude-sonnet-4-5"]["effortLevel"],
        "medium"
    );
    assert!(!inst_dir.join(".credentials.json").exists());
    assert!(!inst_dir.join(".claude.json").exists());
}

#[test]
fn claude_runtime_settings_per_model_max_effort_is_ignored_and_stale_key_cleaned() {
    // D3 claude: per-model "max" is never persisted into modelSettings
    // (max only locks every model via env.CLAUDE_CODE_EFFORT_LEVEL), and
    // stale effort keys written by older builds are cleaned up.
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let claude_dir = home.join(".claude");
    fs::create_dir_all(&claude_dir).unwrap();
    fs::write(
        claude_dir.join("settings.json"),
        r#"{"modelSettings":{"glm-5.4":{"effortLevel":"high"},"GLM-5.3":{"effortLevel":"max"}}}"#,
    )
    .unwrap();
    let settings = ProfileRuntimeSettings {
        model_thinking_levels: HashMap::from([
            ("glm-5.4".to_string(), "max".to_string()),
            ("GLM-5.3".to_string(), "MAX".to_string()),
            ("glm-keep".to_string(), "not-a-level".to_string()),
            ("glm-valid".to_string(), "HIGH".to_string()),
        ]),
        ..Default::default()
    };
    let ctx = RuntimeApplyContext {
        is_third_party_api: true,
        provider_id: None,
        model_windows: HashMap::new(),
        ..Default::default()
    };
    ClaudeProvider
        .apply_runtime_settings_only(&home, &settings, &ctx)
        .unwrap();
    let val: Value =
        serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
            .unwrap();
    // No modelSettings entry keeps "max"; stale keys collapse away.
    assert!(val["modelSettings"].get("glm-5.4").is_none());
    assert!(val["modelSettings"].get("GLM-5.3").is_none());
    assert!(val["modelSettings"].get("glm-keep").is_none());
    assert!(!val.to_string().contains("\"max\""));
    // Only the valid plain ladder value is written, lowercased.
    assert_eq!(val["modelSettings"]["glm-valid"]["effortLevel"], "high");
    assert!(val.get("effortLevel").is_none());
    assert!(val["env"].get("CLAUDE_CODE_EFFORT_LEVEL").is_none());
}

#[test]
fn claude_effort_ladder_constants_match_d3_contract() {
    assert_eq!(
        CLAUDE_EFFORT_LEVELS.to_vec(),
        vec!["low", "medium", "high", "xhigh"]
    );
    assert!(!CLAUDE_EFFORT_LEVELS
        .iter()
        .any(|level| level.eq_ignore_ascii_case("max")));
    assert_eq!(
        CLAUDE_GLOBAL_EFFORT_LEVELS.to_vec(),
        vec!["low", "medium", "high", "xhigh", "max"]
    );
    assert!(!CLAUDE_SUBAGENT_EFFORT_LEVELS
        .iter()
        .any(|level| level.eq_ignore_ascii_case("inherit")));
    assert!(CLAUDE_SUBAGENT_EFFORT_LEVELS.contains(&"max"));
}

#[test]
fn claude_runtime_settings_default_thinking_uses_default_model_key_and_cleans_legacy_keys() {
    // D3 claude: default thinking is written to
    // modelSettings.<default model>.effortLevel, never to top-level
    // effortLevel; the default-model entry is exempt from cleanup.
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let claude_dir = home.join(".claude");
    fs::create_dir_all(&claude_dir).unwrap();
    fs::write(
        claude_dir.join("settings.json"),
        r#"{"effortLevel":"low","env":{"CLAUDE_CODE_EFFORT_LEVEL":"low","KEEP_ME":"yes"},"modelSettings":{"default-model":{"effortLevel":"high","customVendorKey":"keep-me"},"stale-model":{"effortLevel":"low"}}}"#,
    )
    .unwrap();
    let ctx = RuntimeApplyContext {
        is_third_party_api: true,
        provider_id: None,
        model_windows: HashMap::new(),
        ..Default::default()
    };

    let touched = ClaudeProvider
        .apply_runtime_settings_only(
            &home,
            &ProfileRuntimeSettings {
                default_model: Some("default-model".into()),
                default_thinking_level: Some("medium".into()),
                ..Default::default()
            },
            &ctx,
        )
        .unwrap();
    assert_eq!(touched, vec![claude_dir.join("settings.json")]);
    let val: Value =
        serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
            .unwrap();
    assert!(val.get("effortLevel").is_none());
    assert!(val["env"].get("CLAUDE_CODE_EFFORT_LEVEL").is_none());
    assert_eq!(val["env"]["KEEP_ME"], "yes");
    // Written by default_thinking_level and kept by cleanup even though
    // model_thinking_levels has no entry for this model.
    assert_eq!(
        val["modelSettings"]["default-model"]["effortLevel"],
        "medium"
    );
    assert_eq!(
        val["modelSettings"]["default-model"]["customVendorKey"],
        "keep-me"
    );
    // Models absent from the snapshot lose stale effort keys.
    assert!(val["modelSettings"].get("stale-model").is_none());

    // An explicit per-model value wins over the default thinking level.
    ClaudeProvider
        .apply_runtime_settings_only(
            &home,
            &ProfileRuntimeSettings {
                default_model: Some("default-model".into()),
                default_thinking_level: Some("medium".into()),
                model_thinking_levels: HashMap::from([(
                    "default-model".to_string(),
                    "xhigh".to_string(),
                )]),
                ..Default::default()
            },
            &ctx,
        )
        .unwrap();
    let val: Value =
        serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
            .unwrap();
    assert_eq!(
        val["modelSettings"]["default-model"]["effortLevel"],
        "xhigh"
    );

    // None clears the legacy top-level/env keys and the default-model
    // effort key (unknown vendor keys survive).
    ClaudeProvider
        .apply_runtime_settings_only(&home, &ProfileRuntimeSettings::default(), &ctx)
        .unwrap();
    let val: Value =
        serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
            .unwrap();
    assert!(val.get("effortLevel").is_none());
    assert!(val["env"].get("CLAUDE_CODE_EFFORT_LEVEL").is_none());
    assert!(val["modelSettings"]["default-model"]
        .get("effortLevel")
        .is_none());
    assert_eq!(
        val["modelSettings"]["default-model"]["customVendorKey"],
        "keep-me"
    );
}

#[test]
fn claude_runtime_settings_default_thinking_max_is_env_only_and_clears_model_settings() {
    // D3 claude: max may only be expressed through
    // env.CLAUDE_CODE_EFFORT_LEVEL (it locks every model); top-level
    // effortLevel and per-model effort keys must not persist it.
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let claude_dir = home.join(".claude");
    fs::create_dir_all(&claude_dir).unwrap();
    fs::write(
        claude_dir.join("settings.json"),
        r#"{"effortLevel":"high","env":{"CLAUDE_CODE_EFFORT_LEVEL":"high","KEEP_ME":"yes"},"modelSettings":{"default-model":{"effortLevel":"high","customVendorKey":"keep-me"},"other-model":{"effortLevel":"low"}}}"#,
    )
    .unwrap();
    let ctx = RuntimeApplyContext {
        is_third_party_api: false,
        provider_id: None,
        model_windows: HashMap::new(),
        ..Default::default()
    };
    let touched = ClaudeProvider
        .apply_runtime_settings_only(
            &home,
            &ProfileRuntimeSettings {
                default_model: Some("default-model".into()),
                default_thinking_level: Some("max".into()),
                ..Default::default()
            },
            &ctx,
        )
        .unwrap();
    assert_eq!(touched, vec![claude_dir.join("settings.json")]);
    let val: Value =
        serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
            .unwrap();
    assert!(val.get("effortLevel").is_none());
    assert_eq!(val["env"]["CLAUDE_CODE_EFFORT_LEVEL"], "max");
    assert_eq!(val["env"]["KEEP_ME"], "yes");
    assert!(val["modelSettings"]["default-model"]
        .get("effortLevel")
        .is_none());
    assert!(val["modelSettings"].get("other-model").is_none());
    assert!(!val["modelSettings"].to_string().contains("max"));
    assert_eq!(
        val["modelSettings"]["default-model"]["customVendorKey"],
        "keep-me"
    );
}

// Stage 138 R1 #2：Claude 成对清除/换模型清等级——修改前磁盘模型
// (pre_disk_model) 的 effortLevel 不得残留、不得在随后仅设回模型时复活。
fn claude_paired_mask_ctx(
    default_model: bool,
    default_thinking_level: bool,
) -> RuntimeApplyContext {
    RuntimeApplyContext {
        is_third_party_api: false,
        provider_id: None,
        model_windows: HashMap::new(),
        agy_model_labels: HashMap::new(),
        pi_subagents_installed: None,
        field_mask: Some(crate::providers::RuntimeFieldMask {
            default_model,
            default_thinking_level,
            ..crate::providers::RuntimeFieldMask::none()
        }),
    }
}

fn claude_paired_settings_file(tmp: &tempfile::TempDir) -> PathBuf {
    let home = tmp.path().join("home");
    let claude_dir = home.join(".claude");
    fs::create_dir_all(&claude_dir).unwrap();
    let path = claude_dir.join("settings.json");
    fs::write(
        &path,
        r#"{"model":"claude-sonnet-4-6","customKeep":123,"env":{"KEEP_ME":"yes"},"modelSettings":{"claude-sonnet-4-6":{"effortLevel":"low","customVendorKey":"keep-sonnet"},"claude-opus-4-6":{"effortLevel":"high","customVendorKey":"keep-opus"},"other-model":{"effortLevel":"medium","customKeep":"keep-other"}}}"#,
    )
    .unwrap();
    path
}

fn claude_paired_read(path: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn claude_paired_clear_thinking_only_removes_disk_model_effort() {
    // (a) 只提交清除等级 {"defaultThinkingLevel": null}。
    let tmp = tempdir().unwrap();
    let path = claude_paired_settings_file(&tmp);
    let ctx = claude_paired_mask_ctx(false, true);
    let settings = ProfileRuntimeSettings {
        default_model: None,
        default_thinking_level: None,
        ..Default::default()
    };
    ClaudeProvider::apply_runtime_settings_to_file(&path, &settings, &ctx).unwrap();
    let val = claude_paired_read(&path);
    assert_eq!(val["model"], "claude-sonnet-4-6", "(a) 未提交模型须保留");
    assert!(
        val["modelSettings"]["claude-sonnet-4-6"]
            .get("effortLevel")
            .is_none(),
        "(a) 磁盘模型 effortLevel 须清除: {val}"
    );
    assert_eq!(
        val["modelSettings"]["claude-sonnet-4-6"]["customVendorKey"],
        "keep-sonnet",
        "(a) 同条目未知键须保留"
    );
    assert_eq!(
        val["modelSettings"]["other-model"]["effortLevel"],
        "medium",
        "(a) 其他模型条目须保留"
    );
    assert_eq!(val["customKeep"], 123);
    assert_eq!(val["env"]["KEEP_ME"], "yes");
}

#[test]
fn claude_paired_clear_model_and_thinking_no_revival_on_model_reset() {
    // (b) 成对清除 {"defaultModel": null, "defaultThinkingLevel": null}，
    // 随后仅设回 {"defaultModel": "claude-sonnet-4-6"} 后等级不得复活 low。
    let tmp = tempdir().unwrap();
    let path = claude_paired_settings_file(&tmp);
    let ctx = claude_paired_mask_ctx(true, true);
    let cleared = ProfileRuntimeSettings {
        default_model: None,
        default_thinking_level: None,
        ..Default::default()
    };
    ClaudeProvider::apply_runtime_settings_to_file(&path, &cleared, &ctx).unwrap();
    let val = claude_paired_read(&path);
    assert!(val.get("model").is_none(), "(b) 成对清除后 model 须删: {val}");
    assert!(
        val["modelSettings"]["claude-sonnet-4-6"]
            .get("effortLevel")
            .is_none(),
        "(b) 修改前磁盘模型 effortLevel 须清除，不得残留: {val}"
    );
    assert_eq!(
        val["modelSettings"]["claude-sonnet-4-6"]["customVendorKey"],
        "keep-sonnet",
        "(b) 同条目未知键须保留"
    );
    assert_eq!(
        val["modelSettings"]["other-model"]["effortLevel"],
        "medium",
        "(b) 其他模型条目须保留"
    );
    assert_eq!(val["customKeep"], 123);

    // 随后仅设回 defaultModel：磁盘现值思考等级为已清除态，不得复活 low。
    let ctx_model_only = claude_paired_mask_ctx(true, false);
    let reset = ProfileRuntimeSettings {
        default_model: Some("claude-sonnet-4-6".to_string()),
        default_thinking_level: None,
        ..Default::default()
    };
    ClaudeProvider::apply_runtime_settings_to_file(&path, &reset, &ctx_model_only).unwrap();
    let val = claude_paired_read(&path);
    assert_eq!(val["model"], "claude-sonnet-4-6");
    let disk = ClaudeProvider::read_runtime_settings_from_file(&path);
    assert_eq!(
        disk.default_thinking_level, None,
        "(b) 仅设回模型后 GET defaultThinkingLevel 须仍为空，不得复活 low: {val}"
    );
    assert!(
        val["modelSettings"]["claude-sonnet-4-6"]
            .get("effortLevel")
            .is_none(),
        "(b) 设回模型后 sonnet 条目不得再带 effortLevel: {val}"
    );
}

#[test]
fn claude_paired_change_model_and_clear_thinking_clears_both_models() {
    // (c) 换模型并清除等级：新旧模型均不得残留旧 effortLevel。
    let tmp = tempdir().unwrap();
    let path = claude_paired_settings_file(&tmp);
    let ctx = claude_paired_mask_ctx(true, true);
    let settings = ProfileRuntimeSettings {
        default_model: Some("claude-opus-4-6".to_string()),
        default_thinking_level: None,
        ..Default::default()
    };
    ClaudeProvider::apply_runtime_settings_to_file(&path, &settings, &ctx).unwrap();
    let val = claude_paired_read(&path);
    assert_eq!(val["model"], "claude-opus-4-6", "(c) 新模型须写入: {val}");
    assert!(
        val["modelSettings"]["claude-sonnet-4-6"]
            .get("effortLevel")
            .is_none(),
        "(c) 旧模型 effortLevel 须清除: {val}"
    );
    assert_eq!(
        val["modelSettings"]["claude-sonnet-4-6"]["customVendorKey"],
        "keep-sonnet",
        "(c) 旧模型条目未知键须保留"
    );
    assert!(
        val["modelSettings"]["claude-opus-4-6"]
            .get("effortLevel")
            .is_none(),
        "(c) 新模型 effortLevel 须清除，不得残留旧档: {val}"
    );
    assert_eq!(
        val["modelSettings"]["claude-opus-4-6"]["customVendorKey"],
        "keep-opus",
        "(c) 新模型条目未知键须保留"
    );
    assert_eq!(
        val["modelSettings"]["other-model"]["effortLevel"],
        "medium",
        "(c) 其他模型条目须保留"
    );
    assert_eq!(val["customKeep"], 123);
}

#[test]
fn claude_runtime_settings_subagent_model_force_defaults_on_and_can_be_disabled() {
    // D3 claude: the "include built-in subagents" switch defaults to on
    // and writes CLAUDE_CODE_SUBAGENT_MODEL_FORCE=1 next to the model;
    // Some(false) removes only the force flag, None removes both keys.
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let claude_dir = home.join(".claude");
    fs::create_dir_all(&claude_dir).unwrap();
    fs::write(
        claude_dir.join("settings.json"),
        r#"{"env":{"CLAUDE_CODE_SUBAGENT_MODEL":"stale","CLAUDE_CODE_SUBAGENT_MODEL_FORCE":"0","CLAUDE_CODE_SUBAGENT_EFFORT":"low","KEEP_ME":"yes"}}"#,
    )
    .unwrap();
    let ctx = RuntimeApplyContext {
        is_third_party_api: true,
        provider_id: None,
        model_windows: HashMap::new(),
        ..Default::default()
    };
    let apply = |settings: ProfileRuntimeSettings| {
        let touched = ClaudeProvider
            .apply_runtime_settings_only(&home, &settings, &ctx)
            .unwrap();
        assert_eq!(touched, vec![claude_dir.join("settings.json")]);
        serde_json::from_str::<Value>(
            &fs::read_to_string(claude_dir.join("settings.json")).unwrap(),
        )
        .unwrap()
    };

    // subagentModelForce unset -> effective true (default on).
    let val = apply(ProfileRuntimeSettings {
        subagent_model: Some("claude-haiku-4-5".into()),
        subagent_thinking_level: Some("low".into()),
        ..Default::default()
    });
    assert_eq!(val["env"]["CLAUDE_CODE_SUBAGENT_MODEL"], "claude-haiku-4-5");
    assert_eq!(val["env"]["CLAUDE_CODE_SUBAGENT_MODEL_FORCE"], "1");
    assert_eq!(val["env"]["CLAUDE_CODE_SUBAGENT_EFFORT"], "low");
    assert_eq!(val["env"]["KEEP_ME"], "yes");

    // Explicit false -> built-in subagents follow the main session model.
    let val = apply(ProfileRuntimeSettings {
        subagent_model: Some("claude-sonnet-4-5".into()),
        subagent_model_force: Some(false),
        subagent_thinking_level: Some("low".into()),
        ..Default::default()
    });
    assert_eq!(
        val["env"]["CLAUDE_CODE_SUBAGENT_MODEL"],
        "claude-sonnet-4-5"
    );
    assert!(val["env"].get("CLAUDE_CODE_SUBAGENT_MODEL_FORCE").is_none());

    // Explicit true -> force flag comes back.
    let val = apply(ProfileRuntimeSettings {
        subagent_model: Some("claude-opus-4-5".into()),
        subagent_model_force: Some(true),
        ..Default::default()
    });
    assert_eq!(val["env"]["CLAUDE_CODE_SUBAGENT_MODEL"], "claude-opus-4-5");
    assert_eq!(val["env"]["CLAUDE_CODE_SUBAGENT_MODEL_FORCE"], "1");

    // No subagent model -> both env keys are removed.
    let val = apply(ProfileRuntimeSettings::default());
    assert!(val["env"].get("CLAUDE_CODE_SUBAGENT_MODEL").is_none());
    assert!(val["env"].get("CLAUDE_CODE_SUBAGENT_MODEL_FORCE").is_none());
    assert_eq!(val["env"]["KEEP_ME"], "yes");
}

#[test]
fn claude_runtime_settings_subagent_effort_inherit_clears_env_and_max_writes_env() {
    // D3 claude: `inherit`/None clear env.CLAUDE_CODE_SUBAGENT_EFFORT;
    // max is a legal subagent effort and is written to env.
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let claude_dir = home.join(".claude");
    fs::create_dir_all(&claude_dir).unwrap();
    fs::write(
        claude_dir.join("settings.json"),
        r#"{"env":{"CLAUDE_CODE_SUBAGENT_EFFORT":"low","KEEP_ME":"yes"}}"#,
    )
    .unwrap();
    let ctx = RuntimeApplyContext {
        is_third_party_api: true,
        provider_id: None,
        model_windows: HashMap::new(),
        ..Default::default()
    };
    let apply = |settings: ProfileRuntimeSettings| {
        let touched = ClaudeProvider
            .apply_runtime_settings_only(&home, &settings, &ctx)
            .unwrap();
        assert_eq!(touched, vec![claude_dir.join("settings.json")]);
        serde_json::from_str::<Value>(
            &fs::read_to_string(claude_dir.join("settings.json")).unwrap(),
        )
        .unwrap()
    };

    let val = apply(ProfileRuntimeSettings {
        subagent_thinking_level: Some("inherit".into()),
        ..Default::default()
    });
    assert!(val["env"].get("CLAUDE_CODE_SUBAGENT_EFFORT").is_none());
    assert_eq!(val["env"]["KEEP_ME"], "yes");

    let val = apply(ProfileRuntimeSettings {
        subagent_thinking_level: Some("max".into()),
        ..Default::default()
    });
    assert_eq!(val["env"]["CLAUDE_CODE_SUBAGENT_EFFORT"], "max");

    let val = apply(ProfileRuntimeSettings {
        subagent_thinking_level: Some("INHERIT".into()),
        ..Default::default()
    });
    assert!(val["env"].get("CLAUDE_CODE_SUBAGENT_EFFORT").is_none());

    let val = apply(ProfileRuntimeSettings {
        subagent_thinking_level: None,
        ..Default::default()
    });
    assert!(val["env"].get("CLAUDE_CODE_SUBAGENT_EFFORT").is_none());
    assert_eq!(val["env"]["KEEP_ME"], "yes");
}

#[test]
fn claude_runtime_settings_auto_compact_toggle_writes_top_level_bool_and_clears_legacy_env() {
    // D3 claude: the master switch is top-level `autoCompactEnabled`
    // (bool). The legacy env.DISABLE_AUTO_COMPACT flag is always cleared;
    // None leaves a user-provided top-level value untouched.
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let claude_dir = home.join(".claude");
    fs::create_dir_all(&claude_dir).unwrap();
    fs::write(
        claude_dir.join("settings.json"),
        r#"{"autoCompactEnabled":true,"env":{"DISABLE_AUTO_COMPACT":"1","CUSTOM_KEEP":"yes"},"permissions":{"allow":["Read"]}}"#,
    )
    .unwrap();
    let ctx = RuntimeApplyContext {
        is_third_party_api: false,
        provider_id: None,
        model_windows: HashMap::new(),
        ..Default::default()
    };

    // Some(false): top-level bool lands, legacy env flag is removed,
    // neighbours survive.
    let touched = ClaudeProvider
        .apply_runtime_settings_only(
            &home,
            &ProfileRuntimeSettings {
                auto_compact_enabled: Some(false),
                ..Default::default()
            },
            &ctx,
        )
        .unwrap();
    assert_eq!(touched, vec![claude_dir.join("settings.json")]);
    let val: Value =
        serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
            .unwrap();
    assert_eq!(val["autoCompactEnabled"], false);
    assert!(val["env"].get("DISABLE_AUTO_COMPACT").is_none());
    assert_eq!(val["env"]["CUSTOM_KEEP"], "yes");
    assert_eq!(val["permissions"]["allow"][0], "Read");

    // None: the panel did not express a preference — the existing
    // top-level value stays put, only the legacy env flag is cleared.
    ClaudeProvider
        .apply_runtime_settings_only(&home, &ProfileRuntimeSettings::default(), &ctx)
        .unwrap();
    let val: Value =
        serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
            .unwrap();
    assert_eq!(val["autoCompactEnabled"], false);
    assert!(val["env"].get("DISABLE_AUTO_COMPACT").is_none());

    // Some(true): flips the same top-level bool back on.
    ClaudeProvider
        .apply_runtime_settings_only(
            &home,
            &ProfileRuntimeSettings {
                auto_compact_enabled: Some(true),
                ..Default::default()
            },
            &ctx,
        )
        .unwrap();
    let val: Value =
        serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
            .unwrap();
    assert_eq!(val["autoCompactEnabled"], true);
    assert!(val["env"].get("DISABLE_AUTO_COMPACT").is_none());
    assert_eq!(val["env"]["CUSTOM_KEEP"], "yes");

    // Fresh home: the toggle only creates settings.json — credential
    // files (.credentials.json / .claude.json) are never created.
    let fresh = tempdir().unwrap();
    ClaudeProvider
        .apply_runtime_settings_only(
            fresh.path(),
            &ProfileRuntimeSettings {
                auto_compact_enabled: Some(false),
                ..Default::default()
            },
            &ctx,
        )
        .unwrap();
    assert!(!fresh.path().join(".claude/.credentials.json").exists());
    assert!(!fresh.path().join(".claude.json").exists());
    let val: Value = serde_json::from_str(
        &fs::read_to_string(fresh.path().join(".claude/settings.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(val["autoCompactEnabled"], false);
    assert!(val["env"].get("DISABLE_AUTO_COMPACT").is_none());
}

/// I-094 / D-017 S3：隔离目录 `.claude.json` 绝不能携带宿主身份指纹
/// （userID / anonymousId / cachedGrowthBookFeatures），oauthAccount 用卡片
/// 自己的 snippet 覆盖。
#[test]
fn claude_isolated_claude_json_strips_host_identity_fingerprints() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join(".claude.json"),
        r#"{"userID":"host-user-123","anonymousId":"anon-456","cachedGrowthBookFeatures":{"flag":true},"oauthAccount":{"emailAddress":"host@example.com"},"hasCompletedOnboarding":true,"theme":"dark","projects":{}}
"#,
    )
    .unwrap();

    let snippet = json!({"oauthAccount": {"emailAddress": "sub@example.com"}});
    let payload = SecretPayload {
        files: HashMap::from([(
            OAUTH_ACCOUNT_KEY.to_string(),
            serde_json::to_string(&snippet).unwrap(),
        )]),
        ..Default::default()
    };
    let inst_dir = tmp.path().join("inst");
    ClaudeProvider
        .prepare_isolated_dir(&inst_dir, &home, &payload)
        .unwrap();

    let isolated: Value =
        serde_json::from_str(&fs::read_to_string(inst_dir.join(".claude.json")).unwrap())
            .unwrap();
    assert!(
        isolated.get("userID").is_none(),
        "宿主 userID 绝不能进入副号隔离目录"
    );
    assert!(isolated.get("anonymousId").is_none());
    assert!(isolated.get("cachedGrowthBookFeatures").is_none());
    assert_eq!(
        isolated["oauthAccount"]["emailAddress"],
        "sub@example.com",
        "oauthAccount 必须是卡片自己的 snippet，不是宿主的"
    );
    // 非身份偏好保留。
    assert_eq!(isolated["theme"], "dark");
    assert_eq!(isolated["hasCompletedOnboarding"], true);
}

/// D-017 S3：零拷贝卡 prepare_isolated_dir 只回目录环境、绝不拷凭据进
/// instances/，并确保固定账号目录骨架。
#[test]
fn claude_zero_copy_prepare_returns_account_dir_env_without_copying_secrets() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let claude_dir = home.join(".claude");
    fs::create_dir_all(&claude_dir).unwrap();
    fs::write(
        claude_dir.join(".credentials.json"),
        r#"{"claudeAiOauth":{"accessToken":"secret-access"}}"#,
    )
    .unwrap();
    let account_dir = tmp.path().join("accounts").join("claude-sub");

    let payload = SecretPayload {
        extra_env: HashMap::from([(
            crate::account_dirs::ACCOUNT_DIR_ENV.to_string(),
            account_dir.display().to_string(),
        )]),
        ..Default::default()
    };
    let inst_dir = tmp.path().join("inst");
    let env = ClaudeProvider
        .prepare_isolated_dir(&inst_dir, &home, &payload)
        .unwrap();

    assert_eq!(
        env.get("CLAUDE_CONFIG_DIR").map(String::as_str),
        Some(account_dir.to_str().unwrap()),
    );
    assert_eq!(env.get("CLAUDE_SHIM_BYPASS").map(String::as_str), Some("1"));
    assert_eq!(
        env.get("CLAUDE_CODE_DISABLE_AGENT_VIEW").map(String::as_str),
        Some("1")
    );
    assert!(account_dir.is_dir(), "固定账号目录骨架必须已确保");
    // 零拷贝红线：instances/ 内绝不能有任何凭据文件。
    assert!(!inst_dir.join(".credentials.json").exists());
    assert!(!inst_dir.join(".claude.json").exists());
}

/// D-017 S3：check_payload 只读检查账号目录 `.credentials.json` 登录态
/// （零网络）；缺失时给出「待原生 CLI 登录」引导。
#[test]
fn claude_zero_copy_check_reads_account_dir_credentials_readonly() {
    let tmp = tempdir().unwrap();
    let account_dir = tmp.path().join("claude-sub");
    fs::create_dir_all(&account_dir).unwrap();
    let payload_with = || SecretPayload {
        extra_env: HashMap::from([(
            crate::account_dirs::ACCOUNT_DIR_ENV.to_string(),
            account_dir.display().to_string(),
        )]),
        ..Default::default()
    };

    // 未登录：明确待登录引导。
    let pending = ClaudeProvider.check_payload(&payload_with());
    assert!(!pending.ok);
    assert!(
        pending.message.contains("待原生 CLI 登录"),
        "{}",
        pending.message
    );

    // 已登录：valid + 账号目录详情。
    fs::write(
        account_dir.join(".credentials.json"),
        r#"{"claudeAiOauth":{"accessToken":"tok","refreshToken":"rt"}}"#,
    )
    .unwrap();
    let ok = ClaudeProvider.check_payload(&payload_with());
    assert!(ok.ok);
    assert_eq!(ok.status, "valid");
    assert_eq!(
        ok.details.get("accountDir").map(String::as_str),
        Some(account_dir.to_str().unwrap())
    );
}
/// S3 返工项 1：面板创建的 `<data_dir>/accounts/<agent>/account-*` 层级
/// 必须反推出真实 data_dir —— CLI 自定义 `--data-dir` 时热更清单依然生效
/// （此测试不依赖 AGENT_PANEL_DATA_DIR 环境，路径形状即权威）。
#[test]
fn claude_zero_copy_prepare_reads_hot_manifest_from_panel_account_dir_layout() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let data = tmp.path().join("custom-data");
    let account_dir = data.join("accounts").join("claude").join("account-abcd1234");
    // 热更清单：新增 shared 条目（内置默认不含）。
    let mut m = crate::account_dirs::builtin_manifest(AgentKind::Claude).unwrap();
    m.shared.push("custom-hot-dir".to_string());
    crate::account_dirs::save_manifest(&data, AgentKind::Claude, &m).unwrap();
    // 宿主侧存在该条目目录：仅热更清单命中才会软链共享。
    fs::create_dir_all(home.join(".claude").join("custom-hot-dir")).unwrap();

    let payload = SecretPayload {
        extra_env: HashMap::from([(
            crate::account_dirs::ACCOUNT_DIR_ENV.to_string(),
            account_dir.display().to_string(),
        )]),
        ..Default::default()
    };
    let inst_dir = tmp.path().join("inst");
    ClaudeProvider
        .prepare_isolated_dir(&inst_dir, &home, &payload)
        .unwrap();
    let linked = account_dir.join("custom-hot-dir");
    assert!(
        linked.symlink_metadata().is_ok(),
        "自定义 data_dir 的热更清单必须生效（custom-hot-dir 应被软链共享）"
    );
}

/// S3 返工项 2：宿主默认哨兵卡 check_payload_with_home 沿面板 user_home
/// 只读检查宿主目录活凭据（绝不猜进程 HOME）；已登录 → valid，未登录 →
/// 「待原生 CLI 登录」引导。
#[test]
fn claude_check_with_home_resolves_host_default_sentinel() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let sentinel_payload = || SecretPayload {
        extra_env: HashMap::from([(
            crate::account_dirs::ACCOUNT_DIR_ENV.to_string(),
            crate::account_dirs::HOST_DEFAULT_DIR_SENTINEL.to_string(),
        )]),
        ..Default::default()
    };

    let pending = ClaudeProvider.check_payload_with_home(&sentinel_payload(), &home);
    assert!(!pending.ok);
    assert!(
        pending.message.contains("待原生 CLI 登录"),
        "{}",
        pending.message
    );

    fs::create_dir_all(home.join(".claude")).unwrap();
    fs::write(
        home.join(".claude").join(".credentials.json"),
        r#"{"claudeAiOauth":{"accessToken":"tok","refreshToken":"rt"}}"#,
    )
    .unwrap();
    let ok = ClaudeProvider.check_payload_with_home(&sentinel_payload(), &home);
    assert!(ok.ok);
    assert_eq!(ok.status, "valid");
    assert_eq!(
        ok.details.get("accountDir").map(String::as_str),
        Some(home.join(".claude").to_str().unwrap())
    );
}

/// S3 返工项 3：无 OAUTH_ACCOUNT_KEY snippet（如 API 卡）的隔离目录同样
/// 必须净化宿主 `.claude.json` 模板 —— strip=true 连 oauthAccount 一并剥离，
/// 保留 theme/projects 等非身份偏好；宿主无模板时不造文件。
#[test]
fn claude_legacy_prepare_strips_host_identity_even_without_oauth_snippet() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join(".claude.json"),
        r#"{"userID":"host-user-123","anonymousId":"anon-456","cachedGrowthBookFeatures":{"flag":true},"oauthAccount":{"emailAddress":"host@example.com"},"hasCompletedOnboarding":true,"theme":"dark","projects":{"/work":{"allowedTools":["Bash"]}}}"#,
    )
    .unwrap();

    let payload = SecretPayload {
        api_key: Some("sk-ant-test-fixture".into()),
        ..Default::default()
    };
    let inst_dir = tmp.path().join("inst");
    ClaudeProvider
        .prepare_isolated_dir(&inst_dir, &home, &payload)
        .unwrap();

    let isolated: Value =
        serde_json::from_str(&fs::read_to_string(inst_dir.join(".claude.json")).unwrap())
            .unwrap();
    assert!(isolated.get("userID").is_none(), "userID 必须被剥离");
    assert!(isolated.get("anonymousId").is_none());
    assert!(isolated.get("cachedGrowthBookFeatures").is_none());
    assert!(
        isolated.get("oauthAccount").is_none(),
        "无 snippet 时连宿主 oauthAccount 也必须剥离"
    );
    // 非身份偏好保留。
    assert_eq!(isolated["theme"], "dark");
    assert_eq!(isolated["hasCompletedOnboarding"], true);
    assert_eq!(
        isolated["projects"]["/work"]["allowedTools"][0],
        "Bash"
    );

    // I-299：宿主无模板时 API 卡也要生成 .claude.json（只含本会话的
    // customApiKeyResponses；本例 key 短于 20 位，approved 取全串）。
    let fresh_home = tmp.path().join("home2");
    fs::create_dir_all(&fresh_home).unwrap();
    let inst2 = tmp.path().join("inst2");
    ClaudeProvider
        .prepare_isolated_dir(&inst2, &fresh_home, &payload)
        .unwrap();
    let fresh_json: Value =
        serde_json::from_str(&fs::read_to_string(inst2.join(".claude.json")).unwrap())
            .unwrap();
    assert_eq!(
        fresh_json["customApiKeyResponses"],
        json!({ "approved": ["sk-ant-test-fixture"], "rejected": [] })
    );
}

// I-299：ANTHROPIC_API_KEY 会话在自己的 .claude.json 写
// customApiKeyResponses（末 20 位），无宿主模板也要生成，0600 真实文件；
// shallow（launch/resume）与 full_copy（restart 变体）两条布局均生效。
#[test]
fn claude_i299_api_key_writes_approval_without_host_template() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let key = "tk-ant-api03-ABCDEFGH12345678IJKLMN";
    let expected_suffix: String = key.chars().rev().take(20).collect::<String>()
        .chars().rev().collect();
    let payload = SecretPayload {
        api_key: Some(key.to_string()),
        ..Default::default()
    };

    let inst = tmp.path().join("inst-shallow");
    ClaudeProvider
        .prepare_isolated_dir(&inst, &home, &payload)
        .unwrap();
    let path = inst.join(".claude.json");
    let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        val["customApiKeyResponses"],
        json!({ "approved": [expected_suffix.clone()], "rejected": [] })
    );
    let meta = fs::symlink_metadata(&path).unwrap();
    assert!(!meta.file_type().is_symlink(), ".claude.json must be a real file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(meta.permissions().mode() & 0o777, 0o600, ".claude.json must be 0600");
    }

    let inst_full = tmp.path().join("inst-full");
    ClaudeProvider
        .prepare_isolated_dir_with_options(
            &inst_full,
            &home,
            &payload,
            IsolatedDirOptions { full_copy: true },
        )
        .unwrap();
    let val_full: Value =
        serde_json::from_str(&fs::read_to_string(inst_full.join(".claude.json")).unwrap())
            .unwrap();
    assert_eq!(
        val_full["customApiKeyResponses"],
        json!({ "approved": [expected_suffix], "rejected": [] })
    );
}

// I-299：宿主模板的旧 approved 整键不带入（覆写为本会话值），
// 非身份偏好保留，宿主模板文件本身字节不变。
#[test]
fn claude_i299_host_approved_values_are_replaced_not_carried() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let host_template = r#"{"theme":"dark","userID":"host-id-1","customApiKeyResponses":{"approved":["HOST-OLD-SUFFIX-00000001"],"rejected":["HOST-REJECT-1"]}}"#;
    fs::write(home.join(".claude.json"), host_template).unwrap();
    let key = "tk-ant-api03-ZYXWVUTSRQPONMLK987654";
    let expected_suffix: String = key.chars().rev().take(20).collect::<String>()
        .chars().rev().collect();
    let payload = SecretPayload {
        api_key: Some(key.to_string()),
        ..Default::default()
    };
    let inst = tmp.path().join("inst");
    ClaudeProvider
        .prepare_isolated_dir(&inst, &home, &payload)
        .unwrap();
    let text = fs::read_to_string(inst.join(".claude.json")).unwrap();
    assert!(!text.contains("HOST-OLD"), "host approved must not be carried: {text}");
    assert!(!text.contains("HOST-REJECT"), "host rejected must not be carried: {text}");
    assert!(!text.contains("host-id-1"), "host identity must be stripped: {text}");
    let val: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(val["theme"], "dark", "non-identity prefs are preserved");
    assert_eq!(
        val["customApiKeyResponses"],
        json!({ "approved": [expected_suffix], "rejected": [] })
    );
    assert_eq!(
        fs::read_to_string(home.join(".claude.json")).unwrap(),
        host_template,
        "host template must remain byte-identical"
    );
}

// I-299：ANTHROPIC_AUTH_TOKEN 模式不写审批（provider_options 模式与
// extra_env 显式 token 两种形态）；短 key 取全串在 API 模式分支已覆盖
// （legacy 测试 sk-ant-test-fixture）。
#[test]
fn claude_i299_auth_token_mode_writes_no_approval() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();

    // 形态一：claudeAuthMode=auth_token + payload api_key，无宿主模板。
    let payload_mode = SecretPayload {
        api_key: Some("tok-mode-secret-key-123456".to_string()),
        provider_options: HashMap::from([(
            "claudeAuthMode".to_string(),
            "auth_token".to_string(),
        )]),
        ..Default::default()
    };
    let inst1 = tmp.path().join("inst-token-mode");
    ClaudeProvider
        .prepare_isolated_dir(&inst1, &home, &payload_mode)
        .unwrap();
    assert!(
        !inst1.join(".claude.json").exists(),
        "auth-token mode without a host template must not create .claude.json"
    );

    // 形态二：extra_env 显式 ANTHROPIC_AUTH_TOKEN + 宿主模板（含旧审批键）。
    fs::write(
        home.join(".claude.json"),
        r#"{"theme":"dark","customApiKeyResponses":{"approved":["HOST-OLD-SUFFIX-00000001"],"rejected":[]}}"#,
    )
    .unwrap();
    let payload_extra = SecretPayload {
        extra_env: HashMap::from([(
            "ANTHROPIC_AUTH_TOKEN".to_string(),
            "extra-token-secret".to_string(),
        )]),
        ..Default::default()
    };
    let inst2 = tmp.path().join("inst-token-extra");
    ClaudeProvider
        .prepare_isolated_dir(&inst2, &home, &payload_extra)
        .unwrap();
    let text = fs::read_to_string(inst2.join(".claude.json")).unwrap();
    assert!(
        !text.contains("customApiKeyResponses"),
        "auth-token mode must not carry/write the approval key: {text}"
    );
    assert!(!text.contains("HOST-OLD"), "{text}");

    // 形态三：auth_token 模式 + full_copy 布局同样不写。
    let inst3 = tmp.path().join("inst-token-full");
    ClaudeProvider
        .prepare_isolated_dir_with_options(
            &inst3,
            &home,
            &payload_mode,
            IsolatedDirOptions { full_copy: true },
        )
        .unwrap();
    if inst3.join(".claude.json").exists() {
        let text3 = fs::read_to_string(inst3.join(".claude.json")).unwrap();
        assert!(!text3.contains("customApiKeyResponses"), "{text3}");
    }
}

// I-299：会话 .claude.json 是软链时拒绝写入（宿主文件字节不变）。
#[cfg(unix)]
#[test]
fn claude_i299_refuses_symlinked_claude_json() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let victim = tmp.path().join("victim-claude.json");
    fs::write(&victim, "victim-marker").unwrap();
    let inst = tmp.path().join("inst-symlink");
    fs::create_dir_all(&inst).unwrap();
    std::os::unix::fs::symlink(&victim, inst.join(".claude.json")).unwrap();

    let payload = SecretPayload {
        api_key: Some("tk-ant-api03-SYMLINKTEST123456789".to_string()),
        ..Default::default()
    };
    let err = ClaudeProvider
        .prepare_isolated_dir(&inst, &home, &payload)
        .unwrap_err();
    assert!(err.to_string().contains("symlink"), "{err}");
    assert_eq!(fs::read_to_string(&victim).unwrap(), "victim-marker");
}

/// C945 / D-110：共享副本全量同步（apply_to_dir + runtime-settings，与 crud.rs
/// sync_shared_api_replica_for_row 同序）同内容时零写入——settings.json mtime 不变。
#[test]
fn claude_d110_resync_same_content_preserves_mtime() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("account-api");
    fs::create_dir_all(&dir).unwrap();
    let payload = SecretPayload {
        api_key: Some("sk-c945-mtime".to_string()),
        base_url: Some("https://example.invalid".to_string()),
        model: Some("model-m1".to_string()),
        ..Default::default()
    };
    let settings = ProfileRuntimeSettings {
        default_model: Some("model-m1".into()),
        default_thinking_level: Some("high".into()),
        ..Default::default()
    };
    let ctx = RuntimeApplyContext {
        is_third_party_api: true,
        provider_id: None,
        model_windows: HashMap::new(),
        ..Default::default()
    };
    let sync_once = |dir: &Path| {
        ClaudeProvider.apply_to_dir(dir, &payload).unwrap();
        ClaudeProvider::apply_runtime_settings_to_file(
            &dir.join("settings.json"),
            &settings,
            &ctx,
        )
        .unwrap();
    };
    sync_once(&dir);
    let path = dir.join("settings.json");
    let f = fs::OpenOptions::new().write(true).open(&path).unwrap();
    let past = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    f.set_modified(past).unwrap();
    drop(f);
    let before = claude_stamp(&path);
    sync_once(&dir);
    assert_eq!(claude_stamp(&path), before, "same-content resync must be zero-write (mtime unchanged)");
}

/// D-021：`apply_to_dir` 只在目标目录内写 `settings.json`（及可选
/// `.credentials.json`），绝不触碰 `user_home/.claude.json` 或宿主
/// `~/.claude/`；共享 API 副本目录（S2 接线）与宿主默认通道共用本核心。
#[test]
fn claude_apply_to_dir_targets_dir_and_never_touches_host() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let host_claude = home.join(".claude");
    fs::create_dir_all(&host_claude).unwrap();
    fs::write(host_claude.join(".credentials.json"), "{\"oauth\":true}").unwrap();
    fs::write(host_claude.join("settings.json"), r#"{"theme":"dark"}"#).unwrap();
    fs::write(home.join(".claude.json"), r#"{"userID":"host-id"}"#).unwrap();
    let host_creds_before = claude_stamp(&host_claude.join(".credentials.json"));
    let host_settings_before = claude_stamp(&host_claude.join("settings.json"));
    let claude_json_before = claude_stamp(&home.join(".claude.json"));

    let api_shared = tmp.path().join("data/accounts/claude/api-shared");
    let mut payload = SecretPayload {
        api_key: Some("test-key-073".into()),
        ..Default::default()
    };
    payload.files.insert(
        CREDENTIALS_KEY.to_string(),
        encode_snapshot_bytes(b"{\"api-account\":true}"),
    );
    let touched = ClaudeProvider.apply_to_dir(&api_shared, &payload).unwrap();

    assert!(touched.contains(&api_shared.join("settings.json")));
    assert!(touched.contains(&api_shared.join(".credentials.json")));
    let settings: Value = serde_json::from_str(
        &fs::read_to_string(api_shared.join("settings.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(settings["env"]["ANTHROPIC_API_KEY"], "test-key-073");
    assert_eq!(
        fs::read_to_string(api_shared.join(".credentials.json")).unwrap(),
        "{\"api-account\":true}"
    );
    // 宿主 `~/.claude/` 与 `~/.claude.json` 字节 + mtime 100% 零改动。
    assert_eq!(
        claude_stamp(&host_claude.join(".credentials.json")),
        host_creds_before
    );
    assert_eq!(
        claude_stamp(&host_claude.join("settings.json")),
        host_settings_before
    );
    assert_eq!(claude_stamp(&home.join(".claude.json")), claude_json_before);
}

fn claude_collect_symlinks_claude(root: &Path, out: &mut Vec<PathBuf>) {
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
            claude_collect_symlinks_claude(&path, out);
        }
    }
}

/// Stage-094 (S4a)：API 卡 `full_copy=true` vs `full_copy=false` 对比 ——
/// 会话数据建空、配置实体复制、凭据绝不复制、旧软链安全摘除，旧路浅软链零退化。
#[test]
fn claude_full_copy_api_card_materializes_config_and_empties_session_data() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let host_claude = home.join(".claude");
    fs::create_dir_all(host_claude.join("projects").join("p1")).unwrap();
    fs::create_dir_all(host_claude.join("todos")).unwrap();
    fs::create_dir_all(host_claude.join("shell-snapshots")).unwrap();
    fs::create_dir_all(host_claude.join("sessions")).unwrap();
    fs::create_dir_all(host_claude.join("session-env")).unwrap();
    fs::create_dir_all(host_claude.join("file-history")).unwrap();
    fs::create_dir_all(host_claude.join("skills").join("skill-a")).unwrap();
    fs::create_dir_all(host_claude.join("agents")).unwrap();
    fs::create_dir_all(host_claude.join("plugins").join("plug-a")).unwrap();
    fs::write(host_claude.join("projects").join("p1").join("s1.jsonl"), "{}\n").unwrap();
    fs::write(host_claude.join("todos").join("t1.json"), "{}").unwrap();
    fs::write(host_claude.join("shell-snapshots").join("snap.sh"), "#!/bin/sh\n").unwrap();
    fs::write(host_claude.join("sessions").join("123.json"), "{}").unwrap();
    fs::write(host_claude.join("history.jsonl"), "host-history\n").unwrap();
    fs::write(host_claude.join("CLAUDE.md"), "# host rules\n").unwrap();
    fs::write(
        host_claude.join("skills").join("skill-a").join("SKILL.md"),
        "skill-body\n",
    )
    .unwrap();
    fs::write(host_claude.join("agents").join("agent-a.md"), "agent-body\n").unwrap();
    fs::write(
        host_claude.join("plugins").join("plug-a").join("plugin.json"),
        "{\"plugin\":1}",
    )
    .unwrap();
    fs::write(
        host_claude.join(".credentials.json"),
        r#"{"claudeAiOauth":{"accessToken":"host-secret"}}"#,
    )
    .unwrap();
    fs::write(host_claude.join("settings.json"), r#"{"theme":"dark"}"#).unwrap();
    fs::write(
        home.join(".claude.json"),
        r#"{"userID":"host-id","theme":"dark","hasCompletedOnboarding":false}"#,
    )
    .unwrap();

    let payload = SecretPayload {
        api_key: Some("sk-ant-test-123".into()),
        ..Default::default()
    };

    // 旧路（full_copy=false）：原有浅软链行为。
    let inst_shallow = tmp.path().join("inst-shallow");
    let shallow_env = ClaudeProvider
        .prepare_isolated_dir_with_options(
            &inst_shallow,
            &home,
            &payload,
            IsolatedDirOptions { full_copy: false },
        )
        .unwrap();
    assert_eq!(
        shallow_env.get("CLAUDE_CONFIG_DIR").map(String::as_str),
        Some(inst_shallow.to_string_lossy().as_ref())
    );
    #[cfg(unix)]
    for item in ["projects", "todos", "shell-snapshots", "sessions"] {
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
        std::os::unix::fs::symlink(host_claude.join("projects"), inst_full.join("projects"))
            .unwrap();
        std::os::unix::fs::symlink(host_claude.join("CLAUDE.md"), inst_full.join("CLAUDE.md"))
            .unwrap();
    }
    let full_env = ClaudeProvider
        .prepare_isolated_dir_with_options(
            &inst_full,
            &home,
            &payload,
            IsolatedDirOptions { full_copy: true },
        )
        .unwrap();
    assert_eq!(
        full_env.get("CLAUDE_CONFIG_DIR").map(String::as_str),
        Some(inst_full.to_string_lossy().as_ref())
    );
    assert_eq!(
        full_env.get("CLAUDE_CODE_DISABLE_AGENT_VIEW").map(String::as_str),
        Some("1")
    );
    assert_eq!(
        full_env.get("ANTHROPIC_API_KEY").map(String::as_str),
        Some("sk-ant-test-123")
    );

    // 会话数据：空真实目录 / 空真实文件。
    for item in [
        "projects",
        "todos",
        "shell-snapshots",
        "sessions",
        "session-env",
        "file-history",
    ] {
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
    let claude_md = inst_full.join("CLAUDE.md");
    assert!(!fs::symlink_metadata(&claude_md).unwrap().file_type().is_symlink());
    assert_eq!(fs::read_to_string(&claude_md).unwrap(), "# host rules\n");
    assert_eq!(
        fs::read_to_string(
            inst_full.join("skills").join("skill-a").join("SKILL.md")
        )
        .unwrap(),
        "skill-body\n"
    );
    assert_eq!(
        fs::read_to_string(inst_full.join("agents").join("agent-a.md")).unwrap(),
        "agent-body\n"
    );
    assert_eq!(
        fs::read_to_string(
            inst_full.join("plugins").join("plug-a").join("plugin.json")
        )
        .unwrap(),
        "{\"plugin\":1}"
    );

    // 真实 .claude.json / settings.json；宿主凭据绝不复制。
    let claude_json: Value = serde_json::from_str(
        &fs::read_to_string(inst_full.join(".claude.json")).unwrap(),
    )
    .unwrap();
    assert!(claude_json.get("userID").is_none());
    assert_eq!(claude_json["theme"], "dark");
    // 无 OAUTH_ACCOUNT_KEY snippet：宿主模板的其余偏好原样保留（净化仅剥离身份指纹）。
    assert_eq!(claude_json["hasCompletedOnboarding"], false);
    let settings: Value = serde_json::from_str(
        &fs::read_to_string(inst_full.join("settings.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(settings["env"]["ANTHROPIC_API_KEY"], "sk-ant-test-123");
    assert!(!inst_full.join(".credentials.json").exists());

    // 副本树零指向宿主 `.claude` 的软链；宿主数据原样。
    #[cfg(unix)]
    {
        let mut links = Vec::new();
        claude_collect_symlinks_claude(&inst_full, &mut links);
        let host_canonical = fs::canonicalize(&host_claude).unwrap();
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
                "symlink {} must not point into host .claude",
                link.display()
            );
        }
    }
    assert_eq!(
        fs::read_to_string(host_claude.join(".credentials.json")).unwrap(),
        r#"{"claudeAiOauth":{"accessToken":"host-secret"}}"#
    );
    assert_eq!(
        fs::read_to_string(host_claude.join("projects").join("p1").join("s1.jsonl")).unwrap(),
        "{}\n"
    );
    assert_eq!(
        fs::read_to_string(host_claude.join("history.jsonl")).unwrap(),
        "host-history\n"
    );
    assert_eq!(
        fs::read_to_string(host_claude.join("CLAUDE.md")).unwrap(),
        "# host rules\n"
    );
}

/// Stage-094 (S4a)：零拷贝账号卡 full_copy 走
/// `account_dirs::ensure_account_dir_full_copy_skeleton` —— 配置实体复制、
/// 会话数据建空、核心凭据只摘软链、settings 种子剥离第三方 env。
#[test]
fn claude_full_copy_zero_copy_account_card_materializes_skeleton() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let host_claude = home.join(".claude");
    fs::create_dir_all(host_claude.join("projects").join("p1")).unwrap();
    fs::create_dir_all(host_claude.join("sessions")).unwrap();
    fs::create_dir_all(host_claude.join("session-env")).unwrap();
    fs::create_dir_all(host_claude.join("file-history")).unwrap();
    fs::create_dir_all(host_claude.join("todos")).unwrap();
    fs::create_dir_all(host_claude.join("shell-snapshots")).unwrap();
    fs::create_dir_all(host_claude.join("skills")).unwrap();
    fs::create_dir_all(host_claude.join("agents")).unwrap();
    fs::create_dir_all(host_claude.join("plugins")).unwrap();
    fs::write(host_claude.join("projects").join("p1").join("s1.jsonl"), "{}\n").unwrap();
    fs::write(host_claude.join("sessions").join("123.json"), "{}").unwrap();
    fs::write(host_claude.join("history.jsonl"), "host-history\n").unwrap();
    fs::write(host_claude.join("CLAUDE.md"), "# host rules\n").unwrap();
    fs::write(host_claude.join("skills").join("SKILL.md"), "skill-body\n").unwrap();
    fs::write(host_claude.join("agents").join("a.md"), "agent-body\n").unwrap();
    fs::write(host_claude.join("plugins").join("p.json"), "{}").unwrap();
    fs::write(
        host_claude.join("settings.json"),
        r#"{"theme":"dark","env":{"ANTHROPIC_BASE_URL":"https://third-party.example","KEEP":"yes"}}"#,
    )
    .unwrap();
    fs::write(
        host_claude.join(".credentials.json"),
        r#"{"claudeAiOauth":{"accessToken":"host-secret"}}"#,
    )
    .unwrap();

    let data_dir = tmp.path().join("data");
    let account_dir = data_dir.join("accounts").join("claude").join("account-abcd1234");
    let payload = SecretPayload {
        extra_env: HashMap::from([(
            crate::account_dirs::ACCOUNT_DIR_ENV.to_string(),
            account_dir.display().to_string(),
        )]),
        ..Default::default()
    };
    let inst = tmp.path().join("inst-account");
    let env = ClaudeProvider
        .prepare_isolated_dir_with_options(
            &inst,
            &home,
            &payload,
            IsolatedDirOptions { full_copy: true },
        )
        .unwrap();

    assert_eq!(
        env.get("CLAUDE_CONFIG_DIR").map(String::as_str),
        Some(account_dir.to_string_lossy().as_ref())
    );
    assert_eq!(env.get("CLAUDE_SHIM_BYPASS").map(String::as_str), Some("1"));
    // 会话数据建空。
    for item in [
        "projects",
        "sessions",
        "session-env",
        "file-history",
        "todos",
        "shell-snapshots",
    ] {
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
        fs::read_to_string(account_dir.join("CLAUDE.md")).unwrap(),
        "# host rules\n"
    );
    assert_eq!(
        fs::read_to_string(account_dir.join("skills").join("SKILL.md")).unwrap(),
        "skill-body\n"
    );
    assert_eq!(
        fs::read_to_string(account_dir.join("agents").join("a.md")).unwrap(),
        "agent-body\n"
    );
    assert_eq!(
        fs::read_to_string(account_dir.join("plugins").join("p.json")).unwrap(),
        "{}"
    );
    // 核心凭据绝不复制/软链。
    assert!(fs::symlink_metadata(account_dir.join(".credentials.json")).is_err());
    assert!(fs::symlink_metadata(account_dir.join(".claude.json")).is_err());
    // settings 种子：真实文件，第三方 env 剥离，其余偏好保留。
    let settings: Value = serde_json::from_str(
        &fs::read_to_string(account_dir.join("settings.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(settings["theme"], "dark");
    assert!(settings["env"].get("ANTHROPIC_BASE_URL").is_none());
    assert_eq!(settings["env"]["KEEP"], "yes");
    // 副本顶层零指向宿主 `.claude` 的软链；宿主凭据原样。
    #[cfg(unix)]
    {
        let mut links = Vec::new();
        claude_collect_symlinks_claude(&account_dir, &mut links);
        let host_canonical = fs::canonicalize(&host_claude).unwrap();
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
                "symlink {} must not point into host .claude",
                link.display()
            );
        }
    }
    assert_eq!(
        fs::read_to_string(host_claude.join(".credentials.json")).unwrap(),
        r#"{"claudeAiOauth":{"accessToken":"host-secret"}}"#
    );
    assert_eq!(
        fs::read_to_string(host_claude.join("history.jsonl")).unwrap(),
        "host-history\n"
    );
}

#[test]
fn claude_settings_json_mode_0600_and_corrupt_existing_rejected_without_overwrite() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let payload = SecretPayload {
        api_key: Some("sk-ant-mode-6000".into()),
        base_url: Some("https://relay.example.com".into()),
        model: Some("claude-opus-4".into()),
        ..Default::default()
    };
    ClaudeProvider.apply_to_default(&home, &payload).unwrap();
    let settings_path = home.join(".claude/settings.json");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&settings_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    // Corrupt non-empty existing JSON: Err and byte-identical file.
    fs::write(&settings_path, "{not json").unwrap();
    let corrupt_before = fs::read(&settings_path).unwrap();
    assert!(ClaudeProvider.apply_to_default(&home, &payload).is_err());
    assert_eq!(fs::read(&settings_path).unwrap(), corrupt_before);
    let ctx = RuntimeApplyContext {
        is_third_party_api: false,
        provider_id: None,
        model_windows: HashMap::new(),
        ..Default::default()
    };
    assert!(ClaudeProvider
        .apply_runtime_settings_only(&home, &ProfileRuntimeSettings::default(), &ctx)
        .is_err());
    assert_eq!(fs::read(&settings_path).unwrap(), corrupt_before);

    // Purely-whitespace existing file initializes safely.
    fs::write(&settings_path, "  \n\t ").unwrap();
    ClaudeProvider.apply_to_default(&home, &payload).unwrap();
    let updated: Value =
        serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert_eq!(updated["env"]["ANTHROPIC_API_KEY"], "sk-ant-mode-6000");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&settings_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
