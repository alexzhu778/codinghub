use super::*;
use crate::config::AppConfig;
use crate::crypto::CryptoService;
use crate::db::Db;
use crate::herdr::HerdrClient;
use crate::models::{AuthKind, SecretPayload};
use axum::http::StatusCode;
use std::collections::HashMap;
use std::fs;
use tempfile::tempdir;

fn make_state(tmp: &tempfile::TempDir) -> AppState {
    let data_dir = tmp.path().join("data");
    let user_home = tmp.path().join("home");
    fs::create_dir_all(&data_dir).unwrap();
    fs::create_dir_all(&user_home).unwrap();
    let crypto = CryptoService::load_or_create(&data_dir).unwrap();
    let db = Db::open(&data_dir.join("agent_panel.db")).unwrap();
    AppState {
        config: AppConfig::resolve(
            Some(data_dir),
            Some(user_home.clone()),
            "127.0.0.1".to_string(),
            0,
            None,
            Vec::new(),
        )
        .unwrap(),
        herdr: HerdrClient::new(user_home),
        oauth: crate::oauth::OAuthManager::new(db.clone(), crypto.clone()),
        db,
        crypto,
    }
}

fn make_summary(
    id: &str,
    agent: AgentKind,
    auth_kind: AuthKind,
    model: Option<String>,
) -> ProfileSummary {
    ProfileSummary {
        id: id.to_string(),
        agent,
        name: format!("{id} card"),
        auth_kind,
        base_url: None,
        model,
        credential_hint: None,
        tags: Vec::new(),
        notes: None,
        is_active_default: false,
        created_at: "2026-12-12T00:00:00Z".to_string(),
        updated_at: "2026-12-12T00:00:00Z".to_string(),
        last_checked_at: None,
        last_check_status: None,
        last_check_message: None,
        quota: None,
        runtime_settings: None,
        cached_models: None,
        pi_provider_id: None,
        pi_live_enabled: None,
        is_host_default: None,
        host_api_remnants: None,
    }
}

fn insert_card(
    state: &AppState,
    summary: ProfileSummary,
    payload: &SecretPayload,
    runtime_settings: Option<ProfileRuntimeSettings>,
) {
    let row = ProfileRow {
        summary: summary.clone(),
        encrypted_payload: state.crypto.encrypt_json(payload).unwrap().into_bytes(),
    };
    state.db.insert_profile(&row).unwrap();
    if let Some(settings) = &runtime_settings {
        state
            .db
            .update_runtime_settings(&summary.id, Some(settings), &summary.created_at)
            .unwrap();
    }
}

fn zero_copy_payload(account_dir_value: &str) -> SecretPayload {
    let mut payload = SecretPayload::default();
    payload
        .extra_env
        .insert(
            crate::account_dirs::ACCOUNT_DIR_ENV.to_string(),
            account_dir_value.to_string(),
        );
    payload
}

/// Claude 宿主默认卡 + isolated 副卡夹具（全程临时 HOME，绝不碰真实宿主）。
struct ClaudeFixture {
    host_id: String,
    isolated_id: String,
    isolated_dir: PathBuf,
    host_settings: PathBuf,
    isolated_settings: PathBuf,
    host_bytes: String,
    isolated_bytes: String,
}

fn claude_fixture(state: &AppState, tmp: &tempfile::TempDir) -> ClaudeFixture {
    let host_dir = state.config.user_home.join(".claude");
    fs::create_dir_all(&host_dir).unwrap();
    let host_settings = host_dir.join("settings.json");
    let host_bytes = r#"{
  "theme": "dark",
  "model": "old-model",
  "permissions": {"allow": ["Read"]},
  "customKeep": 123
}"#
    .to_string();
    fs::write(&host_settings, &host_bytes).unwrap();

    let isolated_dir = state
        .config
        .data_dir
        .join("accounts")
        .join("claude")
        .join("account-fixture1");
    fs::create_dir_all(&isolated_dir).unwrap();
    let isolated_settings = isolated_dir.join("settings.json");
    let isolated_bytes = r#"{
  "theme": "light",
  "model": "old-model",
  "customKeep": "keep-me"
}"#
    .to_string();
    fs::write(&isolated_settings, &isolated_bytes).unwrap();

    let old_settings = ProfileRuntimeSettings {
        default_model: Some("old-model".to_string()),
        default_thinking_level: Some("low".to_string()),
        ..Default::default()
    };
    let _ = tmp;
    insert_card(
        state,
        make_summary(
            "claude-host",
            AgentKind::Claude,
            AuthKind::OAuth,
            Some("old-model".to_string()),
        ),
        &zero_copy_payload(crate::account_dirs::HOST_DEFAULT_DIR_SENTINEL),
        Some(old_settings.clone()),
    );
    insert_card(
        state,
        make_summary(
            "claude-iso",
            AgentKind::Claude,
            AuthKind::OAuth,
            Some("old-model".to_string()),
        ),
        &zero_copy_payload(isolated_dir.to_str().unwrap()),
        Some(old_settings),
    );
    ClaudeFixture {
        host_id: "claude-host".to_string(),
        isolated_id: "claude-iso".to_string(),
        isolated_dir,
        host_settings,
        isolated_settings,
        host_bytes,
        isolated_bytes,
    }
}

fn claude_new_settings() -> ProfileRuntimeSettings {
    ProfileRuntimeSettings {
        default_model: Some("claude-sonnet-4-6".to_string()),
        default_thinking_level: Some("high".to_string()),
        model_thinking_levels: HashMap::from([(
            "claude-sonnet-4-6".to_string(),
            "low".to_string(),
        )]),
        subagent_model: Some("claude-haiku-4-5".to_string()),
        subagent_thinking_level: Some("low".to_string()),
        auto_compact_enabled: Some(true),
        auto_compact_trigger_tokens: Some(200_000),
        auto_compact_keep_recent_tokens: Some(20_000),
        model_compact_overrides: HashMap::from([("claude-sonnet-4-6".to_string(), 150_000)]),
        auto_compact_trigger_expr: Some("80%".to_string()),
        enabled_models: Some(vec![RuntimeModelOption {
            id: "claude-sonnet-4-6".to_string(),
            ..Default::default()
        }]),
        ..Default::default()
    }
}

#[test]
fn sanitize_clears_trimmed_fields_and_keeps_allowed_keys() {
    let mut settings = claude_new_settings();
    settings.default_model = Some("  claude-sonnet-4-6  ".to_string());
    settings.model_keep_recent_overrides = HashMap::from([("m".to_string(), 1_000)]);
    settings.subagent_model_force = Some(false);
    sanitize_agent_default_settings(&mut settings);
    assert_eq!(settings.default_model.as_deref(), Some("claude-sonnet-4-6"));
    assert_eq!(settings.default_thinking_level.as_deref(), Some("high"));
    assert_eq!(settings.subagent_model.as_deref(), Some("claude-haiku-4-5"));
    assert_eq!(settings.auto_compact_enabled, Some(true));
    assert_eq!(settings.auto_compact_trigger_tokens, Some(200_000));
    assert!(settings.model_thinking_levels.is_empty());
    assert!(settings.model_compact_overrides.is_empty());
    assert!(settings.auto_compact_keep_recent_tokens.is_none());
    assert!(settings.auto_compact_trigger_expr.is_none());
    assert!(settings.model_keep_recent_overrides.is_empty());
    assert!(settings.enabled_models.is_none());
    assert!(settings.subagent_model_force.is_none());
}

#[test]
fn pi_agent_defaults_forward_global_roundtrip_and_preserve_enabled_models() {
    let tmp = tempdir().unwrap();
    let state = make_state(&tmp);
    let agent_dir = state.config.user_home.join(".pi").join("agent");
    fs::create_dir_all(&agent_dir).unwrap();
    fs::write(
        agent_dir.join("auth.json"),
        r#"{"zai-coding-cn":{"type":"api_key","key":"sk-zai-live"}}"#,
    )
    .unwrap();
    fs::write(
        agent_dir.join("models.json"),
        r#"{"providers":{"zai-coding-cn":{"models":[{"id":"glm-5.4","name":"GLM 5.4","contextWindow":200000}]}}}"#,
    )
    .unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let resp = rt
        .block_on(put_agent_default_runtime_settings(
            State(state.clone()),
            Path("pi".to_string()),
            Json(serde_json::json!({
                "defaultModel": "glm-5.4",
                "modelThinkingLevels": {"glm-5.4": "high"},
                "enabledModels": [{"id": "glm-5.4"}]
            })),
        ))
        .unwrap();
    let got = rt
        .block_on(get_agent_default_runtime_settings(
            State(state.clone()),
            Path("pi".to_string()),
        ))
        .unwrap();
    assert_eq!(resp.0["runtimeSettings"]["defaultModel"], "glm-5.4");
    assert_eq!(got.0["runtimeSettings"]["defaultModel"], "glm-5.4");
    let enabled = got.0["runtimeSettings"]["enabledModels"]
        .as_array()
        .expect("pi enabledModels must be preserved through the forward");
    assert_eq!(enabled.len(), 1);
    assert_eq!(enabled[0]["id"], "glm-5.4");
    // pi 转调不写其他 Agent 的默认值文件。
    assert!(!defaults_file_path(&state.config.data_dir).exists());
}

#[test]
fn omp_agent_defaults_transfers_400_for_get_and_put() {
    let tmp = tempdir().unwrap();
    let state = make_state(&tmp);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let get_err = rt
        .block_on(get_agent_default_runtime_settings(
            State(state.clone()),
            Path("omp".to_string()),
        ))
        .unwrap_err();
    assert_eq!(get_err.status, StatusCode::BAD_REQUEST);
    assert!(get_err.message.contains("omp"), "{}", get_err.message);
    let put_err = rt
        .block_on(put_agent_default_runtime_settings(
            State(state.clone()),
            Path("omp".to_string()),
            Json(serde_json::json!({"defaultModel": "m"})),
        ))
        .unwrap_err();
    assert_eq!(put_err.status, StatusCode::BAD_REQUEST);
    assert!(put_err.message.contains("omp"), "{}", put_err.message);
}

#[test]
fn claude_bulk_apply_via_put_backs_up_downlinks_and_trims() {
    let tmp = tempdir().unwrap();
    let state = make_state(&tmp);
    let fx = claude_fixture(&state, &tmp);
    let rt = tokio::runtime::Runtime::new().unwrap();

    let resp = rt
        .block_on(put_agent_default_runtime_settings(
            State(state.clone()),
            Path("claude".to_string()),
            Json(serde_json::json!({
                "defaultModel": "claude-sonnet-4-6",
                "defaultThinkingLevel": "high",
                "subagentModel": "claude-haiku-4-5",
                "subagentThinkingLevel": "low",
                "autoCompactEnabled": true,
                "autoCompactTriggerTokens": 200000
            })),
        ))
        .unwrap();
    assert_eq!(resp.0["agent"], "claude");
    // I-591: PUT 下发到宿主原生 + 全部官方鉴权副本（2 个账户），api 副本除外。
    assert_eq!(resp.0["appliedCount"], 2);
    assert_eq!(resp.0["accountCount"], 2);
    assert_eq!(resp.0["nativeConfigured"], false);
    let backup_id = resp.0["backupId"].as_str().unwrap().to_string();
    assert!(!backup_id.is_empty());

    // 正式备份已落盘可查（backup 目录条目含 backupId 前 8 位短 id）。
    let backup_root = state.config.data_dir.join("backups").join("claude");
    let backup_found = fs::read_dir(&backup_root)
        .unwrap()
        .filter_map(|e| e.ok())
        .any(|e| e.file_name().to_string_lossy().contains(&backup_id[..8]));
    assert!(backup_found, "backup dir for {backup_id} must exist under {}", backup_root.display());

    // 默认值文件已保存且精简字段被裁剪。
    let stored = load_agent_default_settings(&state.config.data_dir, AgentKind::Claude)
        .expect("defaults file must contain claude entry");
    assert_eq!(stored.default_model.as_deref(), Some("claude-sonnet-4-6"));
    assert!(stored.model_thinking_levels.is_empty());
    assert!(stored.model_compact_overrides.is_empty());
    assert!(stored.enabled_models.is_none());
    assert!(stored.auto_compact_keep_recent_tokens.is_none());
    assert!(stored.auto_compact_trigger_expr.is_none());

    // I-591: 宿主原生与官方鉴权隔离副本配置文件均更新，且各自保留原有主题与自定义字段。
    for (path, theme, custom) in [
        (&fx.host_settings, "dark", serde_json::json!(123)),
        (&fx.isolated_settings, "light", serde_json::json!("keep-me")),
    ] {
        let val: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(val["model"], "claude-sonnet-4-6", "{}", path.display());
        assert_eq!(
            val["modelSettings"]["claude-sonnet-4-6"]["effortLevel"], "high",
            "{}",
            path.display()
        );
        assert_eq!(
            val["env"]["CLAUDE_CODE_SUBAGENT_MODEL"], "claude-haiku-4-5",
            "{}",
            path.display()
        );
        assert_eq!(val["autoCompactEnabled"], true, "{}", path.display());
        assert_eq!(val["autoCompactWindow"], 200_000, "{}", path.display());
        assert_eq!(val["theme"], theme, "{}", path.display());
        assert_eq!(val["customKeep"], custom, "{}", path.display());
    }
    let host_val: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&fx.host_settings).unwrap()).unwrap();
    assert_eq!(host_val["permissions"]["allow"], serde_json::json!(["Read"]));

    // Stage 166 (M4-1): 仅宿主原生卡 DB 同步，隔离副本卡 DB 保持原值。
    for id in [&fx.host_id] {
        let row = state.db.get_profile(id).unwrap().unwrap();
        let rt_settings = row.summary.runtime_settings.expect("db runtime settings");
        assert_eq!(rt_settings.default_model.as_deref(), Some("claude-sonnet-4-6"));
        assert_eq!(rt_settings.default_thinking_level.as_deref(), Some("high"));
        assert!(rt_settings.model_thinking_levels.is_empty(), "{id}");
        assert!(rt_settings.model_compact_overrides.is_empty(), "{id}");
        assert!(rt_settings.enabled_models.is_none(), "{id}");
    }

    // GET 返回同形态（settings / accountCount / capabilities）。
    let got = rt
        .block_on(get_agent_default_runtime_settings(
            State(state.clone()),
            Path("claude".to_string()),
        ))
        .unwrap();
    assert_eq!(got.0["settings"]["defaultModel"], "claude-sonnet-4-6");
    assert_eq!(got.0["accountCount"], 2);
    assert_eq!(got.0["capabilities"]["supported"], true);
    let _ = fx.isolated_dir;
}

