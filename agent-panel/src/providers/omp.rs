use super::pi::{
    apply_runtime_settings_to_settings_path, check_pi_style_payload, extract_hint_from_auth_bytes,
    merge_auth_json, merge_models_json, merge_settings_json, resolve_provider_and_api,
    AUTH_FILE_KEY, MODELS_FILE_KEY, SETTINGS_FILE_KEY,
};
use super::{encode_snapshot_bytes, write_snapshot_file, AgentProvider, RuntimeApplyContext};
use crate::backup::atomic_write_file;
use crate::models::{ProfileCheckResult, ProfileRuntimeSettings, SecretPayload};
use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

pub const MODELS_YML_KEY: &str = "models.yml";
pub const CONFIG_YML_KEY: &str = "config.yml";

pub struct OmpProvider;

impl AgentProvider for OmpProvider {
    fn capture_live(&self, user_home: &Path) -> Result<(SecretPayload, String)> {
        let dir = user_home.join(".omp").join("agent");
        let mut payload = SecretPayload::default();
        let mut hints = Vec::new();

        for (key, name) in [
            (AUTH_FILE_KEY, "auth.json"),
            (MODELS_FILE_KEY, "models.json"),
            (MODELS_YML_KEY, "models.yml"),
            (CONFIG_YML_KEY, "config.yml"),
            (SETTINGS_FILE_KEY, "settings.json"),
        ] {
            let path = dir.join(name);
            if path.exists() {
                let bytes = fs::read(&path)
                    .with_context(|| format!("failed to read {}", path.display()))?;
                if key == AUTH_FILE_KEY {
                    if let Some(h) = extract_hint_from_auth_bytes(&bytes) {
                        hints.push(h);
                    }
                }
                payload
                    .files
                    .insert(key.to_string(), encode_snapshot_bytes(&bytes));
            }
        }

        if payload.files.is_empty() {
            bail!("未在本机检测到 Oh My Pi (omp) 登录态或配置（~/.omp/agent/）");
        }

        let hint = if hints.is_empty() {
            "OMP Agent Snapshot".to_string()
        } else {
            hints.join(" · ")
        };
        Ok((payload, hint))
    }

    fn backup_targets(&self, user_home: &Path) -> Vec<PathBuf> {
        let dir = user_home.join(".omp").join("agent");
        vec![
            dir.join("auth.json"),
            dir.join("models.json"),
            dir.join("models.yml"),
            dir.join("config.yml"),
            dir.join("settings.json"),
        ]
    }

    fn apply_to_default(&self, user_home: &Path, payload: &SecretPayload) -> Result<Vec<PathBuf>> {
        let mut touched = Vec::new();
        let dir = user_home.join(".omp").join("agent");
        fs::create_dir_all(&dir).with_context(|| format!("failed to create {}", dir.display()))?;

        let auth_path = dir.join("auth.json");
        if payload.files.contains_key(AUTH_FILE_KEY)
            || payload
                .api_key
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
        {
            let existing = fs::read(&auth_path).ok();
            let merged = merge_auth_json(existing.as_deref(), payload)?;
            atomic_write_file(&auth_path, &merged, true)?;
            touched.push(auth_path);
        }

        let models_path = dir.join("models.json");
        if payload.files.contains_key(MODELS_FILE_KEY)
            || payload
                .api_key
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
        {
            let existing = fs::read(&models_path).ok();
            let merged = merge_models_json(existing.as_deref(), payload)?;
            atomic_write_file(&models_path, &merged, true)?;
            touched.push(models_path);
        }

        let settings_path = dir.join("settings.json");
        let existing_settings = fs::read(&settings_path).ok();
        if let Some(merged_settings) = merge_settings_json(existing_settings.as_deref(), payload)? {
            atomic_write_file(&settings_path, &merged_settings, true)?;
            touched.push(settings_path);
        }

        for (key, filename) in [
            (MODELS_YML_KEY, "models.yml"),
            (CONFIG_YML_KEY, "config.yml"),
        ] {
            if let Some(raw) = payload.files.get(key) {
                let path = dir.join(filename);
                write_snapshot_file(&path, raw, true)?;
                touched.push(path);
            }
        }

        Ok(touched)
    }

