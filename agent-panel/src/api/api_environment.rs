//! 阶段 137 S2（T576 / I-288）：API 专用环境挂载记录接口（claude / codex）。
//!
//! 统一规则：切换挂载、改模型/思考等级/运行设置、换 key、改地址、删除条目，
//! 一律下次启动的会话生效，已在运行的会话不受影响；「重启会话」算下次启动。
//! 本模块只写 `api_environment` 表：不写任何 CLI 目录、不动默认指针、不动
//! `is_active_default`，与 `activate_profile` 互不相干。`test-full-copy`
//! 测试卡不参与（不自动挂载、`mount` 返回 400）。

use super::{ApiError, AppState};
use crate::models::{AgentKind, AuthKind, ProfileSummary};
use axum::{
    extract::{Path, State},
    Json,
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::str::FromStr;

pub(crate) fn is_api_environment_agent(agent: AgentKind) -> bool {
    matches!(agent, AgentKind::Claude | AgentKind::Codex)
}

pub(crate) fn is_test_full_copy_summary(summary: &ProfileSummary) -> bool {
    summary
        .tags
        .iter()
        .any(|t| t == crate::providers::TEST_FULL_COPY_TAG)
}

#[allow(dead_code)]
pub(crate) fn is_test_full_copy_profile(row: &crate::db::ProfileRow) -> bool {
    is_test_full_copy_summary(&row.summary)
}

/// 挂载资格：`claude`/`codex` 的非 `test-full-copy` `ApiKey` 卡。
pub(crate) fn api_environment_eligible(
    agent: AgentKind,
    auth_kind: AuthKind,
    tags: &[String],
) -> bool {
    is_api_environment_agent(agent)
        && auth_kind == AuthKind::ApiKey
        && !tags
            .iter()
            .any(|t| t == crate::providers::TEST_FULL_COPY_TAG)
}

/// 首条自动挂载（新建卡时）：该 agent 当前无挂载记录（悬空记录按无挂载）
/// 时把新卡设为挂载条目；已有挂载绝不覆盖。失败仅静默忽略（新建卡本身
/// 已成功落盘，挂载只是便捷联动）。
pub(crate) fn try_auto_mount_first_api_card(
    state: &AppState,
    agent: AgentKind,
    profile_id: &str,
    auth_kind: AuthKind,
    tags: &[String],
) {
    if !api_environment_eligible(agent, auth_kind, tags) {
        return;
    }
    if let Ok(Some(_)) = state.db.get_api_environment(agent.as_str()) {
        return;
    }
    let _ = state
        .db
        .set_api_environment(agent.as_str(), profile_id, &Utc::now().to_rfc3339());
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiEnvironmentSessionEntry {
    pub name: String,
    pub terminal_id: String,
    pub profile_id: String,
    pub profile_name: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiEnvironmentResponse {
    pub agent: String,
    pub mounted_profile_id: Option<String>,
    pub mounted_name: Option<String>,
    pub sessions: Vec<ApiEnvironmentSessionEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MountApiEnvironmentRequest {
    pub profile_id: String,
}

fn parse_api_environment_agent(raw: &str) -> Result<AgentKind, ApiError> {
    let agent = AgentKind::from_str(raw)
        .map_err(|e| ApiError::bad_request(format!("无效的 agent 参数: {e}")))?;
    if !is_api_environment_agent(agent) {
        return Err(ApiError::bad_request(format!(
            "API 专用环境仅支持 claude / codex，agent {raw} 不支持"
        )));
    }
    Ok(agent)
}

/// 正在运行且绑定该 agent API 卡的会话（仅用于前端提示）。数据源取并集：
/// DB 实例记录（`instances` 表）与 herdr 活终端（按地址/名称对齐）；herdr
/// 不可用或无活终端时回落 DB 记录。`test-full-copy` 会话不参与。
async fn collect_api_environment_sessions(
    state: &AppState,
    agent: AgentKind,
) -> Vec<ApiEnvironmentSessionEntry> {
    let agent_str = agent.as_str();
    // 先圈定符合资格的 API 卡集合（profile_id -> name），非 API / 跨 agent /
    // test-full-copy 一律排除。
    let mut eligible: BTreeMap<String, String> = BTreeMap::new();
    if let Ok(profiles) = state.db.list_profiles(Some(agent)) {
        for profile in profiles {
            if api_environment_eligible(agent, profile.auth_kind, &profile.tags) {
                eligible.insert(profile.id.clone(), profile.name.clone());
            }
        }
    }
    if eligible.is_empty() {
        return Vec::new();
    }

    let terminals = state.herdr.list_terminals(true).await.ok();
    let live_terminals: Vec<crate::herdr::HerdrTerminal> = terminals
        .unwrap_or_default()
        .into_iter()
        .filter(|term| term.state.eq_ignore_ascii_case("live"))
        .collect();
    if !live_terminals.is_empty() {
        let _ = crate::api::instances::reconcile_rotated_instances(&state.db, &live_terminals);
    }

    let db_records: Vec<crate::models::StoredInstanceRecord> = state
        .db
        .list_instances()
        .unwrap_or_default()
        .into_iter()
        .filter(|rec| rec.agent == agent && eligible.contains_key(&rec.profile_id))
        .collect();

    let mut out: Vec<ApiEnvironmentSessionEntry> = Vec::new();
    let mut seen_terminal_ids: Vec<String> = Vec::new();
    let mut seen_names: Vec<String> = Vec::new();

    let push_entry = |out: &mut Vec<ApiEnvironmentSessionEntry>,
                      seen_terminal_ids: &mut Vec<String>,
                      seen_names: &mut Vec<String>,
                      entry: ApiEnvironmentSessionEntry| {
        if seen_terminal_ids.contains(&entry.terminal_id) || seen_names.contains(&entry.name) {
            return;
        }
        seen_terminal_ids.push(entry.terminal_id.clone());
        seen_names.push(entry.name.clone());
        out.push(entry);
    };

    // 1) 活终端（标签/MySQL 绑定优先，DB 记录兜底对齐）。
    for term in &live_terminals {
        let db_rec = db_records.iter().find(|rec| {
            rec.herdr_address.as_deref() == Some(term.address.as_str())
                || term.name.as_deref() == Some(rec.name.as_str())
        });
        let label_agent = term
            .labels
            .get("agent_panel.agent")
            .and_then(|s| AgentKind::from_str(s).ok());
        let term_agent = label_agent
            .or_else(|| db_rec.map(|r| r.agent))
            .or_else(|| {
                term.argv
                    .first()
                    .and_then(|bin| {
                        std::path::Path::new(bin)
                            .file_name()
                            .and_then(|n| n.to_str())
                            .and_then(|n| AgentKind::from_str(n).ok())
                    })
            })
            .or_else(|| term.foreground_argv().first().and_then(|bin| {
                std::path::Path::new(bin)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .and_then(|n| AgentKind::from_str(n).ok())
            }));
        if term_agent != Some(agent) {
            continue;
        }
        let profile_id = term
            .labels
            .get("agent_panel.profile_id")
            .cloned()
            .or_else(|| db_rec.map(|r| r.profile_id.clone()));
        let Some(profile_id) = profile_id else {
            continue;
        };
        let Some(profile_name) = eligible.get(&profile_id).cloned() else {
            continue;
        };
        // 空闲壳不是运行中的 CLI 会话；但无前台信息的活终端按绑定计入。
        let fg = term.foreground_argv();
        let is_shell_only = !fg.is_empty()
            && crate::api::instances::is_shell_binary(&fg)
            && term.foreground_pid().is_some()
            && term.foreground_pid() == term.pid
            && !crate::api::instances::is_shell_command_wrapper(&fg);
        if is_shell_only {
            continue;
        }
        let name = term
            .name
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| db_rec.map(|r| r.name.clone()))
            .unwrap_or_else(|| term.address.clone());
        push_entry(
            &mut out,
            &mut seen_terminal_ids,
            &mut seen_names,
            ApiEnvironmentSessionEntry {
                name,
                terminal_id: term.address.clone(),
                profile_id,
                profile_name,
            },
        );
    }

    // 2) DB 实例记录：herdr 无活终端时直接计入；herdr 有活终端列表时仅计入
    // 能与活终端按地址/名称对齐的记录（避免把已结束会话误报为运行中）。
    let has_live_terminals = !live_terminals.is_empty();
    for rec in &db_records {
        let profile_name = eligible.get(&rec.profile_id).cloned().unwrap_or_default();
        let terminal_id = rec
            .herdr_address
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| rec.name.clone());
        if has_live_terminals {
            let aligned = live_terminals.iter().any(|term| {
                term.address == terminal_id
                    || rec.herdr_address.as_deref() == Some(term.address.as_str())
                    || term.name.as_deref() == Some(rec.name.as_str())
            });
            if !aligned {
                continue;
            }
        }
        push_entry(
            &mut out,
            &mut seen_terminal_ids,
            &mut seen_names,
            ApiEnvironmentSessionEntry {
                name: rec.name.clone(),
                terminal_id,
                profile_id: rec.profile_id.clone(),
                profile_name,
            },
        );
    }

    let _ = agent_str;
    out
}

fn shared_api_dir_missing_core_files(agent: AgentKind, dir: &std::path::Path) -> bool {
    match agent {
        AgentKind::Claude => !dir.join("settings.json").is_file(),
        AgentKind::Codex => !dir.join("auth.json").is_file() || !dir.join("config.toml").is_file(),
        _ => false,
    }
}

async fn build_api_environment_response(
    state: &AppState,
    agent: AgentKind,
) -> Result<ApiEnvironmentResponse, ApiError> {
    let mounted_profile_id = state.db.get_api_environment(agent.as_str())?;
    let mounted_row = match mounted_profile_id.as_deref() {
        Some(pid) => state.db.get_profile(pid)?,
        None => None,
    };
    // Stage 166 (M1-1): 若已挂载但 account-api/ 核心配置缺失，幂等补写一次。
    if let Some(ref row) = mounted_row {
        let shared_dir = state.config.agent_api_shared_dir(agent);
        if shared_api_dir_missing_core_files(agent, &shared_dir)
            && !row.encrypted_payload.is_empty()
        {
            if let Err(err) =
                crate::api::profiles::sync_shared_api_replica_for_row(state, row).await
            {
                tracing::warn!(
                    agent = %agent,
                    profile_id = %row.summary.id,
                    error = ?err,
                    "failed to self-heal missing account-api/ replica on get_api_environment"
                );
            }
        }
    }
    let mounted_name = mounted_row.as_ref().map(|row| row.summary.name.clone());
    // 悬空记录（profile 已删）按未挂载处理：mounted_name 为 null 时
    // mounted_profile_id 也应为 null（get_api_environment 已做此兜底，
    // 这里再防御一次）。
    let (mounted_profile_id, mounted_name) = if mounted_name.is_none() {
        (None, None)
    } else {
        (mounted_profile_id, mounted_name)
    };
    let sessions = collect_api_environment_sessions(state, agent).await;
    Ok(ApiEnvironmentResponse {
        agent: agent.as_str().to_string(),
        mounted_profile_id,
        mounted_name,
        sessions,
    })
}

/// `GET /api/v1/agents/{agent}/api-environment`
pub async fn get_api_environment(
    State(state): State<AppState>,
    Path(agent_raw): Path<String>,
) -> Result<Json<ApiEnvironmentResponse>, ApiError> {
    let agent = parse_api_environment_agent(&agent_raw)?;
    Ok(Json(build_api_environment_response(&state, agent).await?))
}

/// `POST /api/v1/agents/{agent}/api-environment/mount`
/// 请求体 `{ "profileId": string }`（无 `force`、不拦截在运行会话）；
/// 只写挂载表，返回与 `GET` 相同 JSON。
pub async fn mount_api_environment(
    State(state): State<AppState>,
    Path(agent_raw): Path<String>,
    Json(req): Json<MountApiEnvironmentRequest>,
) -> Result<Json<ApiEnvironmentResponse>, ApiError> {
    let agent = parse_api_environment_agent(&agent_raw)?;
    let profile_id = req.profile_id.trim().to_string();
    if profile_id.is_empty() {
        return Err(ApiError::bad_request("profileId 不能为空"));
    }
    let row = state
        .db
        .get_profile(&profile_id)?
        .ok_or_else(|| ApiError::not_found(format!("profile {profile_id} not found")))?;
    if row.summary.agent != agent {
        return Err(ApiError::bad_request(format!(
            "Profile '{}' 属于 {}，与挂载目标 agent {} 不匹配",
            row.summary.name, row.summary.agent, agent
        )));
    }
    if row.summary.auth_kind != AuthKind::ApiKey {
        return Err(ApiError::bad_request(
            "仅 ApiKey 卡可挂载到 API 专用环境",
        ));
    }
    if is_test_full_copy_summary(&row.summary) {
        return Err(ApiError::bad_request(
            "test-full-copy 测试卡不参与 API 专用环境挂载",
        ));
    }
    state
        .db
        .set_api_environment(agent.as_str(), &profile_id, &Utc::now().to_rfc3339())?;
    // Stage 166 (M1-1): 挂载立即原子写入 <data_dir>/<agent>-accounts/account-api/，
    // 并刷新 env_models / env_providers 与 rotate-capabilities.json。
    crate::api::profiles::sync_shared_api_replica_for_row(&state, &row).await?;
    let _ = crate::api::system::refresh_env_for_profile(&state, agent, &profile_id).await;
    if let Err(err) = crate::api::system::write_rotate_capabilities_snapshot(&state) {
        tracing::warn!(
            agent = %agent,
            profile_id = %profile_id,
            error = %err,
            "failed to refresh rotate-capabilities snapshot after mount_api_environment"
        );
    }
    Ok(Json(build_api_environment_response(&state, agent).await?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;
    use crate::crypto::CryptoService;
    use crate::db::{Db, ProfileRow};
    use crate::herdr::HerdrClient;
    use crate::models::ProfileSummary;
    use crate::oauth::OAuthManager;
    use axum::http::StatusCode;
    use tempfile::tempdir;

    fn test_state(tmp: &std::path::Path) -> AppState {
        let home = tmp.join("home");
        let data = tmp.join("data");
        std::fs::create_dir_all(&home).unwrap();
        let cfg = AppConfig::resolve(
            Some(data),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            None,
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();
        let herdr = HerdrClient::with_socket(home, tmp.join("missing.sock"));
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        AppState {
            config: cfg,
            db,
            crypto,
            herdr,
            oauth,
        }
    }

    fn insert_profile(
        state: &AppState,
        agent: AgentKind,
        auth_kind: AuthKind,
        tags: Vec<String>,
    ) -> String {
        let id = uuid::Uuid::new_v4().to_string();
        let now = Utc::now().to_rfc3339();
        let summary = ProfileSummary {
            id: id.clone(),
            agent,
            name: format!("卡-{id}"),
            auth_kind,
            base_url: None,
            model: None,
            credential_hint: None,
            tags,
            notes: None,
            is_active_default: false,
            created_at: now.clone(),
            updated_at: now,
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
        };
        state
            .db
            .insert_profile(&ProfileRow {
                summary,
                encrypted_payload: {
                    let payload = crate::models::SecretPayload {
                        api_key: Some("sk-ant-test-mount-key-123456".to_string()),
                        base_url: Some("https://api.example.com".to_string()),
                        model: Some(match agent {
                            AgentKind::Codex => "gpt-5.4".to_string(),
                            _ => "claude-sonnet-4-6".to_string(),
                        }),
                        ..Default::default()
                    };
                    state
                        .crypto
                        .encrypt(&serde_json::to_vec(&payload).unwrap())
                        .unwrap()
                        .into_bytes()
                },
            })
            .unwrap();
        id
    }

    #[tokio::test]
    async fn api_environment_mount_crud_and_guards() {
        let tmp = tempdir().unwrap();
        let state = test_state(tmp.path());
        let api_id = insert_profile(&state, AgentKind::Claude, AuthKind::ApiKey, vec![]);
        let oauth_id = insert_profile(&state, AgentKind::Claude, AuthKind::OAuth, vec![]);
        let test_id = insert_profile(
            &state,
            AgentKind::Claude,
            AuthKind::ApiKey,
            vec!["test-full-copy".to_string()],
        );
        let codex_id = insert_profile(&state, AgentKind::Codex, AuthKind::ApiKey, vec![]);

        // GET 未挂载：null / null / 空 sessions。
        let Json(resp) = get_api_environment(State(state.clone()), Path("claude".into()))
            .await
            .unwrap();
        assert_eq!(resp.agent, "claude");
        assert_eq!(resp.mounted_profile_id, None);
        assert_eq!(resp.mounted_name, None);
        assert!(resp.sessions.is_empty());

        // 其余 agent 400。
        let err = get_api_environment(State(state.clone()), Path("kimi".into()))
            .await
            .unwrap_err();
        assert_eq!(err.status, StatusCode::BAD_REQUEST);

        // mount 成功：只写挂载表，不动默认指针。
        let Json(resp) = mount_api_environment(
            State(state.clone()),
            Path("claude".into()),
            Json(MountApiEnvironmentRequest {
                profile_id: api_id.clone(),
            }),
        )
        .await
        .unwrap();
        assert_eq!(resp.mounted_profile_id.as_deref(), Some(api_id.as_str()));
        assert!(resp.mounted_name.is_some());
        assert!(state
            .db
            .get_active_default(AgentKind::Claude)
            .unwrap()
            .is_none());

        // 非 ApiKey 400；test-full-copy 400；跨 agent 400；不存在 404。
        for (agent, pid, want) in [
            ("claude", oauth_id.as_str(), StatusCode::BAD_REQUEST),
            ("claude", test_id.as_str(), StatusCode::BAD_REQUEST),
            ("claude", codex_id.as_str(), StatusCode::BAD_REQUEST),
            ("claude", "missing-id", StatusCode::NOT_FOUND),
        ] {
            let err = mount_api_environment(
                State(state.clone()),
                Path(agent.into()),
                Json(MountApiEnvironmentRequest {
                    profile_id: pid.to_string(),
                }),
            )
            .await
            .unwrap_err();
            assert_eq!(err.status, want, "mount {pid} must be {want}");
        }
        // 非 claude/codex 400。
        let err = mount_api_environment(
            State(state.clone()),
            Path("kimi".into()),
            Json(MountApiEnvironmentRequest {
                profile_id: api_id.clone(),
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(err.status, StatusCode::BAD_REQUEST);

        // 删卡同事务清挂载（C597 #3）。
        assert!(state.db.delete_profile(&api_id).unwrap());
        assert_eq!(state.db.get_api_environment("claude").unwrap(), None);

        // 首条自动挂载：无挂载时设置、已有挂载不覆盖。
        try_auto_mount_first_api_card(
            &state,
            AgentKind::Codex,
            &codex_id,
            AuthKind::ApiKey,
            &[],
        );
        assert_eq!(
            state.db.get_api_environment("codex").unwrap().as_deref(),
            Some(codex_id.as_str())
        );
        let codex2 = insert_profile(&state, AgentKind::Codex, AuthKind::ApiKey, vec![]);
        try_auto_mount_first_api_card(
            &state,
            AgentKind::Codex,
            &codex2,
            AuthKind::ApiKey,
            &[],
        );
        assert_eq!(
            state.db.get_api_environment("codex").unwrap().as_deref(),
            Some(codex_id.as_str()),
            "首条自动挂载不得覆盖已有挂载"
        );
        // test-full-copy 不自动挂载。
        try_auto_mount_first_api_card(
            &state,
            AgentKind::Claude,
            &test_id,
            AuthKind::ApiKey,
            &["test-full-copy".to_string()],
        );
        assert_eq!(state.db.get_api_environment("claude").unwrap(), None);

        // clear 已挂载后可重新挂载其它卡。
        assert!(state.db.clear_api_environment("codex").unwrap());
        assert_eq!(state.db.get_api_environment("codex").unwrap(), None);
    }

    #[tokio::test]
    async fn stage166_t1_mount_immediately_syncs_account_api_env_models_and_rotate_snapshot() {
        let tmp = tempdir().unwrap();
        let state = test_state(tmp.path());
        let claude_id = insert_profile(&state, AgentKind::Claude, AuthKind::ApiKey, vec![]);
        let codex_id = insert_profile(&state, AgentKind::Codex, AuthKind::ApiKey, vec![]);

        // Mount Claude API card -> immediately writes claude-accounts/account-api/settings.json,
        // env_models, env_providers, and rotate-capabilities.json.
        let Json(resp) = mount_api_environment(
            State(state.clone()),
            Path("claude".into()),
            Json(MountApiEnvironmentRequest {
                profile_id: claude_id.clone(),
            }),
        )
        .await
        .unwrap();
        assert_eq!(resp.mounted_profile_id.as_deref(), Some(claude_id.as_str()));
        let claude_api_dir = state.config.agent_api_shared_dir(AgentKind::Claude);
        let claude_settings = std::fs::read_to_string(claude_api_dir.join("settings.json")).unwrap();
        assert!(claude_settings.contains("claude-sonnet-4-6"), "{claude_settings}");
        let claude_env = state.db.get_env_model("claude", &claude_id).unwrap().expect("claude env_models row");
        assert_eq!(claude_env.env_dir, claude_api_dir.display().to_string());
        assert_eq!(claude_env.source_kind, "panel_api");
        assert!(state.config.data_dir.join("rotate-capabilities.json").is_file());

        // Mount Codex API card -> immediately writes codex-accounts/account-api/{auth.json,config.toml}
        let Json(resp_codex) = mount_api_environment(
            State(state.clone()),
            Path("codex".into()),
            Json(MountApiEnvironmentRequest {
                profile_id: codex_id.clone(),
            }),
        )
        .await
        .unwrap();
        assert_eq!(resp_codex.mounted_profile_id.as_deref(), Some(codex_id.as_str()));
        let codex_api_dir = state.config.agent_api_shared_dir(AgentKind::Codex);
        assert!(codex_api_dir.join("auth.json").is_file());
        assert!(codex_api_dir.join("config.toml").is_file());
        let codex_env = state.db.get_env_model("codex", &codex_id).unwrap().expect("codex env_models row");
        assert_eq!(codex_env.env_dir, codex_api_dir.display().to_string());
        assert_eq!(codex_env.source_kind, "panel_api");

        // Self-heal on GET if account-api/settings.json was removed externally.
        std::fs::remove_file(claude_api_dir.join("settings.json")).unwrap();
        let Json(_) = get_api_environment(State(state.clone()), Path("claude".into()))
            .await
            .unwrap();
        assert!(claude_api_dir.join("settings.json").is_file());
    }
}