#[test]
fn codex_bulk_apply_preserves_toml_other_content() {
    let tmp = tempdir().unwrap();
    let state = make_state(&tmp);
    let host_dir = state.config.user_home.join(".codex");
    fs::create_dir_all(&host_dir).unwrap();
    // 宿主 models_cache 提供候选模型与推理等级（校验与 availableModels 来源）。
    fs::write(
        host_dir.join("models_cache.json"),
        r#"{"models":[
                {"slug":"gpt-5.1","display_name":"GPT-5.1","context_window":400000,"supported_reasoning_levels":[{"effort":"low"},{"effort":"high"}]},
                {"slug":"gpt-5.1-codex","display_name":"GPT-5.1 Codex","context_window":400000,"supported_reasoning_levels":[{"effort":"low"},{"effort":"high"}]}
            ]}"#,
    )
    .unwrap();
    let host_config = host_dir.join("config.toml");
    let host_toml = "# sentinel comment\nmodel = \"old-model\"\nmodel_reasoning_effort = \"low\"\n\n[custom_section]\nkeep_me = \"sentinel\"\n\n[agents]\ndefault_subagent_model = \"old-sub\"\n";
    fs::write(&host_config, host_toml).unwrap();

    let isolated_dir = state
        .config
        .data_dir
        .join("accounts")
        .join("codex")
        .join("account-fixture1");
    fs::create_dir_all(&isolated_dir).unwrap();
    let isolated_config = isolated_dir.join("config.toml");
    fs::write(
        &isolated_config,
        "model = \"old-model\"\n\n[custom_section]\nkeep_me = \"iso-sentinel\"\n",
    )
    .unwrap();

    let old_settings = ProfileRuntimeSettings {
        default_model: Some("old-model".to_string()),
        ..Default::default()
    };
    insert_card(
        &state,
        make_summary(
            "codex-host",
            AgentKind::Codex,
            AuthKind::OAuth,
            Some("old-model".to_string()),
        ),
        &zero_copy_payload(crate::account_dirs::HOST_DEFAULT_DIR_SENTINEL),
        Some(old_settings.clone()),
    );
    insert_card(
        &state,
        make_summary(
            "codex-iso",
            AgentKind::Codex,
            AuthKind::OAuth,
            Some("old-model".to_string()),
        ),
        &zero_copy_payload(isolated_dir.to_str().unwrap()),
        Some(old_settings),
    );

    let settings = ProfileRuntimeSettings {
        default_model: Some("gpt-5.1".to_string()),
        default_thinking_level: Some("high".to_string()),
        model_thinking_levels: HashMap::from([("gpt-5.1".to_string(), "low".to_string())]),
        subagent_model: Some("gpt-5.1-codex".to_string()),
        subagent_thinking_level: Some("low".to_string()),
        auto_compact_enabled: Some(true),
        auto_compact_trigger_tokens: Some(400_000),
        enabled_models: Some(vec![RuntimeModelOption {
            id: "gpt-5.1".to_string(),
            ..Default::default()
        }]),
        ..Default::default()
    };
    let outcome = apply_agent_defaults_with_hook(&state, AgentKind::Codex, settings, |_id, _idx| {
        Ok(())
    })
    .expect("codex bulk apply must succeed");
    // I-591: 下发至原生 + 官方鉴权副本（2 个账户）。
    assert_eq!(outcome.applied_count, 2);
    assert!(load_agent_default_settings(&state.config.data_dir, AgentKind::Codex).is_some());

    let host_after = fs::read_to_string(&host_config).unwrap();
    assert!(host_after.contains("model = \"gpt-5.1\""), "{host_after}");
    assert!(host_after.contains("model_reasoning_effort = \"high\""), "{host_after}");
    assert!(host_after.contains("default_subagent_model = \"gpt-5.1-codex\""), "{host_after}");
    assert!(host_after.contains("default_subagent_reasoning_effort = \"low\""), "{host_after}");
    // 未触及内容逐字节保留（toml_edit 保形）。
    assert!(host_after.contains("# sentinel comment"), "{host_after}");
    assert!(host_after.contains("[custom_section]"), "{host_after}");
    assert!(host_after.contains("keep_me = \"sentinel\""), "{host_after}");
    assert!(host_after.contains("model_auto_compact_token_limit = 400000"), "{host_after}");

    // I-591: 官方鉴权隔离副本也会同步收到本次下发。
    let iso_after = fs::read_to_string(&isolated_config).unwrap();
    assert!(iso_after.contains("model = \"gpt-5.1\""), "{iso_after}");
    assert!(iso_after.contains("keep_me = \"iso-sentinel\""), "{iso_after}");

    for id in ["codex-host"] {
        let row = state.db.get_profile(id).unwrap().unwrap();
        let stored_rt = row.summary.runtime_settings.expect("db runtime settings");
        assert_eq!(stored_rt.default_model.as_deref(), Some("gpt-5.1"), "{id}");
        assert!(stored_rt.model_thinking_levels.is_empty(), "{id}");
        assert!(stored_rt.enabled_models.is_none(), "{id}");
    }
}

#[test]
fn injected_failure_rolls_back_host_file_db_and_defaults_file() {
    let tmp = tempdir().unwrap();
    let state = make_state(&tmp);
    let fx = claude_fixture(&state, &tmp);
    assert!(!defaults_file_path(&state.config.data_dir).exists());

    // Stage 166 (M4-1): 仅下发宿主原生卡，因此在宿主卡上注入失败验证回滚。
    let host_id = fx.host_id.clone();
    let err = apply_agent_defaults_with_hook(
        &state,
        AgentKind::Claude,
        claude_new_settings(),
        |profile_id, _idx| {
            if profile_id == host_id {
                Err("injected failure on native account".to_string())
            } else {
                Ok(())
            }
        },
    )
    .unwrap_err();
    assert_eq!(err.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(err.message.contains(&fx.host_id), "{}", err.message);
    assert!(err.message.contains("回滚"), "{}", err.message);

    // 第 1 个（宿主卡）已写入成功又被逐字节还原；第 2 个文件未被改动。
    assert_eq!(fs::read_to_string(&fx.host_settings).unwrap(), fx.host_bytes);
    assert_eq!(fs::read_to_string(&fx.isolated_settings).unwrap(), fx.isolated_bytes);

    // DB 还原：runtime_settings 与 model 列回到下发前快照。
    for id in [&fx.host_id, &fx.isolated_id] {
        let row = state.db.get_profile(id).unwrap().unwrap();
        let restored = row.summary.runtime_settings.expect("restored settings");
        assert_eq!(restored.default_model.as_deref(), Some("old-model"), "{id}");
        assert_eq!(restored.default_thinking_level.as_deref(), Some("low"), "{id}");
        assert_eq!(row.summary.model.as_deref(), Some("old-model"), "{id}");
    }

    // 默认值文件未落脏值（此前不存在则仍不存在）。
    assert!(!defaults_file_path(&state.config.data_dir).exists());
    assert!(load_agent_default_settings(&state.config.data_dir, AgentKind::Claude).is_none());
}

#[test]
fn seed_hook_fills_none_and_never_overrides_explicit() {
    let tmp = tempdir().unwrap();
    let state = make_state(&tmp);
    let isolated_dir = state
        .config
        .data_dir
        .join("accounts")
        .join("claude")
        .join("account-seed1");
    fs::create_dir_all(&isolated_dir).unwrap();
    let settings_path = isolated_dir.join("settings.json");
    fs::write(&settings_path, r#"{"theme":"dark","model":"old-model"}"#).unwrap();

    insert_card(
        &state,
        make_summary(
            "seed-none",
            AgentKind::Claude,
            AuthKind::OAuth,
            Some("old-model".to_string()),
        ),
        &zero_copy_payload(isolated_dir.to_str().unwrap()),
        None,
    );
    let explicit = ProfileRuntimeSettings {
        default_model: Some("explicit-model".to_string()),
        default_thinking_level: Some("low".to_string()),
        ..Default::default()
    };
    insert_card(
        &state,
        make_summary(
            "seed-explicit",
            AgentKind::Claude,
            AuthKind::OAuth,
            Some("explicit-model".to_string()),
        ),
        &zero_copy_payload(isolated_dir.to_str().unwrap()),
        Some(explicit.clone()),
    );

    let mut defaults = claude_new_settings();
    sanitize_agent_default_settings(&mut defaults);
    save_agent_default_settings(&state.config.data_dir, AgentKind::Claude, &defaults).unwrap();

    // 未显式指定 → 播种（DB + summary + 绑定目录配置文件同步落盘）。
    let mut summary_none = state
        .db
        .get_profile("seed-none")
        .unwrap()
        .unwrap()
        .summary;
    assert!(summary_none.runtime_settings.is_none());
    seed_profile_defaults_if_configured(&state, &mut summary_none);
    assert_eq!(
        summary_none
            .runtime_settings
            .as_ref()
            .unwrap()
            .default_model
            .as_deref(),
        Some("claude-sonnet-4-6")
    );
    let db_row = state.db.get_profile("seed-none").unwrap().unwrap();
    assert_eq!(
        db_row
            .summary
            .runtime_settings
            .as_ref()
            .unwrap()
            .default_model
            .as_deref(),
        Some("claude-sonnet-4-6")
    );
    let val: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert_eq!(val["model"], "claude-sonnet-4-6");
    assert_eq!(val["theme"], "dark");

    // 已显式指定 → 钩子恒空转，DB 与 summary 原样。
    let mut summary_explicit = state
        .db
        .get_profile("seed-explicit")
        .unwrap()
        .unwrap()
        .summary;
    seed_profile_defaults_if_configured(&state, &mut summary_explicit);
    assert_eq!(
        summary_explicit
            .runtime_settings
            .as_ref()
            .unwrap()
            .default_model
            .as_deref(),
        Some("explicit-model")
    );
    let db_explicit = state.db.get_profile("seed-explicit").unwrap().unwrap();
    assert_eq!(
        db_explicit
            .summary
            .runtime_settings
            .as_ref()
            .unwrap()
            .default_model
            .as_deref(),
        Some("explicit-model")
    );
}

#[test]
fn create_zero_copy_account_seeds_agent_defaults() {
    let tmp = tempdir().unwrap();
    let state = make_state(&tmp);
    let mut defaults = claude_new_settings();
    sanitize_agent_default_settings(&mut defaults);
    save_agent_default_settings(&state.config.data_dir, AgentKind::Claude, &defaults).unwrap();

    let rt = tokio::runtime::Runtime::new().unwrap();
    let (status, Json(val)) = rt
        .block_on(super::super::profiles::create_zero_copy_account(
            State(state.clone()),
            Json(super::super::profiles::CreateZeroCopyAccountRequest {
                agent: "claude".to_string(),
                name: "seeded via create".to_string(),
                mode: "isolated".to_string(),
                import_host_credentials: None,
                tags: None,
                notes: None,
                clean_host_api_remnants: None,
            }),
        ))
        .unwrap();
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        val["profile"]["runtimeSettings"]["defaultModel"],
        "claude-sonnet-4-6"
    );
    let profile_id = val["profile"]["id"].as_str().unwrap().to_string();
    let row = state.db.get_profile(&profile_id).unwrap().unwrap();
    assert_eq!(
        row.summary
            .runtime_settings
            .as_ref()
            .unwrap()
            .default_model
            .as_deref(),
        Some("claude-sonnet-4-6")
    );
}

/// C569：单一 API agent（claude）批量下发跳过受管 + 旧 ApiKey 卡：
/// 官方宿主卡更新，两张 ApiKey 卡的 DB 与 api-shared 磁盘文件
/// 逐字节未改，`accountCount` / `availableModels` 也不含 ApiKey 卡。
#[test]
fn claude_bulk_apply_skips_managed_and_legacy_api_key_cards() {
    let tmp = tempdir().unwrap();
    let state = make_state(&tmp);

    // 宿主官方（OAuth）卡 + 其绑定配置文件。
    let host_dir = state.config.user_home.join(".claude");
    fs::create_dir_all(&host_dir).unwrap();
    let host_settings = host_dir.join("settings.json");
    fs::write(
        &host_settings,
        r#"{"theme":"dark","model":"old-model","customKeep":123}"#,
    )
    .unwrap();
    let old_settings = ProfileRuntimeSettings {
        default_model: Some("old-model".to_string()),
        default_thinking_level: Some("low".to_string()),
        ..Default::default()
    };
    insert_card(
        &state,
        make_summary(
            "claude-host",
            AgentKind::Claude,
            AuthKind::OAuth,
            Some("old-model".to_string()),
        ),
        &zero_copy_payload(crate::account_dirs::HOST_DEFAULT_DIR_SENTINEL),
        Some(old_settings),
    );

    // api-shared 共享副本磁盘文件哨兵字节（两张 ApiKey 卡共用此文件）。
    let shared_dir = state.config.agent_api_shared_dir(AgentKind::Claude);
    fs::create_dir_all(&shared_dir).unwrap();
    let shared_settings = shared_dir.join("settings.json");
    let shared_bytes =
        br#"{"model":"api-only-model","apiSentinel":"keep-me-byte-for-byte"}"#.to_vec();
    fs::write(&shared_settings, &shared_bytes).unwrap();

    let api_old_settings = ProfileRuntimeSettings {
        default_model: Some("api-only-model".to_string()),
        default_thinking_level: Some("low".to_string()),
        ..Default::default()
    };
    let mut managed_payload = SecretPayload::default();
    managed_payload.api_key = Some("sk-managed".to_string());
    managed_payload.model = Some("api-only-model".to_string());
    let mut managed_summary = make_summary(
        "claude-api-managed",
        AgentKind::Claude,
        AuthKind::ApiKey,
        Some("api-only-model".to_string()),
    );
    managed_summary.tags = vec!["managed-by: api-pool:claude".to_string()];
    insert_card(
        &state,
        managed_summary,
        &managed_payload,
        Some(api_old_settings.clone()),
    );

    let mut legacy_payload = SecretPayload::default();
    legacy_payload.api_key = Some("sk-legacy".to_string());
    legacy_payload.model = Some("api-only-model".to_string());
    insert_card(
        &state,
        make_summary(
            "claude-api-legacy",
            AgentKind::Claude,
            AuthKind::ApiKey,
            Some("api-only-model".to_string()),
        ),
        &legacy_payload,
        Some(api_old_settings),
    );

    let managed_before = state
        .db
        .get_profile("claude-api-managed")
        .unwrap()
        .unwrap()
        .summary;
    let legacy_before = state
        .db
        .get_profile("claude-api-legacy")
        .unwrap()
        .unwrap()
        .summary;

    let rt = tokio::runtime::Runtime::new().unwrap();
    let resp = rt
        .block_on(put_agent_default_runtime_settings(
            State(state.clone()),
            Path("claude".to_string()),
            Json(serde_json::json!({
                "defaultModel": "claude-sonnet-4-6",
                "defaultThinkingLevel": "high",
                "subagentModel": "claude-haiku-4-5",
                "subagentThinkingLevel": "low",
                "autoCompactEnabled": true,
                "autoCompactTriggerTokens": 200000
            })),
        ))
        .unwrap();
    assert_eq!(resp.0["appliedCount"], 1, "仅官方宿主卡计入下发目标");
    assert_eq!(resp.0["accountCount"], 1, "ApiKey 卡不计入 accountCount");

    // 官方宿主卡已更新（DB + 磁盘）。
    let host_row = state.db.get_profile("claude-host").unwrap().unwrap();
    assert_eq!(
        host_row
            .summary
            .runtime_settings
            .as_ref()
            .unwrap()
            .default_model
            .as_deref(),
        Some("claude-sonnet-4-6")
    );
    let host_val: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&host_settings).unwrap()).unwrap();
    assert_eq!(host_val["model"], "claude-sonnet-4-6");
    assert_eq!(host_val["customKeep"], 123);

    // 两张 ApiKey 卡的 DB runtime_settings_json / model 逐值未改
    // （含 updated_at 未被触碰），api-shared 文件逐字节未改。
    for (id, before) in [
        ("claude-api-managed", &managed_before),
        ("claude-api-legacy", &legacy_before),
    ] {
        let after = state.db.get_profile(id).unwrap().unwrap().summary;
        assert_eq!(after.runtime_settings, before.runtime_settings, "{id}");
        assert_eq!(after.model, before.model, "{id}");
        assert_eq!(after.updated_at, before.updated_at, "{id}");
    }
    assert_eq!(fs::read(&shared_settings).unwrap(), shared_bytes);

    // GET：accountCount 只计官方卡，availableModels 不混入 ApiKey 模型。
    let got = rt
        .block_on(get_agent_default_runtime_settings(
            State(state.clone()),
            Path("claude".to_string()),
        ))
        .unwrap();
    assert_eq!(got.0["accountCount"], 1);
    assert!(got.0.get("piEffective").is_none(), "非 pi 不得带 piEffective");
    let available_ids: Vec<&str> = got.0["availableModels"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert!(
        !available_ids.contains(&"api-only-model"),
        "availableModels 不得混入 ApiKey 卡模型: {available_ids:?}"
    );

    // 播种钩子同样跳过 ApiKey 卡：runtime 为 None 的受管卡克隆
    // 传入后仍为 None，DB 原行不被改写。
    let mut seed_candidate = managed_before.clone();
    seed_candidate.runtime_settings = None;
    seed_profile_defaults_if_configured(&state, &mut seed_candidate);
    assert!(seed_candidate.runtime_settings.is_none());
    assert_eq!(seed_candidate.model, managed_before.model);
    let managed_after_seed = state
        .db
        .get_profile("claude-api-managed")
        .unwrap()
        .unwrap()
        .summary;
    assert_eq!(
        managed_after_seed.runtime_settings,
        managed_before.runtime_settings
    );
}