    fn prepare_isolated_dir(
        &self,
        instance_dir: &Path,
        user_home: &Path,
        payload: &SecretPayload,
    ) -> Result<HashMap<String, String>> {
        let agent_dir = instance_dir.join("agent");
        fs::create_dir_all(&agent_dir)
            .with_context(|| format!("failed to create {}", agent_dir.display()))?;

        let live_dir = user_home.join(".omp").join("agent");

        if payload.files.contains_key(AUTH_FILE_KEY)
            || payload
                .api_key
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
        {
            let merged_auth = merge_auth_json(None, payload)?;
            atomic_write_file(&agent_dir.join("auth.json"), &merged_auth, true)?;
        }

        if payload.files.contains_key(MODELS_FILE_KEY)
            || payload
                .api_key
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
        {
            let base_models = fs::read(live_dir.join("models.json")).ok();
            let merged_models = merge_models_json(base_models.as_deref(), payload)?;
            atomic_write_file(&agent_dir.join("models.json"), &merged_models, true)?;
        }

        let live_settings = fs::read(live_dir.join("settings.json")).ok();
        if let Some(merged_settings) = merge_settings_json(live_settings.as_deref(), payload)? {
            atomic_write_file(&agent_dir.join("settings.json"), &merged_settings, true)?;
        } else if let Some(bytes) = live_settings {
            let _ = atomic_write_file(&agent_dir.join("settings.json"), &bytes, true);
        }

        for (key, filename) in [
            (MODELS_YML_KEY, "models.yml"),
            (CONFIG_YML_KEY, "config.yml"),
        ] {
            if let Some(raw) = payload.files.get(key) {
                write_snapshot_file(&agent_dir.join(filename), raw, true)?;
            } else if live_dir.join(filename).exists() {
                if let Ok(bytes) = fs::read(live_dir.join(filename)) {
                    let _ = atomic_write_file(&agent_dir.join(filename), &bytes, true);
                }
            }
        }

        let mut env = HashMap::new();
        let dir_str = agent_dir.display().to_string();
        env.insert("PI_CODING_AGENT_DIR".to_string(), dir_str.clone());
        env.insert("PI_CONFIG_DIR".to_string(), dir_str.clone());
        env.insert("OMP_CONFIG_DIR".to_string(), dir_str);
        if let Some(api_key) = payload.api_key.as_deref().filter(|s| !s.trim().is_empty()) {
            let trimmed = api_key.trim().to_string();
            let (_, api) = resolve_provider_and_api(payload);
            if api == "anthropic-messages" {
                env.insert("ANTHROPIC_API_KEY".to_string(), trimmed);
            } else if api == "google-generative-ai" {
                env.insert("GEMINI_API_KEY".to_string(), trimmed);
            } else {
                env.insert("OPENAI_API_KEY".to_string(), trimmed);
            }
        }
        for (k, v) in &payload.extra_env {
            if !k.trim().is_empty() {
                env.insert(k.clone(), v.clone());
            }
        }
        Ok(env)
    }

    fn detect_live_summary(&self, user_home: &Path) -> (bool, String) {
        let dir = user_home.join(".omp").join("agent");
        let auth_path = dir.join("auth.json");
        let mut parts = Vec::new();
        if auth_path.exists() {
            if let Ok(bytes) = fs::read(&auth_path) {
                if let Some(h) = extract_hint_from_auth_bytes(&bytes) {
                    parts.push(h);
                } else {
                    parts.push("auth.json".to_string());
                }
            }
        }
        for f in ["models.json", "models.yml", "config.yml"] {
            if dir.join(f).exists() && parts.is_empty() {
                parts.push(f.to_string());
            }
        }
        if parts.is_empty() {
            (false, "未检测到默认鉴权".to_string())
        } else {
            (true, parts.join(" · "))
        }
    }

