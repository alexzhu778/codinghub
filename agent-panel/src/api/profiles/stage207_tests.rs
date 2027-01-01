use super::*;
use crate::api::api_pool::{validate_commandcode_profile, validate_commandcode_runtime};
use crate::config::AppConfig;
use crate::crypto::CryptoService;
use crate::db::Db;
use crate::herdr::HerdrClient;
use crate::oauth::OAuthManager;
use crate::providers::claude::ClaudeProvider;
use crate::providers::RuntimeApplyContext;
use tempfile::TempDir;

const CC_MSG: &str = "Command Code 上不能用 Claude 模型，会耗尽额度";

fn make_state() -> (TempDir, AppState) {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&home).unwrap();
    let cfg = AppConfig::resolve(Some(data), Some(home.clone()), "127.0.0.1".into(), 0, None, Vec::new()).unwrap();
    cfg.ensure_dirs().unwrap();
    let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
    let db = Db::open(&cfg.db_path()).unwrap();
    let herdr = HerdrClient::with_socket(home, tmp.path().join("missing.sock"));
    let oauth = OAuthManager::new(db.clone(), crypto.clone());
    (tmp, AppState { config: cfg, db, crypto, herdr, oauth })
}

#[test]
fn i642_validate_commandcode_profile_rejects_claude_and_anthropic_claude() {
    let mut opts = HashMap::new();
    opts.insert("presetId".into(), "commandcode".into());
    assert!(validate_commandcode_profile(Some("deepseek/deepseek-v4.1-flash"), &opts).is_ok());

    for bad in ["claude-sonnet-4-5", "CLAUDE-opus-4", "anthropic/claude-sonnet-4-5", "Anthropic/Claude-haiku-4-5"] {
        let err = validate_commandcode_profile(Some(bad), &opts).unwrap_err();
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
        assert_eq!(err.message, CC_MSG);
    }

    for slot in ["claudeOpusModel", "claudeSonnetModel", "claudeHaikuModel", "claudeFableModel", "claudeSmallFastModel", "claudeSubagentModel", "subagentModel"] {
        let mut s_opts = opts.clone();
        s_opts.insert(slot.into(), "anthropic/claude-sonnet-4-5".into());
        let err = validate_commandcode_profile(Some("deepseek/deepseek-v4.1-flash"), &s_opts).unwrap_err();
        assert_eq!(err.message, CC_MSG, "slot {slot} must be rejected");
    }

    let mut non_cc = HashMap::new();
    non_cc.insert("presetId".into(), "custom".into());
    assert!(validate_commandcode_profile(Some("claude-sonnet-4-5"), &non_cc).is_ok());
}

#[test]
fn i642_validate_commandcode_runtime_rejects_claude_models() {
    let (_tmp, state) = make_state();
    let mut opts = HashMap::new();
    opts.insert("presetId".into(), "commandcode".into());
    let payload = SecretPayload {
        api_key: Some("user_abc".into()),
        base_url: Some("https://api.commandcode.ai/provider".into()),
        model: Some("deepseek/deepseek-v4.1-flash".into()),
        provider_options: opts,
        ..Default::default()
    };
    let row = ProfileRow {
        summary: ProfileSummary {
            id: "cc-1".into(),
            agent: AgentKind::Claude,
            name: "CC".into(),
            auth_kind: AuthKind::ApiKey,
            credential_hint: None,
            base_url: Some("https://api.commandcode.ai/provider".into()),
            model: Some("deepseek/deepseek-v4.1-flash".into()),
            tags: vec![],
            notes: None,
            is_active_default: false,
            last_check_status: None,
            last_check_message: None,
            last_checked_at: None,
            created_at: "2026-01-01T00:00:00Z".into(),
            updated_at: "2026-01-01T00:00:00Z".into(),
            quota: None,
            runtime_settings: None,
            cached_models: None,
            is_host_default: None,
            host_api_remnants: None,
            pi_provider_id: None,
            pi_live_enabled: None,
        },
        encrypted_payload: state.crypto.encrypt_json(&payload).unwrap().into_bytes(),
    };
    let mut bad = ProfileRuntimeSettings::default();
    bad.default_model = Some("anthropic/claude-opus-4".into());
    let err = validate_commandcode_runtime(&state, &row, &bad).unwrap_err();
    assert_eq!(err.status, StatusCode::BAD_REQUEST);
    assert_eq!(err.message, CC_MSG);

    let mut ok = ProfileRuntimeSettings::default();
    ok.default_model = Some("deepseek/deepseek-v4.1-flash".into());
    assert!(validate_commandcode_runtime(&state, &row, &ok).is_ok());
}

#[test]
fn i642_claude_apply_runtime_settings_fills_all_slots_for_commandcode() {
    let tmp = TempDir::new().unwrap();
    let settings_path = tmp.path().join("settings.json");
    std::fs::write(&settings_path, r#"{"env":{"ANTHROPIC_BASE_URL":"https://api.commandcode.ai/provider","ANTHROPIC_DEFAULT_OPUS_MODEL":"anthropic/claude-opus-4"}}"#).unwrap();
    let ctx = RuntimeApplyContext {
        is_third_party_api: true,
        provider_id: Some("commandcode".into()),
        ..Default::default()
    };
    let settings = ProfileRuntimeSettings {
        default_model: Some("deepseek/deepseek-v4.1-flash".into()),
        ..Default::default()
    };
    let wrote = ClaudeProvider::apply_runtime_settings_to_file(&settings_path, &settings, &ctx).unwrap();
    assert!(wrote);
    let val: Value = serde_json::from_slice(&std::fs::read(&settings_path).unwrap()).unwrap();
    let env = val["env"].as_object().unwrap();
    for k in [
        "ANTHROPIC_MODEL",
        "ANTHROPIC_DEFAULT_OPUS_MODEL",
        "ANTHROPIC_DEFAULT_SONNET_MODEL",
        "ANTHROPIC_DEFAULT_HAIKU_MODEL",
        "ANTHROPIC_DEFAULT_FABLE_MODEL",
        "ANTHROPIC_SMALL_FAST_MODEL",
        "CLAUDE_CODE_SUBAGENT_MODEL",
        "ANTHROPIC_DEFAULT_OPUS_MODEL_NAME",
        "ANTHROPIC_DEFAULT_SONNET_MODEL_NAME",
        "ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME",
        "ANTHROPIC_DEFAULT_FABLE_MODEL_NAME",
    ] {
        assert_eq!(env.get(k).and_then(Value::as_str), Some("deepseek/deepseek-v4.1-flash"), "key {k} must be filled");
    }
}