/// C569：pi「首选 + 实际生效」——首选可用时无回落；卸下首选 API
/// 后首选值保留、实际生效回落到剩余 API 第一个模型、思考等级按
/// 最近支持档降档；接回后自动恢复首选。
#[test]
fn pi_preferred_and_effective_fallback_recovery_and_thinking_downgrade() {
    let tmp = tempdir().unwrap();
    let state = make_state(&tmp);
    let agent_dir = state.config.user_home.join(".pi").join("agent");
    fs::create_dir_all(&agent_dir).unwrap();
    let auth_path = agent_dir.join("auth.json");
    let settings_path = agent_dir.join("settings.json");
    let write_auth = |auth_json: &str| fs::write(&auth_path, auth_json).unwrap();
    let write_scoped = |models: &[&str]| {
        let mut cur: serde_json::Value = fs::read_to_string(&settings_path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| serde_json::json!({}));
        cur["enabledModels"] = serde_json::json!(models); fs::write(&settings_path, cur.to_string()).unwrap();
    };
    write_auth(
        r#"{"vendorA":{"type":"api_key","key":"sk-a"},"vendorB":{"type":"api_key","key":"sk-b"}}"#,
    );
    fs::write(
        agent_dir.join("models.json"),
        r#"{"providers":{
                "vendorA":{"models":[{"id":"model-a","name":"Model A","contextWindow":200000,"thinkingLevelMap":{"low":"low","medium":"medium","high":"high","xhigh":"xhigh"}}]},
                "vendorB":{"models":[{"id":"model-b","name":"Model B","contextWindow":200000,"thinkingLevelMap":{"low":"low","medium":"medium","high":"high"}}]}
            }}"#,
    )
    .unwrap();
    write_scoped(&["vendorA/model-a", "vendorB/model-b"]);

    let rt = tokio::runtime::Runtime::new().unwrap();
    let put_resp = rt
        .block_on(put_agent_default_runtime_settings(
            State(state.clone()),
            Path("pi".to_string()),
            Json(serde_json::json!({
                "defaultModel": "vendorA/model-a",
                "defaultThinkingLevel": "xhigh",
                "subagentModel": "vendorA/model-a",
                "subagentThinkingLevel": "xhigh"
            })),
        ))
        .unwrap();
    // PUT 响应即带 piEffective，且首选可用时无回落、无降档。
    let put_effective = &put_resp.0["piEffective"];
    assert_eq!(put_effective["preferredDefaultModel"], "vendorA/model-a");
    assert_eq!(put_effective["effectiveDefaultModel"], "vendorA/model-a");
    assert_eq!(put_effective["defaultModelFallback"], false);
    assert!(put_effective["defaultModelNotice"].is_null());
    assert_eq!(put_effective["effectiveThinkingLevel"], "xhigh");
    assert_eq!(put_effective["thinkingLevelDowngraded"], false);

    let got = |rt: &tokio::runtime::Runtime| {
        rt.block_on(get_agent_default_runtime_settings(
            State(state.clone()),
            Path("pi".to_string()),
        ))
        .unwrap()
    };
    let both = got(&rt);
    assert_eq!(both.0["piEffective"]["defaultModelFallback"], false);
    assert_eq!(
        both.0["piEffective"]["effectiveDefaultModel"],
        "vendorA/model-a"
    );
    assert_eq!(both.0["piEffective"]["thinkingLevelDowngraded"], false);

    // 卸下 vendorA：仅剩 vendorB（仅支持 low/medium/high）。
    write_auth(r#"{"vendorB":{"type":"api_key","key":"sk-b"}}"#);
    write_scoped(&["vendorB/model-b"]);
    let detached = got(&rt);
    // 首选值在存储的全局设置中原样保留。
    assert_eq!(
        detached.0["runtimeSettings"]["defaultModel"],
        "vendorA/model-a"
    );
    assert_eq!(
        detached.0["runtimeSettings"]["defaultThinkingLevel"],
        "xhigh"
    );
    let eff = &detached.0["piEffective"];
    assert_eq!(eff["preferredDefaultModel"], "vendorA/model-a");
    assert_eq!(eff["effectiveDefaultModel"], "vendorB/model-b");
    assert_eq!(eff["defaultModelFallback"], true);
    let notice = eff["defaultModelNotice"]
        .as_str()
        .expect("回落必须带黄色提示");
    assert!(notice.contains("vendorA/model-a"), "{notice}");
    assert!(notice.contains("vendorB/model-b"), "{notice}");
    assert_eq!(eff["preferredThinkingLevel"], "xhigh");
    assert_eq!(eff["effectiveThinkingLevel"], "high");
    assert_eq!(eff["thinkingLevelDowngraded"], true);
    let thinking_notice = eff["thinkingLevelNotice"]
        .as_str()
        .expect("降档必须带提示");
    assert!(thinking_notice.contains("xhigh"), "{thinking_notice}");
    assert!(thinking_notice.contains("high"), "{thinking_notice}");
    // subagent 同口径回落 + 降档。
    assert_eq!(eff["effectiveSubagentModel"], "vendorB/model-b");
    assert_eq!(eff["subagentModelFallback"], true);
    assert_eq!(eff["effectiveSubagentThinkingLevel"], "high");
    assert_eq!(eff["subagentThinkingLevelDowngraded"], true);

    // 接回 vendorA：自动恢复首选，无回落 / 无降档。
    write_auth(
        r#"{"vendorA":{"type":"api_key","key":"sk-a"},"vendorB":{"type":"api_key","key":"sk-b"}}"#,
    );
    write_scoped(&["vendorA/model-a", "vendorB/model-b"]);
    let restored = got(&rt);
    let eff = &restored.0["piEffective"];
    assert_eq!(eff["effectiveDefaultModel"], "vendorA/model-a");
    assert_eq!(eff["defaultModelFallback"], false);
    assert!(eff["defaultModelNotice"].is_null());
    assert_eq!(eff["effectiveThinkingLevel"], "xhigh");
    assert_eq!(eff["thinkingLevelDowngraded"], false);
    assert_eq!(eff["subagentModelFallback"], false);

    // 纯计算边界：候选为空时回落标记仍为 true、生效为 None；
    // 等距时取较低档（medium 在 low/high 之间等距 → low）。
    let empty = compute_pi_effective(
        &ProfileRuntimeSettings {
            default_model: Some("vendorA/model-a".to_string()),
            default_thinking_level: Some("xhigh".to_string()),
            ..Default::default()
        },
        &[],
        &AgentRuntimeCapabilities::default(),
    );
    assert!(empty.effective_default_model.is_none());
    assert!(empty.default_model_fallback);
    assert!(empty.default_model_notice.is_some());
    let tie = compute_pi_effective(
        &ProfileRuntimeSettings {
            default_model: Some("vendorA/model-a".to_string()),
            default_thinking_level: Some("medium".to_string()),
            ..Default::default()
        },
        &[RuntimeModelOption {
            id: "vendorB/model-b".to_string(),
            reasoning_levels: Some(vec![
                "low".to_string(),
                "high".to_string(),
            ]),
            ..Default::default()
        }],
        &AgentRuntimeCapabilities::default(),
    );
    assert_eq!(tie.effective_default_model.as_deref(), Some("vendorB/model-b"));
    assert_eq!(tie.effective_thinking_level.as_deref(), Some("low"));
    assert!(tie.thinking_level_downgraded);
}

/// Stage 137 S5 / I-291：OpenCode GET 只返已有缓存（附
/// `modelsUpdatedAt` / `modelsFromCache: true`），绝不调用假 `opencode`。
#[tokio::test]
async fn stage137_opencode_default_settings_returns_cache_without_calling_cli() {
    let _lock = crate::api::profiles::OPENCODE_MODELS_BIN_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    struct EnvGuard(Option<std::ffi::OsString>);
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.0 {
                Some(value) => {
                    std::env::set_var("AGENT_PANEL_OPENCODE_MODELS_BIN", value)
                }
                None => std::env::remove_var("AGENT_PANEL_OPENCODE_MODELS_BIN"),
            }
        }
    }
    let _restore = EnvGuard(std::env::var_os("AGENT_PANEL_OPENCODE_MODELS_BIN"));

    let tmp = tempdir().unwrap();
    let state = make_state(&tmp);
    let seeded = vec![
        RuntimeModelOption {
            id: "prov/cached-a".to_string(),
            ..Default::default()
        },
        RuntimeModelOption {
            id: "prov/cached-b".to_string(),
            ..Default::default()
        },
    ];
    let seeded_at =
        crate::api::profiles::save_opencode_models_cache(&state.config.data_dir, &seeded)
            .unwrap();

    // 假 opencode：被调用即写计数文件并吐假模型；GET 绝不能触发它。
    let count_file = tmp.path().join("opencode-cli-invocations.txt");
    let fake = tmp.path().join("fake-opencode-count.sh");
    fs::write(
        &fake,
        format!(
            "#!/bin/sh\necho called >> \"{}\"\nprintf 'prov/should-not-appear\\n'\n",
            count_file.display()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::env::set_var("AGENT_PANEL_OPENCODE_MODELS_BIN", &fake);

    let Json(body) = get_agent_default_runtime_settings(
        State(state),
        Path("opencode".to_string()),
    )
    .await
    .unwrap();
    assert_eq!(body["modelsFromCache"], true);
    assert_eq!(body["modelsUpdatedAt"].as_str(), Some(seeded_at.as_str()));
    let ids: Vec<&str> = body["availableModels"]
        .as_array()
        .expect("availableModels must be an array")
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert_eq!(ids, vec!["prov/cached-a", "prov/cached-b"]);
    assert!(
        !count_file.exists(),
        "GET default-runtime-settings must never invoke `opencode models`"
    );
}

// ===== T582/I-305 补丁语义矩阵测试（C620：先红后绿） =====

const PATCH_SIX_KEYS: [&str; 6] = [
    "defaultModel",
    "defaultThinkingLevel",
    "subagentModel",
    "subagentThinkingLevel",
    "autoCompactEnabled",
    "autoCompactTriggerTokens",
];

fn patch_six_of(settings: &ProfileRuntimeSettings) -> serde_json::Map<String, serde_json::Value> {
    fn s(v: &Option<String>) -> serde_json::Value {
        match v.as_deref().map(str::trim).filter(|x| !x.is_empty()) {
            Some(x) => serde_json::Value::String(x.to_string()),
            None => serde_json::Value::Null,
        }
    }
    let mut m = serde_json::Map::new();
    m.insert("defaultModel".into(), s(&settings.default_model));
    m.insert("defaultThinkingLevel".into(), s(&settings.default_thinking_level));
    m.insert("subagentModel".into(), s(&settings.subagent_model));
    m.insert("subagentThinkingLevel".into(), s(&settings.subagent_thinking_level));
    m.insert(
        "autoCompactEnabled".into(),
        match settings.auto_compact_enabled {
            Some(b) => serde_json::Value::Bool(b),
            None => serde_json::Value::Null,
        },
    );
    m.insert(
        "autoCompactTriggerTokens".into(),
        match settings.auto_compact_trigger_tokens {
            Some(n) => serde_json::Value::from(n),
            None => serde_json::Value::Null,
        },
    );
    m
}

fn patch_db_six(state: &AppState, id: &str) -> serde_json::Map<String, serde_json::Value> {
    let row = state.db.get_profile(id).unwrap().expect("profile row");
    patch_six_of(&row.summary.runtime_settings.unwrap_or_default())
}

fn patch_db_settings() -> ProfileRuntimeSettings {
    ProfileRuntimeSettings {
        default_model: Some("db-model".to_string()),
        default_thinking_level: Some("low".to_string()),
        subagent_model: Some("db-sub".to_string()),
        subagent_thinking_level: Some("medium".to_string()),
        auto_compact_enabled: Some(false),
        auto_compact_trigger_tokens: Some(120_000),
        model_thinking_levels: HashMap::from([("db-model".to_string(), "low".to_string())]),
        ..Default::default()
    }
}

// C626 #1：整份文件比较基建——TOML 转完整 JSON 树、递归求差输出叶路径。
fn patch_toml_value_to_json(value: &toml_edit::Value) -> serde_json::Value {
    match value {
        toml_edit::Value::String(s) => serde_json::Value::String(s.value().clone()),
        toml_edit::Value::Integer(i) => serde_json::Value::from(*i.value()),
        toml_edit::Value::Float(f) => serde_json::Number::from_f64(*f.value())
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        toml_edit::Value::Boolean(b) => serde_json::Value::Bool(*b.value()),
        toml_edit::Value::Datetime(dt) => serde_json::Value::String(dt.to_string()),
        toml_edit::Value::Array(arr) => {
            serde_json::Value::Array(arr.iter().map(patch_toml_value_to_json).collect())
        }
        toml_edit::Value::InlineTable(table) => serde_json::Value::Object(
            table
                .iter()
                .map(|(key, value)| (key.to_string(), patch_toml_value_to_json(value)))
                .collect(),
        ),
    }
}

fn patch_toml_table_to_json(table: &toml_edit::Table) -> serde_json::Value {
    serde_json::Value::Object(
        table
            .iter()
            .map(|(key, item)| (key.to_string(), patch_toml_item_to_json(item)))
            .collect(),
    )
}

fn patch_toml_item_to_json(item: &toml_edit::Item) -> serde_json::Value {
    match item {
        toml_edit::Item::None => serde_json::Value::Null,
        toml_edit::Item::Value(value) => patch_toml_value_to_json(value),
        toml_edit::Item::Table(table) => patch_toml_table_to_json(table),
        toml_edit::Item::ArrayOfTables(arr) => {
            serde_json::Value::Array(arr.iter().map(patch_toml_table_to_json).collect())
        }
    }
}

/// C626 #1：读取某家磁盘文件的完整树（JSON / TOML 全文解析）。
/// Antigravity 为双文件（settings.json + .codinghub-env），合成
/// `{"settings": <tree>, "envFile": <全文文本>}` 一棵树（env 文件缺失时
/// 不含 envFile 键），差异路径即落在该合成树上。
fn patch_whole_disk_value(agent: AgentKind, path: &FsPath) -> serde_json::Value {
    match agent {
        AgentKind::Claude | AgentKind::Opencode | AgentKind::Pi => {
            serde_json::from_str(&fs::read_to_string(path).unwrap())
                .unwrap_or_else(|e| panic!("{agent} 磁盘文件须为合法 JSON: {e}"))
        }
        AgentKind::Codex | AgentKind::Grok | AgentKind::Kimi => {
            let text = fs::read_to_string(path).unwrap();
            let doc = text
                .parse::<toml_edit::DocumentMut>()
                .unwrap_or_else(|e| panic!("{agent} 磁盘文件须为合法 TOML: {e}"));
            patch_toml_item_to_json(doc.as_item())
        }
        AgentKind::Antigravity => {
            let settings_path =
                path.join(".gemini").join("antigravity-cli").join("settings.json");
            let settings: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
            let mut obj = serde_json::Map::new();
            obj.insert("settings".to_string(), settings);
            let env_path =
                path.join(".gemini").join("antigravity-cli").join(".codinghub-env");
            if let Ok(content) = fs::read_to_string(&env_path) {
                obj.insert("envFile".to_string(), serde_json::Value::String(content));
            }
            serde_json::Value::Object(obj)
        }
        other => panic!("unsupported whole-disk agent {other}"),
    }
}

fn patch_emit_leaves(
    value: &serde_json::Value,
    path: &str,
    out: &mut std::collections::BTreeSet<String>,
) {
    match value {
        serde_json::Value::Object(map) => {
            if map.is_empty() {
                out.insert(path.to_string());
            } else {
                for (key, item) in map {
                    let child = if path.is_empty() {
                        key.clone()
                    } else {
                        format!("{path}.{key}")
                    };
                    patch_emit_leaves(item, &child, out);
                }
            }
        }
        serde_json::Value::Array(items) => {
            if items.is_empty() {
                out.insert(path.to_string());
            } else {
                for (idx, item) in items.iter().enumerate() {
                    patch_emit_leaves(item, &format!("{path}[{idx}]"), out);
                }
            }
        }
        _ => {
            out.insert(path.to_string());
        }
    }
}

fn patch_diff_rec(
    before: &serde_json::Value,
    after: &serde_json::Value,
    path: &str,
    out: &mut std::collections::BTreeSet<String>,
) {
    if before == after {
        return;
    }
    match (before, after) {
        (serde_json::Value::Object(b), serde_json::Value::Object(a)) => {
            let mut keys: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
            keys.extend(b.keys().map(String::as_str));
            keys.extend(a.keys().map(String::as_str));
            for key in keys {
                let child = if path.is_empty() {
                    key.to_string()
                } else {
                    format!("{path}.{key}")
                };
                match (b.get(key), a.get(key)) {
                    (Some(bv), Some(av)) => patch_diff_rec(bv, av, &child, out),
                    (Some(bv), None) => patch_emit_leaves(bv, &child, out),
                    (None, Some(av)) => patch_emit_leaves(av, &child, out),
                    (None, None) => {}
                }
            }
        }
        (serde_json::Value::Array(b), serde_json::Value::Array(a)) => {
            let len = b.len().max(a.len());
            for idx in 0..len {
                let child = format!("{path}[{idx}]");
                match (b.get(idx), a.get(idx)) {
                    (Some(bv), Some(av)) => patch_diff_rec(bv, av, &child, out),
                    (Some(bv), None) => patch_emit_leaves(bv, &child, out),
                    (None, Some(av)) => patch_emit_leaves(av, &child, out),
                    (None, None) => {}
                }
            }
        }
        _ => {
            out.insert(path.to_string());
        }
    }
}

/// C626 #1：前后整份树的递归差异叶路径集合（新增/删除/值变化）。
fn patch_diff_paths(
    before: &serde_json::Value,
    after: &serde_json::Value,
) -> std::collections::BTreeSet<String> {
    let mut out = std::collections::BTreeSet::new();
    patch_diff_rec(before, after, "", &mut out);
    out
}

fn patch_path_allowed(diff_path: &str, allowed: &[String]) -> bool {
    allowed.iter().any(|a| {
        diff_path == a
            || diff_path.starts_with(&format!("{a}."))
            || diff_path.starts_with(&format!("{a}["))
    })
}

/// C626 #1：断言整份文件差异路径全部落在允许清单内，返回全部差异路径。
fn patch_assert_diff_within(
    before: &serde_json::Value,
    after: &serde_json::Value,
    allowed: &[String],
    ctx: &str,
) -> std::collections::BTreeSet<String> {
    let diffs = patch_diff_paths(before, after);
    let outside: Vec<&String> = diffs
        .iter()
        .filter(|d| !patch_path_allowed(d, allowed))
        .collect();
    assert!(
        outside.is_empty(),
        "{ctx}: 清单外差异路径 {outside:?}（允许清单 {allowed:?}，全部差异 {diffs:?}）"
    );
    diffs
}

/// 按点分路径在完整树中取值（键本身不含点：模型键含 `/`、连字符）。
fn patch_value_at_path<'a>(
    root: &'a serde_json::Value,
    path: &str,
) -> Option<&'a serde_json::Value> {
    let mut cur = root;
    for segment in path.split('.') {
        cur = cur.get(segment)?;
    }
    Some(cur)
}