    fn check_payload(&self, payload: &SecretPayload) -> ProfileCheckResult {
        if (payload.files.contains_key(MODELS_YML_KEY) || payload.files.contains_key(CONFIG_YML_KEY))
            && !payload.files.contains_key(AUTH_FILE_KEY) && payload.api_key.is_none() {
                let mut details = HashMap::new();
                details.insert("authType".to_string(), "OMP Config Snapshot".to_string());
                return ProfileCheckResult {
                    ok: true,
                    status: "valid".to_string(),
                    message: "OMP YAML 配置快照完整".to_string(),
                    details,
                    checked_at: super::now_iso(),
                };
            }
        check_pi_style_payload("OMP", payload)
    }

    fn apply_runtime_settings_only(
        &self,
        user_home: &Path,
        settings: &ProfileRuntimeSettings,
        ctx: &RuntimeApplyContext,
    ) -> Result<Vec<PathBuf>> {
        // OMP shares Pi's settings.json schema; the pure-config channel writes
        // only `~/.omp/agent/settings.json` and never auth.json / models.json.
        let settings_path = user_home.join(".omp").join("agent").join("settings.json");
        if apply_runtime_settings_to_settings_path(&settings_path, settings, ctx)? {
            Ok(vec![settings_path])
        } else {
            Ok(Vec::new())
        }
    }

    fn apply_runtime_settings_to_isolated_dir(
        &self,
        instance_dir: &Path,
        settings: &ProfileRuntimeSettings,
        ctx: &RuntimeApplyContext,
    ) -> Result<()> {
        let settings_path = instance_dir.join("agent").join("settings.json");
        apply_runtime_settings_to_settings_path(&settings_path, settings, ctx)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use tempfile::tempdir;

    #[test]
    fn omp_apply_and_isolate_sets_pi_and_omp_env() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let payload = SecretPayload {
            api_key: Some("sk-openai-omp-5678".into()),
            base_url: Some("https://api.openai.com/v1".into()),
            model: Some("gpt-4.1".into()),
            extra_env: HashMap::new(),
            files: HashMap::new(),
            ..Default::default()
        };

        let provider = OmpProvider;
        provider.apply_to_default(&home, &payload).unwrap();
        assert!(home.join(".omp/agent/auth.json").exists());
        assert!(home.join(".omp/agent/models.json").exists());

        let inst_dir = tmp.path().join("inst-omp");
        let env = provider
            .prepare_isolated_dir(&inst_dir, &home, &payload)
            .unwrap();
        let expected = inst_dir.join("agent").to_string_lossy().to_string();
        assert_eq!(env.get("PI_CODING_AGENT_DIR"), Some(&expected));
        assert_eq!(env.get("PI_CONFIG_DIR"), Some(&expected));
        assert_eq!(env.get("OMP_CONFIG_DIR"), Some(&expected));
        assert_eq!(
            env.get("OPENAI_API_KEY").map(String::as_str),
            Some("sk-openai-omp-5678")
        );
    }

    #[test]
    fn omp_provider_options_gemini_protocol_and_multi_models() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");

        let mut provider_options = HashMap::new();
        provider_options.insert("piProviderId".into(), "google_custom".into());
        provider_options.insert("piApiProtocol".into(), "google-generative-ai".into());
        provider_options.insert("piExtraModels".into(), "gemini-2.5-flash".into());

        let payload = SecretPayload {
            api_key: Some("AIza-test-omp-99".into()),
            base_url: Some("https://generativelanguage.googleapis.com/v1beta".into()),
            model: Some("gemini-2.5-pro".into()),
            provider_options,
            ..Default::default()
        };

        let provider = OmpProvider;
        provider.apply_to_default(&home, &payload).unwrap();

        let models: Value =
            serde_json::from_str(&fs::read_to_string(home.join(".omp/agent/models.json")).unwrap())
                .unwrap();
        assert_eq!(
            models["providers"]["google_custom"]["api"],
            "google-generative-ai"
        );
        let ids: Vec<&str> = models["providers"]["google_custom"]["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["gemini-2.5-pro", "gemini-2.5-flash"]);

        let inst_dir = tmp.path().join("inst-omp-gem");
        let env = provider
            .prepare_isolated_dir(&inst_dir, &home, &payload)
            .unwrap();
        assert_eq!(
            env.get("GEMINI_API_KEY").map(String::as_str),
            Some("AIza-test-omp-99")
        );
    }