fn patch_at(root: &serde_json::Value, path: &str) -> Option<serde_json::Value> {
    patch_value_at_path(root, path).cloned()
}

fn patch_assert_at_eq(
    root: &serde_json::Value,
    path: &str,
    expected: serde_json::Value,
    ctx: &str,
) {
    assert_eq!(
        patch_at(root, path),
        Some(expected),
        "{ctx}: 磁盘键 {path} 须为提交值"
    );
}

fn patch_assert_cleared(root: &serde_json::Value, path: &str, ctx: &str) {
    let actual = patch_at(root, path);
    assert!(
        actual.is_none() || actual == Some(serde_json::Value::Null),
        "{ctx}: 磁盘键 {path} null 时须已清除，实际 {actual:?}"
    );
}

/// C626 #1：允许清单按 agent × 字段 × 设值/null 给出。容器键（如整表
/// 移除的 secondary_model 子叶）由前缀匹配放行其叶路径；null 与设值
/// 伴随写不同（如 Claude 只改模型时 null 不写新模型思考键、Kimi 清空
/// 全局思考不碰 models.<model>.default_effort）时清单随之收窄。
/// 不支持字段清单为空 → 调用方断言整份文件零差异（C626 #2）。
fn patch_allowed_disk_keys(agent: AgentKind, field: &str, set_mode: bool) -> Vec<String> {
    let owned = |keys: &[&str]| keys.iter().map(|k| k.to_string()).collect::<Vec<String>>();
    match (agent, field) {
        (AgentKind::Claude, "defaultModel") => {
            if set_mode {
                owned(&["model", "modelSettings.new-model.effortLevel"])
            } else {
                owned(&["model"])
            }
        }
        (AgentKind::Claude, "defaultThinkingLevel") => owned(&[
            "effortLevel",
            "modelSettings.disk-model.effortLevel",
            "env.CLAUDE_CODE_EFFORT_LEVEL",
        ]),
        (AgentKind::Claude, "subagentModel") => owned(&[
            "env.CLAUDE_CODE_SUBAGENT_MODEL",
            "env.CLAUDE_CODE_SUBAGENT_MODEL_FORCE",
        ]),
        (AgentKind::Claude, "subagentThinkingLevel") => {
            owned(&["env.CLAUDE_CODE_SUBAGENT_EFFORT"])
        }
        (AgentKind::Claude, "autoCompactEnabled") => {
            owned(&["autoCompactEnabled", "env.DISABLE_AUTO_COMPACT"])
        }
        (AgentKind::Claude, "autoCompactTriggerTokens") => owned(&["autoCompactWindow"]),
        (AgentKind::Codex, "defaultModel") => owned(&["model"]),
        (AgentKind::Codex, "defaultThinkingLevel") => owned(&["model_reasoning_effort"]),
        (AgentKind::Codex, "subagentModel") => owned(&["agents.default_subagent_model"]),
        (AgentKind::Codex, "subagentThinkingLevel") => {
            owned(&["agents.default_subagent_reasoning_effort"])
        }
        (AgentKind::Codex, "autoCompactTriggerTokens") => {
            owned(&["model_auto_compact_token_limit"])
        }
        (AgentKind::Antigravity, "defaultModel") => owned(&["settings.model"]),
        (AgentKind::Antigravity, "defaultThinkingLevel") => owned(&["settings.model"]),
        (AgentKind::Antigravity, "autoCompactTriggerTokens") => owned(&["envFile"]),
        (AgentKind::Grok, "subagentModel") => owned(&["subagents.models.explore"]),
        (AgentKind::Kimi, "defaultModel") => owned(&["default_model"]),
        (AgentKind::Kimi, "defaultThinkingLevel") => {
            if set_mode {
                owned(&["thinking.effort", "models.disk-model.default_effort"])
            } else {
                owned(&["thinking.effort"])
            }
        }
        // 清空子代理模型时既有语义整表移除（default_effort 为其从属槽位，
        // 半表无 default_model 会触发 Kimi CONFIG_INVALID）。
        (AgentKind::Kimi, "subagentModel") => {
            if set_mode {
                owned(&["secondary_model.default_model"])
            } else {
                owned(&[
                    "secondary_model.default_model",
                    "secondary_model.default_effort",
                ])
            }
        }
        (AgentKind::Kimi, "subagentThinkingLevel") => {
            owned(&["secondary_model.default_effort"])
        }
        (AgentKind::Opencode, "defaultModel") => owned(&["model"]),
        (AgentKind::Opencode, "subagentModel") => {
            owned(&["agent.explore.model", "agent.general.model"])
        }
        (AgentKind::Opencode, "subagentThinkingLevel") => {
            owned(&["agent.explore.variant", "agent.general.variant"])
        }
        (AgentKind::Opencode, "autoCompactEnabled") => owned(&["compaction.auto"]),
        // 阈值现行写法为 compaction.buffer；compaction.reserved 为旧
        // 写法、提交触发字段时被清理，一并纳入本字段允许段并断言缺席。
        (AgentKind::Opencode, "autoCompactTriggerTokens") => {
            owned(&["compaction.buffer", "compaction.reserved"])
        }
        _ => vec![],
    }
}

/// C626 #2：允许清单内的键必须断言结果——设值时磁盘对应键（各家格式）
/// 等于提交值，null 时已清除。不支持字段由调用方走零差异断言。
fn patch_assert_disk_result(
    agent: AgentKind,
    field: &str,
    set_mode: bool,
    after: &serde_json::Value,
) {
    let ctx = format!("{agent} {field} set={set_mode}");
    let eq = |path: &str, expected: serde_json::Value| {
        patch_assert_at_eq(after, path, expected, &ctx)
    };
    let cleared = |path: &str| patch_assert_cleared(after, path, &ctx);
    match (agent, field) {
        (AgentKind::Claude, "defaultModel") => {
            if set_mode {
                eq("model", serde_json::json!("new-model"));
                // 只改模型：磁盘现值思考等级（xhigh）沿用到新模型逐模型键。
                eq(
                    "modelSettings.new-model.effortLevel",
                    serde_json::json!("xhigh"),
                );
            } else {
                cleared("model");
            }
        }
        (AgentKind::Claude, "defaultThinkingLevel") => {
            if set_mode {
                eq(
                    "modelSettings.disk-model.effortLevel",
                    serde_json::json!("high"),
                );
            } else {
                cleared("modelSettings.disk-model.effortLevel");
            }
            cleared("env.CLAUDE_CODE_EFFORT_LEVEL");
            cleared("effortLevel");
        }
        (AgentKind::Claude, "subagentModel") => {
            if set_mode {
                eq("env.CLAUDE_CODE_SUBAGENT_MODEL", serde_json::json!("new-sub"));
                eq(
                    "env.CLAUDE_CODE_SUBAGENT_MODEL_FORCE",
                    serde_json::json!("1"),
                );
            } else {
                cleared("env.CLAUDE_CODE_SUBAGENT_MODEL");
                cleared("env.CLAUDE_CODE_SUBAGENT_MODEL_FORCE");
            }
        }
        (AgentKind::Claude, "subagentThinkingLevel") => {
            if set_mode {
                eq("env.CLAUDE_CODE_SUBAGENT_EFFORT", serde_json::json!("low"));
            } else {
                cleared("env.CLAUDE_CODE_SUBAGENT_EFFORT");
            }
        }
        (AgentKind::Claude, "autoCompactEnabled") => {
            if set_mode {
                eq("autoCompactEnabled", serde_json::json!(true));
            } else {
                cleared("autoCompactEnabled");
            }
            cleared("env.DISABLE_AUTO_COMPACT");
        }
        (AgentKind::Claude, "autoCompactTriggerTokens") => {
            if set_mode {
                eq("autoCompactWindow", serde_json::json!(200_000));
            } else {
                cleared("autoCompactWindow");
            }
        }
        (AgentKind::Codex, "defaultModel") => {
            if set_mode {
                eq("model", serde_json::json!("new-model"));
            } else {
                cleared("model");
            }
        }
        (AgentKind::Codex, "defaultThinkingLevel") => {
            if set_mode {
                eq("model_reasoning_effort", serde_json::json!("high"));
            } else {
                cleared("model_reasoning_effort");
            }
        }
        (AgentKind::Codex, "subagentModel") => {
            if set_mode {
                eq("agents.default_subagent_model", serde_json::json!("new-sub"));
            } else {
                cleared("agents.default_subagent_model");
            }
        }
        (AgentKind::Codex, "subagentThinkingLevel") => {
            if set_mode {
                eq(
                    "agents.default_subagent_reasoning_effort",
                    serde_json::json!("low"),
                );
            } else {
                cleared("agents.default_subagent_reasoning_effort");
            }
        }
        (AgentKind::Codex, "autoCompactTriggerTokens") => {
            if set_mode {
                eq(
                    "model_auto_compact_token_limit",
                    serde_json::json!(200_000),
                );
            } else {
                cleared("model_auto_compact_token_limit");
            }
        }
        (AgentKind::Antigravity, "defaultModel") => {
            if set_mode {
                // 展示名合成：新基座 + 磁盘现值档位 xhigh 沿用。
                eq(
                    "settings.model",
                    serde_json::json!("Gemini 4 Carbon (XHigh)"),
                );
            } else {
                cleared("settings.model");
            }
        }
        (AgentKind::Antigravity, "defaultThinkingLevel") => {
            if set_mode {
                eq(
                    "settings.model",
                    serde_json::json!("Gemini 4 Neon (High)"),
                );
            } else {
                // 档位清空后只剩基座展示名。
                eq("settings.model", serde_json::json!("Gemini 4 Neon"));
            }
        }
        (AgentKind::Antigravity, "autoCompactTriggerTokens") => {
            if set_mode {
                eq(
                    "envFile",
                    serde_json::json!("AGY_CLI_AUTO_COMPACT_OVERRIDE=200000\n"),
                );
            } else {
                cleared("envFile");
            }
        }
        (AgentKind::Grok, "subagentModel") => {
            if set_mode {
                eq("subagents.models.explore", serde_json::json!("new-sub"));
            } else {
                cleared("subagents.models.explore");
            }
        }
        (AgentKind::Kimi, "defaultModel") => {
            if set_mode {
                eq("default_model", serde_json::json!("new-model"));
            } else {
                cleared("default_model");
            }
        }
        (AgentKind::Kimi, "defaultThinkingLevel") => {
            if set_mode {
                eq("thinking.effort", serde_json::json!("high"));
                eq("thinking.enabled", serde_json::json!(true));
                eq("models.disk-model.default_effort", serde_json::json!("high"));
            } else {
                cleared("thinking.effort");
                eq("thinking.enabled", serde_json::json!(true));
            }
        }
        (AgentKind::Kimi, "subagentModel") => {
            if set_mode {
                eq("secondary_model.default_model", serde_json::json!("new-sub"));
                // 未提交思考等级：磁盘既有 default_effort 保留。
                eq("secondary_model.default_effort", serde_json::json!("medium"));
            } else {
                cleared("secondary_model");
            }
        }
        (AgentKind::Kimi, "subagentThinkingLevel") => {
            if set_mode {
                eq("secondary_model.default_effort", serde_json::json!("low"));
            } else {
                cleared("secondary_model.default_effort");
            }
            eq("secondary_model.default_model", serde_json::json!("disk-sub"));
        }
        (AgentKind::Opencode, "defaultModel") => {
            if set_mode {
                eq("model", serde_json::json!("prov/new-model"));
            } else {
                cleared("model");
            }
        }
        (AgentKind::Opencode, "subagentModel") => {
            if set_mode {
                eq("agent.explore.model", serde_json::json!("prov/new-sub"));
                eq("agent.general.model", serde_json::json!("prov/new-sub"));
            } else {
                cleared("agent.explore.model");
                cleared("agent.general.model");
            }
        }
        (AgentKind::Opencode, "subagentThinkingLevel") => {
            if set_mode {
                eq("agent.explore.variant", serde_json::json!("low"));
                eq("agent.general.variant", serde_json::json!("low"));
            } else {
                cleared("agent.explore.variant");
                cleared("agent.general.variant");
            }
        }
        (AgentKind::Opencode, "autoCompactEnabled") => {
            if set_mode {
                eq("compaction.auto", serde_json::json!(true));
            } else {
                cleared("compaction.auto");
            }
        }
        (AgentKind::Opencode, "autoCompactTriggerTokens") => {
            if set_mode {
                eq("compaction.buffer", serde_json::json!(200_000));
            } else {
                cleared("compaction.buffer");
            }
            cleared("compaction.reserved");
        }
        _ => {}
    }
}

fn patch_db_supported(agent: AgentKind, field: &str) -> bool {
    match agent {
        AgentKind::Claude => true,
        AgentKind::Codex => field != "autoCompactEnabled",
        AgentKind::Antigravity => matches!(
            field,
            "defaultModel" | "defaultThinkingLevel" | "subagentModel" | "autoCompactTriggerTokens"
        ),
        AgentKind::Grok => field == "subagentModel",
        AgentKind::Kimi => matches!(field, "defaultModel" | "defaultThinkingLevel" | "subagentModel" | "subagentThinkingLevel"),
        AgentKind::Opencode => field != "defaultThinkingLevel",
        _ => false,
    }
}

fn patch_set_value(agent: AgentKind, field: &str) -> serde_json::Value {
    match field {
        "defaultModel" => {
            if agent == AgentKind::Antigravity {
                serde_json::json!("gemini-4-carbon")
            } else if agent == AgentKind::Opencode {
                serde_json::json!("prov/new-model")
            } else {
                serde_json::json!("new-model")
            }
        }
        "defaultThinkingLevel" => serde_json::json!("high"),
        "subagentModel" => {
            if agent == AgentKind::Opencode {
                serde_json::json!("prov/new-sub")
            } else if agent == AgentKind::Antigravity {
                serde_json::json!("Gemini 4 Hydrogen")
            } else {
                serde_json::json!("new-sub")
            }
        }
        "subagentThinkingLevel" => serde_json::json!("low"),
        "autoCompactEnabled" => serde_json::json!(true),
        _ => serde_json::json!(200_000),
    }
}

struct PatchMatrixFixture {
    _tmp: tempfile::TempDir,
    state: AppState,
    profile_id: String,
    disk_path: PathBuf,
}