    #[test]
    fn omp_settings_json_defaults_written_for_apply_and_isolated_dir() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let omp_dir = home.join(".omp").join("agent");
        fs::create_dir_all(&omp_dir).unwrap();
        fs::write(omp_dir.join("settings.json"), r#"{"theme":"dark"}"#).unwrap();

        let payload = SecretPayload {
            api_key: Some("sk-deepseek-omp-77".into()),
            base_url: Some("https://api.deepseek.com".into()),
            model: Some("deepseek-flash".into()),
            ..Default::default()
        };

        let provider = OmpProvider;
        provider.apply_to_default(&home, &payload).unwrap();
        let settings: Value =
            serde_json::from_str(&fs::read_to_string(omp_dir.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(settings["theme"], "dark");
        assert_eq!(settings["defaultProvider"], "deepseek");
        assert_eq!(settings["defaultModel"], "deepseek-flash");

        // Isolated dir inherits defaults from the live settings even without a snapshot.
        let inst_dir = tmp.path().join("inst-omp-settings");
        provider
            .prepare_isolated_dir(&inst_dir, &home, &payload)
            .unwrap();
        let isolated: Value = serde_json::from_str(
            &fs::read_to_string(inst_dir.join("agent/settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(isolated["theme"], "dark");
        assert_eq!(isolated["defaultProvider"], "deepseek");
        assert_eq!(isolated["defaultModel"], "deepseek-flash");
    }

    #[test]
    fn omp_inherits_pi_exclusive_and_subagent_capabilities() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let omp_dir = home.join(".omp").join("agent");
        fs::create_dir_all(&omp_dir).unwrap();
        fs::write(
            omp_dir.join("models.json"),
            r#"{"providers":{"zai-coding-cn":{"baseUrl":"https://old.test","apiKey":"stale"}}}"#,
        )
        .unwrap();
        fs::write(
            omp_dir.join("settings.json"),
            r#"{"theme":"dark","subagents":{"defaultThinking":"low","agentOverrides":{"plan":{"model":"x"}}}}"#,
        )
        .unwrap();

        let mut provider_options = HashMap::new();
        provider_options.insert("piExclusiveProvider".into(), "true".into());
        provider_options.insert("piSubagentModel".into(), "zhipu/glm-5.3-flash".into());
        let payload = SecretPayload {
            api_key: Some("sk-omp-excl-9090".into()),
            base_url: Some("https://api.moonshot.cn/v1".into()),
            model: Some("kimi-k3".into()),
            provider_options,
            ..Default::default()
        };

        OmpProvider.apply_to_default(&home, &payload).unwrap();

        let models: Value =
            serde_json::from_str(&fs::read_to_string(omp_dir.join("models.json")).unwrap())
                .unwrap();
        let providers = models["providers"].as_object().unwrap();
        assert_eq!(providers.len(), 1);
        assert!(providers.contains_key("moonshotai-cn"));

        let settings: Value =
            serde_json::from_str(&fs::read_to_string(omp_dir.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(settings["subagents"]["defaultModel"], "glm-5.3-flash");
        assert!(settings["subagents"].get("defaultProvider").is_none());
        assert_eq!(settings["subagents"]["defaultThinking"], "low");
        assert_eq!(settings["subagents"]["agentOverrides"]["plan"]["model"], "x");
        assert_eq!(settings["defaultProvider"], "moonshotai-cn");

        // Isolated dir inherits the same exclusive + subagent merged state.
        let inst_dir = tmp.path().join("inst-omp-s2");
        OmpProvider
            .prepare_isolated_dir(&inst_dir, &home, &payload)
            .unwrap();
        let iso_models: Value = serde_json::from_str(
            &fs::read_to_string(inst_dir.join("agent/models.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(iso_models["providers"].as_object().unwrap().len(), 1);
        let iso_settings: Value = serde_json::from_str(
            &fs::read_to_string(inst_dir.join("agent/settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(iso_settings["subagents"]["defaultModel"], "glm-5.3-flash");
    }

    #[test]
    fn omp_runtime_settings_only_never_touches_auth_or_models() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let omp_dir = home.join(".omp").join("agent");
        fs::create_dir_all(&omp_dir).unwrap();
        fs::write(omp_dir.join("auth.json"), r#"{"deepseek":{"key":"sk-secret-omp-1"}}"#).unwrap();
        fs::write(omp_dir.join("models.json"), r#"{"providers":{"deepseek":{}}}"#).unwrap();
        fs::write(omp_dir.join("settings.json"), r#"{"theme":"dark"}"#).unwrap();
        let stamp = |p: &Path| {
            let bytes = fs::read(p).unwrap_or_default();
            let mtime = fs::metadata(p).ok().and_then(|m| m.modified().ok());
            (bytes, mtime)
        };
        let auth_before = stamp(&omp_dir.join("auth.json"));
        let models_before = stamp(&omp_dir.join("models.json"));

        let settings = ProfileRuntimeSettings {
            default_thinking_level: Some("high".into()),
            subagent_model: Some("deepseek-chat".into()),
            auto_compact_enabled: Some(true),
            ..Default::default()
        };
        let ctx = RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: Some("deepseek".into()),
            model_windows: HashMap::new(),
            ..Default::default()
        };
        let touched = OmpProvider
            .apply_runtime_settings_only(&home, &settings, &ctx)
            .unwrap();
        assert_eq!(touched, vec![omp_dir.join("settings.json")]);

        let val: Value = serde_json::from_str(
            &fs::read_to_string(omp_dir.join("settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(val["theme"], "dark");
        assert_eq!(val["defaultThinkingLevel"], "high");
        assert_eq!(val["subagents"]["defaultModel"], "deepseek-chat");
        assert!(val["subagents"].get("defaultProvider").is_none());
        assert_eq!(val["compaction"]["enabled"], true);

        // AT2 red line: credential/catalog files stay byte- and mtime-identical.
        let auth_after = stamp(&omp_dir.join("auth.json"));
        assert_eq!(auth_before, auth_after);
        let models_after = stamp(&omp_dir.join("models.json"));
        assert_eq!(models_before, models_after);
    }

    #[test]
    fn omp_runtime_settings_isolated_dir_uses_pi_channel() {
        let tmp = tempdir().unwrap();
        let inst_dir = tmp.path().join("inst-omp-rt");
        let ctx = RuntimeApplyContext {
            is_third_party_api: false,
            provider_id: None,
            model_windows: HashMap::new(),
            ..Default::default()
        };
        OmpProvider
            .apply_runtime_settings_to_isolated_dir(
                &inst_dir,
                &ProfileRuntimeSettings {
                    subagent_thinking_level: Some("high".into()),
                    ..Default::default()
                },
                &ctx,
            )
            .unwrap();
        let val: Value = serde_json::from_str(
            &fs::read_to_string(inst_dir.join("agent/settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(val["subagents"]["defaultThinking"], "high");
        assert_eq!(val["subagents"]["agentOverrides"]["scout"]["thinking"], "high");
        assert!(!inst_dir.join("agent/auth.json").exists());
    }

    #[test]
    fn omp_models_and_settings_mode_0600_via_apply_channel() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let payload = SecretPayload {
            api_key: Some("sk-omp-mode-6000".into()),
            base_url: Some("https://api.openai.com/v1".into()),
            model: Some("gpt-4.1".into()),
            ..Default::default()
        };
        OmpProvider.apply_to_default(&home, &payload).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for name in ["models.json", "auth.json", "settings.json"] {
                let path = home.join(".omp/agent").join(name);
                assert_eq!(
                    fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                    0o600,
                    "{name}"
                );
            }
        }
    }
}