fn patch_matrix_fixture(agent: AgentKind) -> PatchMatrixFixture {
    let tmp = tempdir().unwrap();
    let state = make_state(&tmp);
    let db = patch_db_settings();
    let (profile_id, disk_path) = match agent {
        AgentKind::Claude => {
            let dir = state.config.user_home.join(".claude");
            fs::create_dir_all(&dir).unwrap();
            let path = dir.join("settings.json");
            // C626 #3：起始文件补真实字段——顶层旧 effortLevel、
            // permissions、hooks、statusLine 与未知键 customKeep；
            // 逐模型 xhigh 优先于顶层旧键构成磁盘现值思考等级。
            fs::write(&path, r#"{"theme":"dark","model":"disk-model","effortLevel":"medium","permissions":{"allow":["Bash(git status)"],"defaultMode":"acceptEdits"},"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"echo keep"}]}]},"statusLine":{"type":"command","command":"echo status"},"env":{"CLAUDE_CODE_SUBAGENT_MODEL":"disk-sub","CLAUDE_CODE_SUBAGENT_EFFORT":"medium","customKeepEnv":"keep-env"},"modelSettings":{"disk-model":{"effortLevel":"xhigh"},"other-model":{"effortLevel":"medium","customKeep":"keep-other"}},"autoCompactEnabled":false,"autoCompactWindow":150000,"customKeep":123}"#).unwrap();
            insert_card(&state, make_summary("m-host", agent, AuthKind::OAuth, Some("db-model".into())), &zero_copy_payload(crate::account_dirs::HOST_DEFAULT_DIR_SENTINEL), Some(db));
            ("m-host".to_string(), path)
        }
        AgentKind::Codex => {
            let dir = state.config.user_home.join(".codex");
            fs::create_dir_all(&dir).unwrap();
            let mk = |slug: &str| format!(r#"{{"slug":"{slug}","display_name":"{slug}","context_window":400000,"supported_reasoning_levels":[{{"effort":"low"}},{{"effort":"medium"}},{{"effort":"high"}},{{"effort":"xhigh"}}]}}"#);
            let cache = ["disk-model", "db-model", "new-model", "disk-sub", "db-sub", "new-sub"].iter().map(|s| mk(s)).collect::<Vec<_>>().join(",");
            fs::write(dir.join("models_cache.json"), format!(r#"{{"models":[{cache}]}}"#)).unwrap();
            let path = dir.join("config.toml");
            fs::write(&path, "model = \"disk-model\"\nmodel_reasoning_effort = \"xhigh\"\nmodel_auto_compact_token_limit = 150000\nunknown_top = \"sentinel\"\n\n[agents]\ndefault_subagent_model = \"disk-sub\"\ndefault_subagent_reasoning_effort = \"medium\"\n\n[custom]\nkeep = \"sentinel\"\n").unwrap();
            insert_card(&state, make_summary("m-host", agent, AuthKind::OAuth, Some("db-model".into())), &zero_copy_payload(crate::account_dirs::HOST_DEFAULT_DIR_SENTINEL), Some(db));
            ("m-host".to_string(), path)
        }
        AgentKind::Antigravity => {
            let home = tmp.path().join("agy-home");
            let app = home.join(".gemini").join("antigravity-cli");
            fs::create_dir_all(&app).unwrap();
            fs::write(app.join("settings.json"), r#"{"model":"Gemini 4 Neon (XHigh)","customKeep":123}"#).unwrap();
            fs::write(app.join(".codinghub-env"), "AGY_CLI_AUTO_COMPACT_OVERRIDE=150000\n").unwrap();
            let mut payload = SecretPayload::default();
            payload.extra_env.insert(crate::providers::antigravity::AGY_ACCOUNT_HOME_ENV.to_string(), home.to_str().unwrap().to_string());
            insert_card(&state, make_summary("m-agy", agent, AuthKind::OAuth, Some("db-model".into())), &payload, Some(db));
            ("m-agy".to_string(), home)
        }
        AgentKind::Grok => {
            let dir = state.config.user_home.join(".grok");
            fs::create_dir_all(&dir).unwrap();
            let path = dir.join("config.toml");
            fs::write(&path, "[subagents.models]\nexplore = \"disk-sub\"\n\n[custom]\nkeep = \"sentinel\"\n").unwrap();
            insert_card(&state, make_summary("m-host", agent, AuthKind::OAuth, Some("db-model".into())), &zero_copy_payload(crate::account_dirs::HOST_DEFAULT_DIR_SENTINEL), Some(db));
            ("m-host".to_string(), path)
        }
        AgentKind::Kimi => {
            let dir = state.config.user_home.join(".kimi-code");
            fs::create_dir_all(&dir).unwrap();
            let path = dir.join("config.toml");
            fs::write(&path, "default_model = \"disk-model\"\n\n[thinking]\nenabled = true\neffort = \"xhigh\"\n\n[models.\"disk-model\"]\ndefault_effort = \"medium\"\n\n[secondary_model]\ndefault_model = \"disk-sub\"\ndefault_effort = \"medium\"\n\n[providers.sentinel]\nkeep = \"sentinel\"\n").unwrap();
            insert_card(&state, make_summary("m-host", agent, AuthKind::OAuth, Some("db-model".into())), &zero_copy_payload(crate::account_dirs::HOST_DEFAULT_DIR_SENTINEL), Some(db));
            ("m-host".to_string(), path)
        }
        AgentKind::Opencode => {
            let dir = state.config.user_home.join(".config").join("opencode");
            fs::create_dir_all(&dir).unwrap();
            let path = dir.join("opencode.json");
            fs::write(&path, r#"{"model":"prov/disk-model","agent":{"explore":{"model":"prov/disk-sub","variant":"medium","customKeep":"x"},"general":{"model":"prov/disk-sub","variant":"medium"}},"compaction":{"auto":false,"buffer":150000},"customKeep":123,"provider":{"prov":{"options":{"apiKey":"sk-secret"}}}}"#).unwrap();
            let mut summary = make_summary("m-oc", agent, AuthKind::ApiKey, Some("db-model".into()));
            summary.is_active_default = true;
            summary.base_url = Some("https://example.com/v1".to_string());
            let mut payload = SecretPayload::default();
            payload.api_key = Some("sk-live".to_string());
            insert_card(&state, summary, &payload, Some(db));
            ("m-oc".to_string(), path)
        }
        _ => panic!("unsupported matrix agent {agent}"),
    };
    PatchMatrixFixture { _tmp: tmp, state, profile_id, disk_path }
}

/// T582 核心矩阵（C626 #1/#2 补强）：每家 × 每字段 ×（设值/null）。起始
/// 库值与磁盘值各异且磁盘含未知键；前后整份文件递归求差，差异路径必须
/// 全部落在允许清单内，清单内的键再按各家格式断言结果（设值=提交值、
/// null=已清除），该家不支持的字段断言整份文件零差异。
#[test]
fn patch_matrix_preserves_unsubmitted_fields_db_and_disk() {
    let agents = [
        AgentKind::Claude,
        AgentKind::Codex,
        AgentKind::Antigravity,
        AgentKind::Grok,
        AgentKind::Kimi,
        AgentKind::Opencode,
    ];
    for agent in agents {
        for field in PATCH_SIX_KEYS {
            for set_mode in [true, false] {
                let fx = patch_matrix_fixture(agent);
                let rt = tokio::runtime::Runtime::new().unwrap();
                let db_before = patch_db_six(&fx.state, &fx.profile_id);
                let disk_before = patch_whole_disk_value(agent, &fx.disk_path);
                let submitted = if set_mode {
                    patch_set_value(agent, field)
                } else {
                    serde_json::Value::Null
                };
                let body = serde_json::json!({ field: submitted.clone() });
                let resp = rt.block_on(put_agent_default_runtime_settings(
                    State(fx.state.clone()),
                    Path(agent.as_str().to_string()),
                    Json(body),
                ));
                let resp = resp.unwrap_or_else(|e| {
                    panic!("{agent} {field} set={set_mode} PUT 失败: {} ({})", e.message, e.status)
                });
                assert_eq!(resp.0["agent"], agent.as_str(), "{agent} {field}");

                let db_after = patch_db_six(&fx.state, &fx.profile_id);
                for key in PATCH_SIX_KEYS {
                    if key == field && patch_db_supported(agent, field) {
                        if set_mode {
                            assert_eq!(db_after[key], submitted, "{agent} DB {key} set");
                        } else {
                            assert!(db_after[key].is_null(), "{agent} DB {key} null 应清除: {}", db_after[key]);
                        }
                    } else {
                        assert_eq!(db_after[key], db_before[key], "{agent} DB {key} 未提交字段须保留");
                    }
                }
                let row = fx.state.db.get_profile(&fx.profile_id).unwrap().unwrap();
                let mtl = row.summary.runtime_settings.map(|s| s.model_thinking_levels).unwrap_or_default();
                assert_eq!(mtl.get("db-model").map(|s| s.as_str()), Some("low"), "{agent} modelThinkingLevels 须保留");

                let disk_after = patch_whole_disk_value(agent, &fx.disk_path);
                let diff_ctx = format!("{agent} {field} set={set_mode}");
                if patch_db_supported(agent, field) {
                    let allowed = patch_allowed_disk_keys(agent, field, set_mode);
                    patch_assert_diff_within(&disk_before, &disk_after, &allowed, &diff_ctx);
                    patch_assert_disk_result(agent, field, set_mode, &disk_after);
                } else {
                    // C626 #2：该家不支持的字段整份文件零差异。
                    let diffs = patch_diff_paths(&disk_before, &disk_after);
                    assert!(
                        diffs.is_empty(),
                        "{diff_ctx}: 不支持字段须整份文件零差异，实际差异 {diffs:?}"
                    );
                }
            }
        }
    }
}

/// C626 #3 专项一：磁盘当前为 max（env.CLAUDE_CODE_EFFORT_LEVEL="max"
/// 通道）改成 high —— env 键清除、逐模型键写入 high，其余真实字段
/// （顶层旧 effortLevel 除外——思考段提交时按既有语义清理）零变动。
#[test]
fn patch_claude_disk_max_to_high_clears_env_and_preserves_real_fields() {
    let fx = patch_matrix_fixture(AgentKind::Claude);
    fs::write(
        &fx.disk_path,
        r#"{"theme":"dark","model":"disk-model","effortLevel":"medium","permissions":{"allow":["Bash(git status)"],"defaultMode":"acceptEdits"},"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"echo keep"}]}]},"statusLine":{"type":"command","command":"echo status"},"env":{"CLAUDE_CODE_EFFORT_LEVEL":"max","CLAUDE_CODE_SUBAGENT_MODEL":"disk-sub","customKeepEnv":"keep-env"},"modelSettings":{"disk-model":{"customKeep":"keep-dm"},"other-model":{"effortLevel":"medium","customKeep":"keep-other"}},"autoCompactEnabled":false,"autoCompactWindow":150000,"customKeep":123}"#,
    )
    .unwrap();
    let before = patch_whole_disk_value(AgentKind::Claude, &fx.disk_path);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _ = rt.block_on(put_agent_default_runtime_settings(
        State(fx.state.clone()),
        Path("claude".to_string()),
        Json(serde_json::json!({"defaultThinkingLevel": "high"})),
    ))
    .unwrap();
    let after = patch_whole_disk_value(AgentKind::Claude, &fx.disk_path);
    patch_assert_diff_within(
        &before,
        &after,
        &[
            "effortLevel".to_string(),
            "env.CLAUDE_CODE_EFFORT_LEVEL".to_string(),
            "modelSettings.disk-model.effortLevel".to_string(),
        ],
        "claude max->high",
    );
    patch_assert_cleared(&after, "env.CLAUDE_CODE_EFFORT_LEVEL", "claude max->high");
    patch_assert_at_eq(
        &after,
        "modelSettings.disk-model.effortLevel",
        serde_json::json!("high"),
        "claude max->high",
    );
    // 逐模型条目内的未知键与真实字段逐字保留。
    patch_assert_at_eq(
        &after,
        "modelSettings.disk-model.customKeep",
        serde_json::json!("keep-dm"),
        "claude max->high",
    );
    for real_field in ["permissions", "hooks", "statusLine", "theme", "customKeep"] {
        assert_eq!(
            patch_at(&after, real_field),
            patch_at(&before, real_field),
            "claude max->high: 真实字段 {real_field} 须零变动"
        );
    }
    assert_eq!(
        patch_db_six(&fx.state, &fx.profile_id)["defaultThinkingLevel"],
        "high"
    );
}

/// C626 #3 专项二：只改模型（defaultModel）——model 更新、磁盘现值
/// 思考等级沿用到新模型逐模型键，其余字段零变动（顶层旧 effortLevel
/// 与旧模型逐模型键均原样保留）。
#[test]
fn patch_claude_only_model_carries_disk_thinking_to_new_model() {
    let fx = patch_matrix_fixture(AgentKind::Claude);
    let before = patch_whole_disk_value(AgentKind::Claude, &fx.disk_path);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _ = rt.block_on(put_agent_default_runtime_settings(
        State(fx.state.clone()),
        Path("claude".to_string()),
        Json(serde_json::json!({"defaultModel": "new-model"})),
    ))
    .unwrap();
    let after = patch_whole_disk_value(AgentKind::Claude, &fx.disk_path);
    patch_assert_diff_within(
        &before,
        &after,
        &[
            "model".to_string(),
            "modelSettings.new-model.effortLevel".to_string(),
        ],
        "claude only-model",
    );
    patch_assert_at_eq(
        &after,
        "model",
        serde_json::json!("new-model"),
        "claude only-model",
    );
    // 磁盘现值等级为 disk-model 的 xhigh（优先于顶层旧键 medium 与库值 low）。
    patch_assert_at_eq(
        &after,
        "modelSettings.new-model.effortLevel",
        serde_json::json!("xhigh"),
        "claude only-model",
    );
    patch_assert_at_eq(
        &after,
        "modelSettings.disk-model.effortLevel",
        serde_json::json!("xhigh"),
        "claude only-model 旧模型逐模型键保留",
    );
    patch_assert_at_eq(
        &after,
        "effortLevel",
        serde_json::json!("medium"),
        "claude only-model 顶层旧键保留",
    );
    for real_field in ["permissions", "hooks", "statusLine"] {
        assert_eq!(
            patch_at(&after, real_field),
            patch_at(&before, real_field),
            "claude only-model: 真实字段 {real_field} 须零变动"
        );
    }
    let db = patch_db_six(&fx.state, &fx.profile_id);
    assert_eq!(db["defaultModel"], "new-model");
    assert_eq!(db["defaultThinkingLevel"], "low", "库内未提交思考等级保留");
}

#[test]
fn patch_empty_object_zero_write_zero_backup() {
    let tmp = tempdir().unwrap();
    let state = make_state(&tmp);
    let fx = claude_fixture(&state, &tmp);
    let mtime = |p: &FsPath| fs::metadata(p).unwrap().modified().unwrap();
    let host_mtime = mtime(&fx.host_settings);
    let iso_mtime = mtime(&fx.isolated_settings);
    let host_bytes = fs::read(&fx.host_settings).unwrap();
    let backup_exists_before = state.config.data_dir.join("backups").exists();
    std::thread::sleep(std::time::Duration::from_millis(30));
    let rt = tokio::runtime::Runtime::new().unwrap();
    let resp = rt
        .block_on(put_agent_default_runtime_settings(
            State(state.clone()),
            Path("claude".to_string()),
            Json(serde_json::json!({})),
        ))
        .unwrap();
    assert_eq!(resp.0["agent"], "claude");
    assert_eq!(mtime(&fx.host_settings), host_mtime, "空对象不得重写宿主文件");
    assert_eq!(mtime(&fx.isolated_settings), iso_mtime, "空对象不得重写副号文件");
    assert_eq!(fs::read(&fx.host_settings).unwrap(), host_bytes);
    assert_eq!(state.config.data_dir.join("backups").exists(), backup_exists_before, "空对象不得产生备份");
    assert!(!defaults_file_path(&state.config.data_dir).exists(), "空对象不得写默认值文件");
}

#[test]
fn patch_unknown_key_400_names_key() {
    let tmp = tempdir().unwrap();
    let state = make_state(&tmp);
    let _fx = claude_fixture(&state, &tmp);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let err = rt
        .block_on(put_agent_default_runtime_settings(
            State(state.clone()),
            Path("claude".to_string()),
            Json(serde_json::json!({"bogusKey": 123})),
        ))
        .unwrap_err();
    assert_eq!(err.status, StatusCode::BAD_REQUEST);
    assert!(err.message.contains("bogusKey"), "错误须写明键名: {}", err.message);
    let err = rt
        .block_on(put_agent_default_runtime_settings(
            State(state.clone()),
            Path("pi".to_string()),
            Json(serde_json::json!({"bogusKey": 123})),
        ))
        .unwrap_err();
    assert_eq!(err.status, StatusCode::BAD_REQUEST);
    assert!(err.message.contains("bogusKey"), "{}", err.message);
}

#[test]
fn patch_multi_account_independent_retention() {
    let tmp = tempdir().unwrap();
    let state = make_state(&tmp);
    let fx = claude_fixture(&state, &tmp);
    let iso_settings = ProfileRuntimeSettings {
        default_model: Some("iso-db-model".to_string()),
        default_thinking_level: Some("medium".to_string()),
        subagent_model: Some("iso-sub".to_string()),
        subagent_thinking_level: Some("high".to_string()),
        auto_compact_enabled: Some(false),
        auto_compact_trigger_tokens: Some(130_000),
        ..Default::default()
    };
    state.db.update_runtime_settings(&fx.isolated_id, Some(&iso_settings), &fx.isolated_bytes).unwrap();
    fs::write(&fx.isolated_settings, r#"{"theme":"light","model":"iso-disk-model","env":{"CLAUDE_CODE_SUBAGENT_MODEL":"iso-disk-sub","CLAUDE_CODE_SUBAGENT_EFFORT":"low"},"autoCompactEnabled":true,"autoCompactWindow":170000,"customKeep":"iso-keep"}"#).unwrap();

    let rt = tokio::runtime::Runtime::new().unwrap();
    let _ = rt.block_on(put_agent_default_runtime_settings(
        State(state.clone()),
        Path("claude".to_string()),
        Json(serde_json::json!({"defaultThinkingLevel": "high"})),
    ))
    .unwrap();

    let host_db = patch_db_six(&state, &fx.host_id);
    let iso_db = patch_db_six(&state, &fx.isolated_id);
    // I-591: PUT 同步更新官方鉴权隔离副本的已提交字段，未提交字段各自保留。
    assert_eq!(host_db["defaultThinkingLevel"], "high");
    assert_eq!(iso_db["defaultThinkingLevel"], "high");
    assert_eq!(host_db["defaultModel"], "old-model");
    assert_eq!(iso_db["defaultModel"], "iso-db-model", "未提交的隔离副本模型须保留");
    assert_eq!(iso_db["subagentModel"], "iso-sub");
    assert_eq!(iso_db["autoCompactTriggerTokens"], 130_000);

    let host_disk: serde_json::Value = serde_json::from_str(&fs::read_to_string(&fx.host_settings).unwrap()).unwrap();
    let iso_disk: serde_json::Value = serde_json::from_str(&fs::read_to_string(&fx.isolated_settings).unwrap()).unwrap();
    assert_eq!(host_disk["modelSettings"]["old-model"]["effortLevel"], "high");
    assert_eq!(iso_disk["modelSettings"]["iso-disk-model"]["effortLevel"], "high");
    assert_eq!(iso_disk["model"], "iso-disk-model", "未提交的磁盘模型须保留");
    assert_eq!(iso_disk["env"]["CLAUDE_CODE_SUBAGENT_MODEL"], "iso-disk-sub");
    assert_eq!(iso_disk["autoCompactWindow"], 170_000);
}

#[test]
fn patch_failure_rolls_back_db_disk_and_defaults() {
    // 中途失败整体回滚：经补丁核心钩子在第二卡写入前注入失败，断言
    // 已写卡的磁盘逐字还原、两卡库回滚、默认值文件不落脏值。
    let tmp = tempdir().unwrap();
    let state = make_state(&tmp);
    let fx = claude_fixture(&state, &tmp);
    // Stage 166 (M4-1): 仅下发宿主原生卡，因此在宿主卡上注入失败验证回滚。
    let host_id = fx.host_id.clone();
    let mask = RuntimeFieldMask {
        default_thinking_level: true,
        ..RuntimeFieldMask::none()
    };
    let err = apply_agent_defaults_patch_with_hook(
        &state,
        AgentKind::Claude,
        ProfileRuntimeSettings {
            default_thinking_level: Some("high".to_string()),
            ..Default::default()
        },
        Some(mask),
        |profile_id, _idx| {
            if profile_id == host_id {
                Err("injected failure on native account".to_string())
            } else {
                Ok(())
            }
        },
    )
    .unwrap_err();
    assert!(err.message.contains("回滚"), "失败须整体回滚: {}", err.message);
    assert_eq!(fs::read_to_string(&fx.host_settings).unwrap(), fx.host_bytes, "宿主文件须逐字还原");
    assert_eq!(fs::read_to_string(&fx.isolated_settings).unwrap(), fx.isolated_bytes, "副号文件须未改动");
    for id in [&fx.host_id, &fx.isolated_id] {
        let row = state.db.get_profile(id).unwrap().unwrap();
        assert_eq!(row.summary.runtime_settings.as_ref().unwrap().default_thinking_level.as_deref(), Some("low"), "{id} 库须回滚");
        assert_eq!(row.summary.runtime_settings.as_ref().unwrap().default_model.as_deref(), Some("old-model"), "{id}");
    }
    assert!(load_agent_default_settings(&state.config.data_dir, AgentKind::Claude).is_none(), "默认值文件不得落脏值");
}

#[test]
fn patch_pi_only_thinking_preserves_enabled_and_levels() {
    let tmp = tempdir().unwrap();
    let state = make_state(&tmp);
    let agent_dir = state.config.user_home.join(".pi").join("agent");
    fs::create_dir_all(&agent_dir).unwrap();
    fs::write(agent_dir.join("auth.json"), r#"{"zai-coding-cn":{"type":"api_key","key":"sk-live"}}"#).unwrap();
    fs::write(
        agent_dir.join("models.json"),
        r#"{"providers":{"zai-coding-cn":{"models":[{"id":"glm-5.4","name":"GLM 5.4","contextWindow":200000}]}}}"#,
    )
    .unwrap();
    let enabled = ["zai-coding-cn/glm-5.4", "zai-coding-cn/glm-a", "zai-coding-cn/glm-b", "zai-coding-cn/glm-c", "gone-provider/gone-model"];
    let levels: serde_json::Map<String, serde_json::Value> = enabled
        .iter()
        .map(|m| (m.to_string(), serde_json::json!("medium")))
        .collect();
    let saved = serde_json::json!({
        "defaultModel": "zai-coding-cn/glm-5.4",
        "defaultThinkingLevel": "medium",
        "modelThinkingLevels": levels,
        "enabledModels": enabled.iter().map(|id| serde_json::json!({"id": id})).collect::<Vec<_>>()
    });
    let mut file_map = serde_json::Map::new();
    file_map.insert("pi".to_string(), saved);
    fs::write(
        state.config.data_dir.join("pi-family-runtime-settings.json"),
        serde_json::to_string(&serde_json::Value::Object(file_map)).unwrap(),
    )
    .unwrap();
    let disk_before = serde_json::json!({
        "defaultProvider": "zai-coding-cn",
        "defaultModel": "glm-5.4",
        "defaultThinkingLevel": "medium",
        "enabledModels": enabled,
        "modelThinkingLevels": enabled.iter().map(|m| (m.to_string(), serde_json::json!("medium"))).collect::<serde_json::Map<_, _>>(),
        "compaction": {"enabled": false},
        "customKeep": 1
    });
    let settings_path = agent_dir.join("settings.json");
    fs::write(&settings_path, serde_json::to_string_pretty(&disk_before).unwrap()).unwrap();

    let rt = tokio::runtime::Runtime::new().unwrap();
    let _ = rt.block_on(put_agent_default_runtime_settings(
        State(state.clone()),
        Path("pi".to_string()),
        Json(serde_json::json!({"defaultThinkingLevel": "low"})),
    ))
    .unwrap();

    let saved_after = crate::api::profiles::load_global_pi_family_runtime_settings(&state.config.data_dir, AgentKind::Pi).expect("saved pi settings");
    assert_eq!(saved_after.default_thinking_level.as_deref(), Some("low"));
    assert_eq!(saved_after.enabled_models.as_ref().map(|v| v.len()), Some(5), "未提交 enabledModels 须保留库内 5 条");
    assert_eq!(saved_after.model_thinking_levels.len(), 5, "未提交 modelThinkingLevels 须保留库内 5 条");
    assert_eq!(saved_after.model_thinking_levels.get("gone-provider/gone-model").map(|s| s.as_str()), Some("medium"), "当前不可用模型的等级不得清掉");

    let disk_after: serde_json::Value = serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert_eq!(disk_after["defaultThinkingLevel"], "low");
    assert_eq!(disk_after["enabledModels"].as_array().unwrap().len(), 5, "磁盘 enabledModels 须原样保留");
    assert_eq!(disk_after["modelThinkingLevels"].as_object().unwrap().len(), 5);
    assert_eq!(disk_after["modelThinkingLevels"]["gone-provider/gone-model"], "medium");
    assert_eq!(disk_after["compaction"]["enabled"], false);
    assert_eq!(disk_after["customKeep"], 1);

    let got = rt
        .block_on(get_agent_default_runtime_settings(State(state.clone()), Path("pi".to_string())))
        .unwrap();
    assert!(got.0.get("accounts").is_none(), "pi 不得返回 accounts");

    // 空补丁 {}：200 且磁盘/已保存全局配置逐字不变。
    let disk_bytes_before = fs::read(&settings_path).unwrap();
    let saved_before = fs::read(state.config.data_dir.join("pi-family-runtime-settings.json")).unwrap();
    let _ = rt
        .block_on(put_agent_default_runtime_settings(
            State(state.clone()),
            Path("pi".to_string()),
            Json(serde_json::json!({})),
        ))
        .unwrap();
    assert_eq!(fs::read(&settings_path).unwrap(), disk_bytes_before, "pi 空补丁不得写盘");
    assert_eq!(
        fs::read(state.config.data_dir.join("pi-family-runtime-settings.json")).unwrap(),
        saved_before,
        "pi 空补丁不得写已保存全局配置"
    );
}

// ===== C626 #4：pi 8 键整份矩阵（settings.json + 全局存档双份整文件求差） =====

const PATCH_PI_KEYS: [&str; 8] = [
    "defaultModel",
    "defaultThinkingLevel",
    "subagentModel",
    "subagentThinkingLevel",
    "autoCompactEnabled",
    "autoCompactTriggerTokens",
    "enabledModels",
    "modelThinkingLevels",
];

struct PiPatchMatrixFixture {
    _tmp: tempfile::TempDir,
    state: AppState,
    settings_path: PathBuf,
    archive_path: PathBuf,
}

fn patch_pi_matrix_archive_settings() -> ProfileRuntimeSettings {
    let opt = |id: &str| RuntimeModelOption {
        id: id.to_string(),
        ..Default::default()
    };
    ProfileRuntimeSettings {
        default_model: Some("zai-coding-cn/glm-5.4".to_string()),
        default_thinking_level: Some("low".to_string()),
        model_thinking_levels: HashMap::from([(
            "zai-coding-cn/glm-5.4".to_string(),
            "low".to_string(),
        )]),
        subagent_model: Some("prov-archive/glm-sub-archive".to_string()),
        subagent_thinking_level: Some("high".to_string()),
        auto_compact_enabled: Some(true),
        auto_compact_trigger_tokens: Some(90_000),
        auto_compact_keep_recent_tokens: Some(9_000),
        enabled_models: Some(vec![
            opt("zai-coding-cn/glm-5.4"),
            opt("other-prov/glm-5.1"),
            opt("zai-coding-cn/glm-old"),
        ]),
        ..Default::default()
    }
}

/// pi 矩阵夹具：settings.json 与全局存档各一份起始值（互不相同）、
/// settings.json 含未知键，存档含 omp 兄弟条目（须逐字保留）。
/// pi-subagents 扩展装好（node_modules 证据），子代理段不灰锁。
fn patch_pi_matrix_fixture() -> PiPatchMatrixFixture {
    let tmp = tempdir().unwrap();
    let state = make_state(&tmp);
    let agent_dir = state.config.user_home.join(".pi").join("agent");
    fs::create_dir_all(&agent_dir).unwrap();
    fs::write(
        agent_dir.join("auth.json"),
        r#"{"zai-coding-cn":{"type":"api_key","key":"sk-live"}}"#,
    )
    .unwrap();
    fs::write(
        agent_dir.join("models.json"),
        r#"{"providers":{"zai-coding-cn":{"baseUrl":"https://example.com","models":[{"id":"glm-5.4","name":"GLM 5.4","contextWindow":200000},{"id":"glm-5.1","name":"GLM 5.1","contextWindow":200000},{"id":"glm-old","name":"GLM Old","contextWindow":200000}]}}}"#,
    )
    .unwrap();
    let subagents_pkg = agent_dir
        .join("npm")
        .join("node_modules")
        .join("pi-subagents");
    fs::create_dir_all(&subagents_pkg).unwrap();
    fs::write(
        subagents_pkg.join("package.json"),
        r#"{"name":"pi-subagents","version":"1.2.3"}"#,
    )
    .unwrap();

    let settings_path = agent_dir.join("settings.json");
    let disk = serde_json::json!({
        "defaultProvider": "zai-coding-cn",
        "defaultModel": "glm-5.4",
        "defaultThinkingLevel": "medium",
        "enabledModels": ["zai-coding-cn/glm-5.4", "zai-coding-cn/glm-old"],
        "modelThinkingLevels": {
            "zai-coding-cn/glm-5.4": "medium",
            "prov-old/old-model": "low"
        },
        "subagents": {
            "defaultModel": "glm-sub-old",
            "defaultProvider": "prov-old",
            "defaultThinking": "medium",
            "agentOverrides": {
                "scout": {"thinking": "medium", "customKeepSlot": "s"},
                "researcher": {"thinking": "medium"},
                "worker": {"thinking": "medium"},
                "reviewer": {"thinking": "medium"},
                "oracle": {"thinking": "medium"},
                "evidence-auditor": {"thinking": "medium"},
                "customRole": {"thinking": "medium", "customRoleKeep": 2}
            },
            "customSubKeep": 7
        },
        "compaction": {
            "enabled": false,
            "reserveTokens": 50000,
            "keepRecentTokens": 8000,
            "customCompKeep": "keep"
        },
        "customKeep": 123,
        "someUnknown": {"nested": [1, 2, 3]}
    });
    fs::write(&settings_path, serde_json::to_string_pretty(&disk).unwrap()).unwrap();

    crate::api::profiles::save_global_pi_family_runtime_settings(
        &state.config.data_dir,
        AgentKind::Pi,
        &patch_pi_matrix_archive_settings(),
    )
    .unwrap();
    crate::api::profiles::save_global_pi_family_runtime_settings(
        &state.config.data_dir,
        AgentKind::Omp,
        &ProfileRuntimeSettings {
            default_model: Some("omp/kept-model".to_string()),
            default_thinking_level: Some("medium".to_string()),
            ..Default::default()
        },
    )
    .unwrap();
    let archive_path = state
        .config
        .data_dir
        .join("pi-family-runtime-settings.json");
    PiPatchMatrixFixture {
        _tmp: tmp,
        state,
        settings_path,
        archive_path,
    }
}

fn patch_pi_set_value(field: &str) -> serde_json::Value {
    match field {
        "defaultModel" => serde_json::json!("other-prov/glm-5.1"),
        "defaultThinkingLevel" => serde_json::json!("high"),
        "subagentModel" => serde_json::json!("prov-new/glm-sub-new"),
        "subagentThinkingLevel" => serde_json::json!("low"),
        "autoCompactEnabled" => serde_json::json!(true),
        "autoCompactTriggerTokens" => serde_json::json!(120_000),
        "enabledModels" => serde_json::json!([
            {"id": "zai-coding-cn/glm-new-a"},
            {"id": "zai-coding-cn/glm-5.4"}
        ]),
        "modelThinkingLevels" => serde_json::json!({
            "zai-coding-cn/glm-5.4": "high",
            "zai-coding-cn/glm-new": "low"
        }),
        _ => serde_json::Value::Null,
    }
}

fn patch_pi_allowed_disk_keys(field: &str) -> Vec<String> {
    let owned = |keys: &[&str]| keys.iter().map(|k| k.to_string()).collect::<Vec<String>>();
    match field {
        "defaultModel" => owned(&["defaultProvider", "defaultModel"]),
        "defaultThinkingLevel" => owned(&["defaultThinkingLevel"]),
        "subagentModel" => owned(&["subagents.defaultModel", "subagents.defaultProvider"]),
        "subagentThinkingLevel" => {
            let mut keys = owned(&["subagents.defaultThinking"]);
            for slot in [
                "scout",
                "researcher",
                "worker",
                "reviewer",
                "oracle",
                "evidence-auditor",
            ] {
                keys.push(format!("subagents.agentOverrides.{slot}.thinking"));
            }
            keys
        }
        "autoCompactEnabled" => owned(&["compaction.enabled"]),
        "autoCompactTriggerTokens" => owned(&["compaction.reserveTokens"]),
        "enabledModels" => vec![],
        "modelThinkingLevels" => owned(&["modelThinkingLevels"]),
        _ => vec![],
    }
}

/// C626 #2（pi 磁盘）：允许键结果断言（各家格式：defaultModel 拆
/// provider+bare、subagentModel 存裸名、触发值换算 reserveTokens 等）。
fn patch_assert_pi_disk_result(field: &str, set_mode: bool, after: &serde_json::Value) {
    let ctx = format!("pi {field} set={set_mode}");
    let eq = |path: &str, expected: serde_json::Value| {
        patch_assert_at_eq(after, path, expected, &ctx)
    };
    let cleared = |path: &str| patch_assert_cleared(after, path, &ctx);
    match field {
        "defaultModel" => {
            if set_mode {
                eq("defaultProvider", serde_json::json!("other-prov"));
                eq("defaultModel", serde_json::json!("glm-5.1"));
            } else {
                cleared("defaultProvider");
                cleared("defaultModel");
            }
        }
        "defaultThinkingLevel" => {
            if set_mode {
                eq("defaultThinkingLevel", serde_json::json!("high"));
            } else {
                cleared("defaultThinkingLevel");
            }
        }
        "subagentModel" => {
            if set_mode {
                // 限定名提交、磁盘存裸 id 且清除 stale defaultProvider。
                eq("subagents.defaultModel", serde_json::json!("glm-sub-new"));
            } else {
                cleared("subagents.defaultModel");
            }
            cleared("subagents.defaultProvider");
            // 未提交的一半（思考等级）逐字保留。
            eq("subagents.defaultThinking", serde_json::json!("medium"));
        }
        "subagentThinkingLevel" => {
            for slot in [
                "scout",
                "researcher",
                "worker",
                "reviewer",
                "oracle",
                "evidence-auditor",
            ] {
                let path = format!("subagents.agentOverrides.{slot}.thinking");
                if set_mode {
                    eq(&path, serde_json::json!("low"));
                } else {
                    cleared(&path);
                }
            }
            if set_mode {
                eq("subagents.defaultThinking", serde_json::json!("low"));
            } else {
                cleared("subagents.defaultThinking");
            }
            // 自定义角色与未提交的模型逐字保留。
            eq(
                "subagents.agentOverrides.customRole.thinking",
                serde_json::json!("medium"),
            );
            eq("subagents.defaultModel", serde_json::json!("glm-sub-old"));
        }
        "autoCompactEnabled" => {
            if set_mode {
                eq("compaction.enabled", serde_json::json!(true));
            } else {
                cleared("compaction.enabled");
            }
        }
        "autoCompactTriggerTokens" => {
            if set_mode {
                // 触发 120000、窗口 200000（models.json）→ reserve 80000。
                eq("compaction.reserveTokens", serde_json::json!(80_000));
            } else {
                cleared("compaction.reserveTokens");
            }
            eq("compaction.keepRecentTokens", serde_json::json!(8000));
        }
        "enabledModels" => {
            eq("enabledModels", serde_json::json!(["zai-coding-cn/glm-5.4", "zai-coding-cn/glm-old"]));
        }
        "modelThinkingLevels" => {
            if set_mode {
                eq(
                    "modelThinkingLevels",
                    serde_json::json!({
                        "zai-coding-cn/glm-5.4": "high",
                        "zai-coding-cn/glm-new": "low"
                    }),
                );
            } else {
                cleared("modelThinkingLevels");
            }
        }
        _ => {}
    }
}

/// C626 #2（pi 全局存档）：存档内 pi 键结果断言（null 序列化为 null
/// 或整键缺席——modelThinkingLevels 空映射不序列化）。
fn patch_assert_pi_archive_result(field: &str, set_mode: bool, after: &serde_json::Value) {
    let ctx = format!("pi archive {field} set={set_mode}");
    let path = format!("pi.{field}");
    let cleared = |p: &str| patch_assert_cleared(after, p, &ctx);
    match field {
        "enabledModels" => {
            if set_mode {
                let ids: Vec<String> = patch_at(after, &path)
                    .and_then(|v| v.as_array().cloned())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|o| {
                                o.get("id")
                                    .and_then(serde_json::Value::as_str)
                                    .map(str::to_string)
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                assert_eq!(
                    ids,
                    vec![
                        "zai-coding-cn/glm-new-a".to_string(),
                        "zai-coding-cn/glm-5.4".to_string()
                    ],
                    "{ctx}: 存档 enabledModels id 序列须等于提交值"
                );
            } else {
                cleared(&path);
            }
        }
        "modelThinkingLevels" => {
            if set_mode {
                patch_assert_at_eq(
                    after,
                    &path,
                    serde_json::json!({
                        "zai-coding-cn/glm-5.4": "high",
                        "zai-coding-cn/glm-new": "low"
                    }),
                    &ctx,
                );
            } else {
                cleared(&path);
            }
        }
        "autoCompactEnabled" => {
            if set_mode {
                patch_assert_at_eq(after, &path, serde_json::json!(true), &ctx);
            } else {
                cleared(&path);
            }
        }
        "autoCompactTriggerTokens" => {
            if set_mode {
                patch_assert_at_eq(after, &path, serde_json::json!(120_000), &ctx);
            } else {
                cleared(&path);
            }
        }
        _ => {
            if set_mode {
                patch_assert_at_eq(after, &path, patch_pi_set_value(field), &ctx);
            } else {
                cleared(&path);
            }
        }
    }
}

/// C626 #4：pi 8 键 ×（设值/null）整份矩阵——settings.json 与全局存档
/// 各按整份文件递归求差（存档按 pi.<字段> 前缀允许），允许键断言结果，
/// 清单外零容忍（含未知键、omp 兄弟条目、自定义角色等）。
#[test]
fn patch_pi_matrix_eight_keys_whole_file_and_archive() {
    for field in PATCH_PI_KEYS {
        for set_mode in [true, false] {
            let fx = patch_pi_matrix_fixture();
            let rt = tokio::runtime::Runtime::new().unwrap();
            let disk_before = patch_whole_disk_value(AgentKind::Pi, &fx.settings_path);
            let archive_before: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(&fx.archive_path).unwrap()).unwrap();
            let submitted = if set_mode {
                patch_pi_set_value(field)
            } else {
                serde_json::Value::Null
            };
            let body = serde_json::json!({ field: submitted.clone() });
            let resp = rt
                .block_on(put_agent_default_runtime_settings(
                    State(fx.state.clone()),
                    Path("pi".to_string()),
                    Json(body),
                ))
                .unwrap_or_else(|e| {
                    panic!("pi {field} set={set_mode} PUT 失败: {} ({})", e.message, e.status)
                });
            assert!(
                resp.0["piEffective"].is_object(),
                "pi {field} 响应须带 piEffective: {}",
                resp.0
            );

            let disk_after = patch_whole_disk_value(AgentKind::Pi, &fx.settings_path);
            let archive_after: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(&fx.archive_path).unwrap()).unwrap();
            let ctx = format!("pi {field} set={set_mode}");
            patch_assert_diff_within(
                &disk_before,
                &disk_after,
                &patch_pi_allowed_disk_keys(field),
                &ctx,
            );
            patch_assert_diff_within(
                &archive_before,
                &archive_after,
                &[format!("pi.{field}")],
                &format!("{ctx} archive"),
            );
            patch_assert_pi_disk_result(field, set_mode, &disk_after);
            patch_assert_pi_archive_result(field, set_mode, &archive_after);
        }
    }
}

// ===== Stage 138 R1 #2：成对字段矩阵（每家 × 两组成对字段 × 四种组合） =====

const PATCH_PAIRED_GROUPS: [(&str, &str); 2] = [
    ("defaultModel", "defaultThinkingLevel"),
    ("subagentModel", "subagentThinkingLevel"),
];
// (model_set, thinking_set)：双设 / 双清 / 换模型清等级 / 清模型设等级。
const PATCH_PAIRED_COMBOS: [(bool, bool); 4] =
    [(true, true), (false, false), (true, false), (false, true)];

fn patch_paired_allowed(
    agent: AgentKind,
    model_field: &str,
    model_set: bool,
    thinking_set: bool,
) -> Vec<String> {
    let owned = |keys: &[&str]| {
        keys.iter()
            .map(|k| k.to_string())
            .collect::<Vec<String>>()
    };
    let thinking_field = if model_field == "defaultModel" {
        "defaultThinkingLevel"
    } else {
        "subagentThinkingLevel"
    };
    match (agent, model_field) {
        (AgentKind::Claude, "defaultModel") => match (model_set, thinking_set) {
            (true, true) => owned(&[
                "model",
                "effortLevel",
                "env.CLAUDE_CODE_EFFORT_LEVEL",
                "modelSettings.new-model.effortLevel",
            ]),
            (false, false) => owned(&[
                "model",
                "effortLevel",
                "env.CLAUDE_CODE_EFFORT_LEVEL",
                "modelSettings.disk-model.effortLevel",
            ]),
            (true, false) => owned(&[
                "model",
                "effortLevel",
                "env.CLAUDE_CODE_EFFORT_LEVEL",
                "modelSettings.disk-model.effortLevel",
                "modelSettings.new-model.effortLevel",
            ]),
            (false, true) => owned(&[
                "model",
                "effortLevel",
                "env.CLAUDE_CODE_EFFORT_LEVEL",
            ]),
        },
        (AgentKind::Kimi, "defaultModel") => {
            if thinking_set {
                owned(&["default_model", "thinking.effort", "thinking.enabled"])
            } else {
                owned(&["default_model", "thinking.effort"])
            }
        }
        (AgentKind::Kimi, "subagentModel") => {
            if model_set {
                owned(&[
                    "secondary_model.default_model",
                    "secondary_model.default_effort",
                ])
            } else {
                owned(&["secondary_model"])
            }
        }
        _ => {
            // 其余各家成对字段磁盘键互不干扰：允许清单 = 各受支持字段
            // 单字段允许清单并集（去重）。
            let mut out: Vec<String> = Vec::new();
            for (field, set_mode) in [(model_field, model_set), (thinking_field, thinking_set)] {
                if patch_db_supported(agent, field) {
                    for key in patch_allowed_disk_keys(agent, field, set_mode) {
                        if !out.contains(&key) {
                            out.push(key);
                        }
                    }
                }
            }
            out
        }
    }
}

fn patch_paired_assert_disk_result(
    agent: AgentKind,
    model_field: &str,
    model_set: bool,
    thinking_set: bool,
    after: &serde_json::Value,
) {
    let ctx = format!(
        "{agent} paired {model_field} model_set={model_set} thinking_set={thinking_set}"
    );
    let eq = |path: &str, expected: serde_json::Value| {
        patch_assert_at_eq(after, path, expected, &ctx)
    };
    let cleared = |path: &str| patch_assert_cleared(after, path, &ctx);
    match (agent, model_field) {
        (AgentKind::Claude, "defaultModel") => {
            if model_set {
                eq("model", serde_json::json!("new-model"));
            } else {
                cleared("model");
            }
            cleared("effortLevel");
            cleared("env.CLAUDE_CODE_EFFORT_LEVEL");
            match (model_set, thinking_set) {
                (true, true) => {
                    eq(
                        "modelSettings.new-model.effortLevel",
                        serde_json::json!("high"),
                    );
                    eq(
                        "modelSettings.disk-model.effortLevel",
                        serde_json::json!("xhigh"),
                    );
                }
                (false, false) => {
                    cleared("modelSettings.disk-model.effortLevel");
                    eq(
                        "modelSettings.other-model.effortLevel",
                        serde_json::json!("medium"),
                    );
                }
                (true, false) => {
                    cleared("modelSettings.disk-model.effortLevel");
                    cleared("modelSettings.new-model.effortLevel");
                    eq(
                        "modelSettings.other-model.effortLevel",
                        serde_json::json!("medium"),
                    );
                }
                (false, true) => {
                    cleared("modelSettings.new-model.effortLevel");
                    eq(
                        "modelSettings.disk-model.effortLevel",
                        serde_json::json!("xhigh"),
                    );
                }
            }
        }
        (AgentKind::Claude, "subagentModel") => {
            if model_set {
                eq(
                    "env.CLAUDE_CODE_SUBAGENT_MODEL",
                    serde_json::json!("new-sub"),
                );
                eq(
                    "env.CLAUDE_CODE_SUBAGENT_MODEL_FORCE",
                    serde_json::json!("1"),
                );
            } else {
                cleared("env.CLAUDE_CODE_SUBAGENT_MODEL");
                cleared("env.CLAUDE_CODE_SUBAGENT_MODEL_FORCE");
            }
            if thinking_set {
                eq(
                    "env.CLAUDE_CODE_SUBAGENT_EFFORT",
                    serde_json::json!("low"),
                );
            } else {
                cleared("env.CLAUDE_CODE_SUBAGENT_EFFORT");
            }
        }
        (AgentKind::Codex, "defaultModel") => {
            if model_set {
                eq("model", serde_json::json!("new-model"));
            } else {
                cleared("model");
            }
            if thinking_set {
                eq(
                    "model_reasoning_effort",
                    serde_json::json!("high"),
                );
            } else {
                cleared("model_reasoning_effort");
            }
        }
        (AgentKind::Codex, "subagentModel") => {
            if model_set {
                eq(
                    "agents.default_subagent_model",
                    serde_json::json!("new-sub"),
                );
            } else {
                cleared("agents.default_subagent_model");
            }
            if thinking_set {
                eq(
                    "agents.default_subagent_reasoning_effort",
                    serde_json::json!("low"),
                );
            } else {
                cleared("agents.default_subagent_reasoning_effort");
            }
        }
        (AgentKind::Antigravity, "defaultModel") => match (model_set, thinking_set) {
            (true, true) => eq(
                "settings.model",
                serde_json::json!("Gemini 4 Carbon (High)"),
            ),
            (false, false) => cleared("settings.model"),
            (true, false) => eq(
                "settings.model",
                serde_json::json!("Gemini 4 Carbon"),
            ),
            (false, true) => cleared("settings.model"),
        },
        (AgentKind::Grok, "subagentModel") => {
            if model_set {
                eq(
                    "subagents.models.explore",
                    serde_json::json!("new-sub"),
                );
            } else {
                cleared("subagents.models.explore");
            }
        }
        (AgentKind::Kimi, "defaultModel") => {
            if model_set {
                eq("default_model", serde_json::json!("new-model"));
            } else {
                cleared("default_model");
            }
            if thinking_set {
                eq("thinking.effort", serde_json::json!("high"));
            } else {
                cleared("thinking.effort");
            }
            eq("thinking.enabled", serde_json::json!(true));
        }
        (AgentKind::Kimi, "subagentModel") => {
            if model_set {
                eq(
                    "secondary_model.default_model",
                    serde_json::json!("new-sub"),
                );
                if thinking_set {
                    eq(
                        "secondary_model.default_effort",
                        serde_json::json!("low"),
                    );
                } else {
                    cleared("secondary_model.default_effort");
                }
            } else {
                // 清空子代理模型整表移除（既有单字段语义），同批提交的
                // 等级随表一并消失（只剩 DB 值保留）。
                cleared("secondary_model");
            }
        }
        (AgentKind::Opencode, "defaultModel") => {
            if model_set {
                eq("model", serde_json::json!("prov/new-model"));
            } else {
                cleared("model");
            }
        }
        (AgentKind::Opencode, "subagentModel") => {
            if model_set {
                eq(
                    "agent.explore.model",
                    serde_json::json!("prov/new-sub"),
                );
                eq(
                    "agent.general.model",
                    serde_json::json!("prov/new-sub"),
                );
            } else {
                cleared("agent.explore.model");
                cleared("agent.general.model");
            }
            // 清空子代理模型时既有语义连 variant 一并移除（同批提交的
            // 等级随之消失于磁盘、只保留 DB 值，与 Kimi 整表移除同口径）。
            if model_set && thinking_set {
                eq("agent.explore.variant", serde_json::json!("low"));
                eq("agent.general.variant", serde_json::json!("low"));
            } else {
                cleared("agent.explore.variant");
                cleared("agent.general.variant");
            }
        }
        _ => {}
    }
}

/// Stage 138 R1 #2：六家（非 pi）成对字段矩阵——每家 × 两组 × 四组合，
/// 前后整份磁盘文件递归求差 + 允许键结果断言；DB 六字段按受支持口径
/// 逐字段核对（未提交/不受支持字段与未知键零变化、modelThinkingLevels 保留）。
#[test]
fn patch_paired_matrix_preserves_unsubmitted_db_and_disk() {
    let agents = [
        AgentKind::Claude,
        AgentKind::Codex,
        AgentKind::Antigravity,
        AgentKind::Grok,
        AgentKind::Kimi,
        AgentKind::Opencode,
    ];
    for agent in agents {
        for (model_field, thinking_field) in PATCH_PAIRED_GROUPS {
            for (model_set, thinking_set) in PATCH_PAIRED_COMBOS {
                let fx = patch_matrix_fixture(agent);
                let rt = tokio::runtime::Runtime::new().unwrap();
                let db_before = patch_db_six(&fx.state, &fx.profile_id);
                let disk_before = patch_whole_disk_value(agent, &fx.disk_path);
                let model_submitted = if model_set {
                    patch_set_value(agent, model_field)
                } else {
                    serde_json::Value::Null
                };
                let thinking_submitted = if thinking_set {
                    patch_set_value(agent, thinking_field)
                } else {
                    serde_json::Value::Null
                };
                let body = serde_json::json!({
                    model_field: model_submitted.clone(),
                    thinking_field: thinking_submitted.clone(),
                });
                let diff_ctx = format!(
                    "{agent} paired {model_field}+{thinking_field} model_set={model_set} thinking_set={thinking_set}"
                );
                let resp = rt.block_on(put_agent_default_runtime_settings(
                    State(fx.state.clone()),
                    Path(agent.as_str().to_string()),
                    Json(body),
                ));
                let resp = resp.unwrap_or_else(|e| {
                    panic!("{diff_ctx} PUT 失败: {} ({})", e.message, e.status)
                });
                assert_eq!(resp.0["agent"], agent.as_str(), "{diff_ctx}");

                let submitted_by_key: [(&str, &serde_json::Value, bool); 2] = [
                    (model_field, &model_submitted, model_set),
                    (thinking_field, &thinking_submitted, thinking_set),
                ];
                let db_after = patch_db_six(&fx.state, &fx.profile_id);
                for key in PATCH_SIX_KEYS {
                    let hit = submitted_by_key.iter().find(|(f, _, _)| *f == key);
                    if let Some((_, submitted, set_mode)) = hit {
                        if patch_db_supported(agent, key) {
                            if *set_mode {
                                assert_eq!(
                                    db_after[key], **submitted,
                                    "{diff_ctx} DB {key} 设值须为提交值"
                                );
                            } else {
                                assert!(
                                    db_after[key].is_null(),
                                    "{diff_ctx} DB {key} null 应清除: {}",
                                    db_after[key]
                                );
                            }
                        } else {
                            assert_eq!(
                                db_after[key], db_before[key],
                                "{diff_ctx} DB {key} 不受支持须保留原值"
                            );
                        }
                    } else {
                        assert_eq!(
                            db_after[key], db_before[key],
                            "{diff_ctx} DB {key} 未提交字段须保留"
                        );
                    }
                }
                let row = fx.state.db.get_profile(&fx.profile_id).unwrap().unwrap();
                let mtl = row
                    .summary
                    .runtime_settings
                    .map(|s| s.model_thinking_levels)
                    .unwrap_or_default();
                assert_eq!(
                    mtl.get("db-model").map(|s| s.as_str()),
                    Some("low"),
                    "{diff_ctx} modelThinkingLevels 须保留"
                );

                let disk_after = patch_whole_disk_value(agent, &fx.disk_path);
                let any_supported = patch_db_supported(agent, model_field)
                    || patch_db_supported(agent, thinking_field);
                if any_supported {
                    let allowed = patch_paired_allowed(
                        agent,
                        model_field,
                        model_set,
                        thinking_set,
                    );
                    patch_assert_diff_within(
                        &disk_before,
                        &disk_after,
                        &allowed,
                        &diff_ctx,
                    );
                    patch_paired_assert_disk_result(
                        agent,
                        model_field,
                        model_set,
                        thinking_set,
                        &disk_after,
                    );
                } else {
                    let diffs = patch_diff_paths(&disk_before, &disk_after);
                    assert!(
                        diffs.is_empty(),
                        "{diff_ctx}: 两字段均不支持须整份文件零差异，实际差异 {diffs:?}"
                    );
                }
            }
        }
    }
}

/// Stage 138 R1 #2（pi）：两组成对字段 × 四组合——settings.json 与全局
/// 存档双份整文件递归求差，允许键结果断言（含未知键/omp 兄弟保留）。
#[test]
fn patch_pi_paired_matrix_whole_file_and_archive() {
    for (model_field, thinking_field) in PATCH_PAIRED_GROUPS {
        for (model_set, thinking_set) in PATCH_PAIRED_COMBOS {
            let fx = patch_pi_matrix_fixture();
            let rt = tokio::runtime::Runtime::new().unwrap();
            let disk_before = patch_whole_disk_value(AgentKind::Pi, &fx.settings_path);
            let archive_before: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(&fx.archive_path).unwrap()).unwrap();
            let model_submitted = if model_set {
                patch_pi_set_value(model_field)
            } else {
                serde_json::Value::Null
            };
            let thinking_submitted = if thinking_set {
                patch_pi_set_value(thinking_field)
            } else {
                serde_json::Value::Null
            };
            let body = serde_json::json!({
                model_field: model_submitted,
                thinking_field: thinking_submitted,
            });
            let ctx = format!(
                "pi paired {model_field}+{thinking_field} model_set={model_set} thinking_set={thinking_set}"
            );
            let resp = rt.block_on(put_agent_default_runtime_settings(
                State(fx.state.clone()),
                Path("pi".to_string()),
                Json(body),
            ));
            let _ = resp.unwrap_or_else(|e| {
                panic!("{ctx} PUT 失败: {} ({})", e.message, e.status)
            });

            let disk_after = patch_whole_disk_value(AgentKind::Pi, &fx.settings_path);
            let archive_after: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(&fx.archive_path).unwrap()).unwrap();
            let disk_allowed: Vec<String> = if model_field == "defaultModel" {
                ["defaultProvider", "defaultModel", "defaultThinkingLevel"]
                    .iter()
                    .map(|s| s.to_string())
                    .collect()
            } else {
                let mut keys: Vec<String> = [
                    "subagents.defaultModel",
                    "subagents.defaultProvider",
                    "subagents.defaultThinking",
                ]
                .iter()
                .map(|s| s.to_string())
                .collect();
                for slot in [
                    "scout",
                    "researcher",
                    "worker",
                    "reviewer",
                    "oracle",
                    "evidence-auditor",
                ] {
                    keys.push(format!("subagents.agentOverrides.{slot}.thinking"));
                }
                keys
            };
            patch_assert_diff_within(&disk_before, &disk_after, &disk_allowed, &ctx);
            patch_assert_diff_within(
                &archive_before,
                &archive_after,
                &[
                    format!("pi.{model_field}"),
                    format!("pi.{thinking_field}"),
                ],
                &format!("{ctx} archive"),
            );

            // 磁盘结果断言。
            let deq = |path: &str, expected: serde_json::Value| {
                patch_assert_at_eq(&disk_after, path, expected, &ctx)
            };
            let dcleared = |path: &str| patch_assert_cleared(&disk_after, path, &ctx);
            if model_field == "defaultModel" {
                if model_set {
                    deq("defaultProvider", serde_json::json!("other-prov"));
                    deq("defaultModel", serde_json::json!("glm-5.1"));
                } else {
                    dcleared("defaultProvider");
                    dcleared("defaultModel");
                }
                if thinking_set {
                    deq("defaultThinkingLevel", serde_json::json!("high"));
                } else {
                    dcleared("defaultThinkingLevel");
                }
            } else {
                if model_set {
                    deq(
                        "subagents.defaultModel",
                        serde_json::json!("glm-sub-new"),
                    );
                } else {
                    dcleared("subagents.defaultModel");
                }
                dcleared("subagents.defaultProvider");
                if thinking_set {
                    deq("subagents.defaultThinking", serde_json::json!("low"));
                } else {
                    dcleared("subagents.defaultThinking");
                }
                for slot in [
                    "scout",
                    "researcher",
                    "worker",
                    "reviewer",
                    "oracle",
                    "evidence-auditor",
                ] {
                    let path = format!("subagents.agentOverrides.{slot}.thinking");
                    if thinking_set {
                        deq(&path, serde_json::json!("low"));
                    } else {
                        dcleared(&path);
                    }
                }
                deq(
                    "subagents.agentOverrides.customRole.thinking",
                    serde_json::json!("medium"),
                );
            }
            patch_assert_pi_archive_result(model_field, model_set, &archive_after);
            patch_assert_pi_archive_result(thinking_field, thinking_set, &archive_after);
        }
    }
}

#[test]
fn get_runtime_settings_native_panel_wins_disk_fills_empty_and_accounts() {
    let tmp = tempdir().unwrap();
    let state = make_state(&tmp);
    let fx = claude_fixture(&state, &tmp);
    let host_settings = ProfileRuntimeSettings {
        default_model: None,
        default_thinking_level: Some("high".to_string()),
        subagent_model: Some("db-sub".to_string()),
        subagent_thinking_level: None,
        auto_compact_enabled: Some(true),
        auto_compact_trigger_tokens: None,
        ..Default::default()
    };
    state.db.update_runtime_settings(&fx.host_id, Some(&host_settings), "2026-12-12T00:00:00Z").unwrap();
    fs::write(&fx.host_settings, r#"{"theme":"dark","model":"disk-model","env":{"CLAUDE_CODE_SUBAGENT_MODEL":"disk-sub","CLAUDE_CODE_SUBAGENT_EFFORT":"medium"},"modelSettings":{"disk-model":{"effortLevel":"xhigh"}},"autoCompactEnabled":false,"autoCompactWindow":150000,"customKeep":123}"#).unwrap();

    let rt = tokio::runtime::Runtime::new().unwrap();
    let got = rt
        .block_on(get_agent_default_runtime_settings(State(state.clone()), Path("claude".to_string())))
        .unwrap();
    let eff = &got.0["settings"];
    assert_eq!(eff["defaultModel"], "disk-model", "库为空须取原生账户磁盘现值");
    assert_eq!(eff["defaultThinkingLevel"], "high", "库值优先于磁盘");
    assert_eq!(eff["subagentModel"], "db-sub");
    assert_eq!(eff["subagentThinkingLevel"], "medium", "库为空须取磁盘现值");
    assert_eq!(eff["autoCompactEnabled"], true);
    assert_eq!(eff["autoCompactTriggerTokens"], 150_000);
    assert_eq!(got.0["runtimeSettings"], *eff, "runtimeSettings 与 settings 同值");

    let accounts = got.0["accounts"].as_array().expect("GET 须返回 accounts");
    assert_eq!(accounts.len(), 2);
    let host = accounts.iter().find(|a| a["profileId"] == fx.host_id).expect("host account");
    assert_eq!(host["isNative"], true);
    assert!(host["name"].as_str().is_some_and(|n| !n.is_empty()));
    assert!(host["panel"]["defaultModel"].is_null());
    assert_eq!(host["panel"]["defaultThinkingLevel"], "high");
    assert_eq!(host["disk"]["defaultModel"], "disk-model");
    assert_eq!(host["disk"]["defaultThinkingLevel"], "xhigh");
    assert_eq!(host["disk"]["autoCompactTriggerTokens"], 150_000);
    let iso = accounts.iter().find(|a| a["profileId"] == fx.isolated_id).expect("iso account");
    assert_eq!(iso["isNative"], false);
}

#[test]
fn get_accounts_grok_and_opencode_disk_is_null() {
    let tmp = tempdir().unwrap();
    let state = make_state(&tmp);
    let grok_dir = state.config.user_home.join(".grok");
    fs::create_dir_all(&grok_dir).unwrap();
    fs::write(grok_dir.join("config.toml"), "[subagents.models]\nexplore = \"disk-sub\"\n").unwrap();
    insert_card(&state, make_summary("grok-host", AgentKind::Grok, AuthKind::OAuth, None), &zero_copy_payload(crate::account_dirs::HOST_DEFAULT_DIR_SENTINEL), Some(patch_db_settings()));
    let rt = tokio::runtime::Runtime::new().unwrap();
    let got = rt.block_on(get_agent_default_runtime_settings(State(state.clone()), Path("grok".to_string()))).unwrap();
    let accounts = got.0["accounts"].as_array().expect("grok accounts");
    assert_eq!(accounts.len(), 1);
    assert!(accounts[0]["disk"].is_null(), "grok disk 须为 null: {}", accounts[0]);
    assert_eq!(accounts[0]["panel"]["subagentModel"], "db-sub");

    let mut summary = make_summary("oc-host", AgentKind::Opencode, AuthKind::ApiKey, None);
    summary.is_active_default = true;
    insert_card(&state, summary, &SecretPayload::default(), Some(patch_db_settings()));
    let got = rt.block_on(get_agent_default_runtime_settings(State(state.clone()), Path("opencode".to_string()))).unwrap();
    let accounts = got.0["accounts"].as_array().expect("opencode accounts");
    assert_eq!(accounts.len(), 1);
    assert!(accounts[0]["disk"].is_null(), "opencode disk 须为 null: {}", accounts[0]);
}

#[test]
fn get_accounts_disk_reads_codex_kimi_agy() {
    let tmp = tempdir().unwrap();
    let state = make_state(&tmp);
    let rt = tokio::runtime::Runtime::new().unwrap();

    // codex：sentinel 宿主卡 → ~/.codex/config.toml 磁盘六字段。
    let codex_dir = state.config.user_home.join(".codex");
    fs::create_dir_all(&codex_dir).unwrap();
    fs::write(
        codex_dir.join("config.toml"),
        "model = \"disk-model\"\nmodel_reasoning_effort = \"xhigh\"\nmodel_auto_compact_token_limit = 150000\n\n[agents]\ndefault_subagent_model = \"disk-sub\"\ndefault_subagent_reasoning_effort = \"medium\"\n",
    )
    .unwrap();
    insert_card(&state, make_summary("cx-host", AgentKind::Codex, AuthKind::OAuth, None), &zero_copy_payload(crate::account_dirs::HOST_DEFAULT_DIR_SENTINEL), Some(patch_db_settings()));
    let got = rt.block_on(get_agent_default_runtime_settings(State(state.clone()), Path("codex".to_string()))).unwrap();
    let disk = &got.0["accounts"][0]["disk"];
    assert_eq!(disk["defaultModel"], "disk-model");
    assert_eq!(disk["defaultThinkingLevel"], "xhigh");
    assert_eq!(disk["subagentModel"], "disk-sub");
    assert_eq!(disk["subagentThinkingLevel"], "medium");
    assert_eq!(disk["autoCompactTriggerTokens"], 150_000);
    assert_eq!(got.0["accounts"][0]["isNative"], true);

    // kimi：sentinel 宿主卡 → 宿主 kimi 目录配置。
    let kimi_dir = state.config.user_home.join(".kimi-code");
    fs::create_dir_all(&kimi_dir).unwrap();
    fs::write(
        kimi_dir.join("config.toml"),
        "default_model = \"disk-model\"\n\n[thinking]\nenabled = true\neffort = \"xhigh\"\n\n[secondary_model]\ndefault_model = \"disk-sub\"\ndefault_effort = \"medium\"\n",
    )
    .unwrap();
    insert_card(&state, make_summary("km-host", AgentKind::Kimi, AuthKind::OAuth, None), &zero_copy_payload(crate::account_dirs::HOST_DEFAULT_DIR_SENTINEL), Some(patch_db_settings()));
    let got = rt.block_on(get_agent_default_runtime_settings(State(state.clone()), Path("kimi".to_string()))).unwrap();
    let disk = &got.0["accounts"][0]["disk"];
    assert_eq!(disk["defaultModel"], "disk-model", "kimi disk: {}", got.0["accounts"][0]);
    assert_eq!(disk["defaultThinkingLevel"], "xhigh");
    assert_eq!(disk["subagentModel"], "disk-sub");
    assert_eq!(disk["subagentThinkingLevel"], "medium");

    // agy：独立账号 home → settings.json 展示名反解 + .codinghub-env。
    let home = tmp.path().join("agy-get-home");
    let app = home.join(".gemini").join("antigravity-cli");
    fs::create_dir_all(&app).unwrap();
    fs::write(app.join("settings.json"), r#"{"model":"Gemini 4 Neon (XHigh)","customKeep":1}"#).unwrap();
    fs::write(app.join(".codinghub-env"), "AGY_CLI_AUTO_COMPACT_OVERRIDE=150000\n").unwrap();
    let mut payload = SecretPayload::default();
    payload.extra_env.insert(crate::providers::antigravity::AGY_ACCOUNT_HOME_ENV.to_string(), home.to_str().unwrap().to_string());
    insert_card(&state, make_summary("agy-one", AgentKind::Antigravity, AuthKind::OAuth, None), &payload, Some(patch_db_settings()));
    let got = rt.block_on(get_agent_default_runtime_settings(State(state.clone()), Path("antigravity".to_string()))).unwrap();
    let disk = &got.0["accounts"][0]["disk"];
    assert_eq!(disk["defaultModel"], "gemini-4-neon", "agy disk: {}", got.0["accounts"][0]);
    assert_eq!(disk["defaultThinkingLevel"], "xhigh");
    assert_eq!(disk["autoCompactTriggerTokens"], 150_000);
    assert_eq!(got.0["accounts"][0]["isNative"], false);
}

#[test]
fn stage166_t9_default_runtime_settings_native_only_read_and_write() {
    let tmp = tempdir().unwrap();
    let state = make_state(&tmp);
    let fx = claude_fixture(&state, &tmp);

    // Mark native ~/.claude as configured via .credentials.json
    fs::write(
        state.config.user_home.join(".claude").join(".credentials.json"),
        r#"{"claudeAiOauth":{"accessToken":"tok-native"}}"#,
    )
    .unwrap();

    // Create shared account-api/ with a distinct custom model
    let shared_api = state.config.agent_api_shared_dir(AgentKind::Claude);
    fs::create_dir_all(&shared_api).unwrap();
    let shared_settings_path = shared_api.join("settings.json");
    let shared_bytes = r#"{"model":"shared-api-only-model","env":{"ANTHROPIC_API_KEY":"sk-shared"}}"#;
    fs::write(&shared_settings_path, shared_bytes).unwrap();

    // Give isolated replica a distinct cached model
    let mut iso_row = state.db.get_profile(&fx.isolated_id).unwrap().unwrap();
    iso_row.summary.cached_models = Some(vec![RuntimeModelOption {
        id: "isolated-only-model".to_string(),
        ..Default::default()
    }]);
    state.db.update_profile(&iso_row).unwrap();

    let iso_before = fs::read(&fx.isolated_settings).unwrap();
    let iso_mtime_before = fs::metadata(&fx.isolated_settings).unwrap().modified().unwrap();
    let shared_before = fs::read(&shared_settings_path).unwrap();
    let shared_mtime_before = fs::metadata(&shared_settings_path).unwrap().modified().unwrap();

    let rt = tokio::runtime::Runtime::new().unwrap();
    let Json(got) = rt
        .block_on(get_agent_default_runtime_settings(
            State(state.clone()),
            Path("claude".to_string()),
        ))
        .unwrap();
    assert_eq!(got["nativeConfigured"], true);
    let avail: Vec<String> = got["availableModels"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str().map(str::to_string))
        .collect();
    assert!(!avail.iter().any(|m| m == "isolated-only-model"), "must not leak isolated replica models: {avail:?}");
    assert!(!avail.iter().any(|m| m == "shared-api-only-model"), "must not leak account-api models: {avail:?}");

    // I-591: PUT 写入原生 + 官方鉴权隔离副本（2 个），account-api 绝对不动。
    let Json(put_resp) = rt
        .block_on(put_agent_default_runtime_settings(
            State(state.clone()),
            Path("claude".to_string()),
            Json(serde_json::json!({
                "defaultModel": "claude-sonnet-4-6",
                "defaultThinkingLevel": "high"
            })),
        ))
        .unwrap();
    assert_eq!(put_resp["appliedCount"], 2);
    assert_eq!(put_resp["nativeConfigured"], true);

    let host_after: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&fx.host_settings).unwrap()).unwrap();
    assert_eq!(host_after["model"], "claude-sonnet-4-6");
    let iso_after: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&fx.isolated_settings).unwrap()).unwrap();
    assert_eq!(iso_after["model"], "claude-sonnet-4-6");
    assert_eq!(fs::read(&shared_settings_path).unwrap(), shared_before, "account-api bytes must be untouched");
    assert_eq!(fs::metadata(&shared_settings_path).unwrap().modified().unwrap(), shared_mtime_before, "account-api mtime must be untouched");
}
