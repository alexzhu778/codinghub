use super::*;


#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AgyRestartHomeMode {
    Isolated,
    Host,
}

/// B5-06: the host `DBUS_SESSION_BUS_ADDRESS` value is the concrete
/// `unix:path=<XDG_RUNTIME_DIR>/bus`, injected only when the runtime dir is
/// non-empty. An explicit `XDG_RUNTIME_DIR` entry in `pane_env` wins (an
/// empty entry suppresses injection); otherwise the process environment is
/// consulted.
pub(super) fn host_dbus_session_bus_value(pane_env: &[(String, String)]) -> Option<String> {
    let xdg = match pane_env.iter().find(|(k, _)| k == "XDG_RUNTIME_DIR") {
        Some((_, v)) => v.clone(),
        None => std::env::var("XDG_RUNTIME_DIR").unwrap_or_default(),
    };
    let trimmed = xdg.trim();
    (!trimmed.is_empty()).then(|| format!("unix:path={trimmed}/bus"))
}

/// Double-quote a shell assignment value: backslash-escapes the characters
/// that stay special inside double quotes (`"`, `\`, `$`, backtick) so a
/// value containing spaces or expansions can never break the command line.
pub(super) fn shell_double_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        if matches!(c, '"' | '\\' | '$' | '`') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// I-231 / T442：`agy` 重启时按 `codinghub.agy_home`（或前台进程 HOME）恢复原账号。
/// 隔离副号目录与宿主原生目录走不同 env 前缀，与 `scripts/rotate.mjs` 的
/// `AGY_SUB_ENV_PREFIX` / `AGY_HOST_ENV_PREFIX` 保持语义一致。
pub(super) fn apply_antigravity_restart_home_env(
    agent: AgentKind,
    preserved_home: Option<&FsPath>,
    user_home: &FsPath,
    pane_env: &mut Vec<(String, String)>,
) -> Option<AgyRestartHomeMode> {
    if agent != AgentKind::Antigravity {
        return None;
    }
    let preserved = preserved_home?;
    let canonical_preserved =
        std::fs::canonicalize(preserved).unwrap_or_else(|_| preserved.to_path_buf());
    let canonical_user =
        std::fs::canonicalize(user_home).unwrap_or_else(|_| user_home.to_path_buf());
    let mode = if canonical_preserved == canonical_user {
        AgyRestartHomeMode::Host
    } else {
        AgyRestartHomeMode::Isolated
    };

    // 先清掉可能从父进程/邮局注入继承的同名键，确保最终 env 中每个键唯一。
    const REPLACED_KEYS: &[&str] = &[
        "HOME",
        "AGY_SHIM_BYPASS",
        "AGY_CLI_FORCE_FILE_TOKEN_STORAGE",
        "DBUS_SESSION_BUS_ADDRESS",
        "AGY_CLI_DISABLE_AUTO_UPDATE",
        "SSH_CONNECTION",
        "SSH_CLIENT",
        "SSH_TTY",
    ];
    pane_env.retain(|(key, _)| !REPLACED_KEYS.contains(&key.as_str()));

    match mode {
        AgyRestartHomeMode::Isolated => {
            pane_env.push(("HOME".to_string(), preserved.display().to_string()));
            pane_env.push(("AGY_SHIM_BYPASS".to_string(), "1".to_string()));
            pane_env.push((
                "AGY_CLI_FORCE_FILE_TOKEN_STORAGE".to_string(),
                "1".to_string(),
            ));
            pane_env.push((
                "DBUS_SESSION_BUS_ADDRESS".to_string(),
                "disabled:".to_string(),
            ));
            pane_env.push((
                "AGY_CLI_DISABLE_AUTO_UPDATE".to_string(),
                "true".to_string(),
            ));
            // I-188：隔离副号重启同样剥掉 ssh 会话变量。
            for key in ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"] {
                pane_env.push((key.to_string(), String::new()));
            }
        }
        AgyRestartHomeMode::Host => {
            pane_env.push(("HOME".to_string(), user_home.display().to_string()));
            pane_env.push(("AGY_SHIM_BYPASS".to_string(), "1".to_string()));
            if crate::providers::antigravity::has_host_file_token(user_home) {
                pane_env.push((
                    "AGY_CLI_FORCE_FILE_TOKEN_STORAGE".to_string(),
                    "1".to_string(),
                ));
            }
            // B5-06: inject only when XDG_RUNTIME_DIR is non-empty; the
            // value is emitted double-quoted by the shell-command builder.
            if let Some(dbus_value) = host_dbus_session_bus_value(pane_env) {
                pane_env.push(("DBUS_SESSION_BUS_ADDRESS".to_string(), dbus_value));
            }
            // 与 AGY_HOST_ENV_PREFIX 一致：宿主原生席位必须剥掉 ssh 会话变量。
            for key in ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"] {
                pane_env.push((key.to_string(), String::new()));
            }
        }
    }
    Some(mode)
}

pub(super) fn sync_antigravity_preserved_home_label(
    agent: AgentKind,
    preserved_home: Option<&FsPath>,
    labels: &mut BTreeMap<String, String>,
) {
    if agent != AgentKind::Antigravity {
        return;
    }
    let Some(home) = preserved_home else {
        return;
    };
    let value = home.display().to_string();
    if !value.trim().is_empty() {
        labels.insert("codinghub.agy_home".to_string(), value);
    }
}

/// 重启壳命令的纯构造入口：不解析邮局注入，只把已确定的 `preserved_agy_home`
/// 转成隔离副号 / 宿主原生 / 无 preserved 三态 env。
pub(super) fn build_restart_shell_command_for_preserved_home(
    user_home: &FsPath,
    agent: AgentKind,
    cwd: &FsPath,
    resume_argv: &[String],
    pane_env: &mut Vec<(String, String)>,
    preserved_agy_home: Option<&FsPath>,
) -> String {
    const ISOLATED_STRIP_SKIP: &[&str] = &[
        "AGY_SHIM_BYPASS",
        "AGY_CLI_FORCE_FILE_TOKEN_STORAGE",
        "DBUS_SESSION_BUS_ADDRESS",
        "AGY_CLI_DISABLE_AUTO_UPDATE",
    ];
    const ISOLATED_RAW_ENV: &[&str] = &[
        "AGY_SHIM_BYPASS",
        "AGY_CLI_FORCE_FILE_TOKEN_STORAGE",
        "DBUS_SESSION_BUS_ADDRESS",
        "AGY_CLI_DISABLE_AUTO_UPDATE",
    ];
    const HOST_STRIP_SKIP: &[&str] = &["AGY_SHIM_BYPASS", "DBUS_SESSION_BUS_ADDRESS"];
    const HOST_RAW_ENV: &[&str] = &["AGY_SHIM_BYPASS", "DBUS_SESSION_BUS_ADDRESS"];
    const HOST_FILE_TOKEN_STRIP_SKIP: &[&str] = &[
        "AGY_SHIM_BYPASS",
        "AGY_CLI_FORCE_FILE_TOKEN_STORAGE",
        "DBUS_SESSION_BUS_ADDRESS",
    ];
    const HOST_FILE_TOKEN_RAW_ENV: &[&str] = &[
        "AGY_SHIM_BYPASS",
        "AGY_CLI_FORCE_FILE_TOKEN_STORAGE",
        "DBUS_SESSION_BUS_ADDRESS",
    ];

    match apply_antigravity_restart_home_env(agent, preserved_agy_home, user_home, pane_env) {
        Some(AgyRestartHomeMode::Isolated) => {
            let preserved =
                preserved_agy_home.expect("isolated agy restart requires preserved home");
            build_host_default_shell_cmd_with_env_inner(
                user_home,
                Some(preserved),
                ISOLATED_STRIP_SKIP,
                ISOLATED_RAW_ENV,
                cwd,
                pane_env,
                resume_argv,
            )
        }
        Some(AgyRestartHomeMode::Host) => {
            let (base_skip, base_raw) =
                if crate::providers::antigravity::has_host_file_token(user_home) {
                    (HOST_FILE_TOKEN_STRIP_SKIP, HOST_FILE_TOKEN_RAW_ENV)
                } else {
                    (HOST_STRIP_SKIP, HOST_RAW_ENV)
                };
            // B5-06: when no DBUS value was injected (empty XDG_RUNTIME_DIR),
            // DBUS must be stripped like every other STRIP_ENV_KEYS entry
            // instead of inheriting a stale parent value.
            let dbus_injected = pane_env
                .iter()
                .any(|(k, v)| k == "DBUS_SESSION_BUS_ADDRESS" && !v.trim().is_empty());
            let mut strip_skip: Vec<&str> = base_skip.to_vec();
            let mut raw_env: Vec<&str> = base_raw.to_vec();
            if !dbus_injected {
                strip_skip.retain(|k| *k != "DBUS_SESSION_BUS_ADDRESS");
                raw_env.retain(|k| *k != "DBUS_SESSION_BUS_ADDRESS");
            }
            build_host_default_shell_cmd_with_env_inner(
                user_home,
                Some(user_home),
                &strip_skip,
                &raw_env,
                cwd,
                pane_env,
                resume_argv,
            )
        }
        None => build_host_default_shell_cmd_for_agent(user_home, agent, cwd, pane_env, resume_argv),
    }
}

/// 「重启会话」专用命令构造：把已解析的邮局通道注入（argv / env / files）合并进
/// 恢复参数后，拼出原壳复用与终端重建两条分支共用的宿主默认壳命令。注入不可用或
/// 失败时按既有契约静默降级，绝不阻断重启。由调用方统一解析一次并同时消费
/// `restartArgv`，避免重启路径重复调用 node 脚本导致两次结果不一致。
#[cfg(test)]
pub(super) fn build_restart_shell_command(
    config: &crate::config::AppConfig,
    mail_inject: Option<&PanelMailInject>,
    cwd: &FsPath,
    resume_argv: &mut Vec<String>,
    pane_env: &mut Vec<(String, String)>,
) -> String {
    build_restart_shell_command_with_agy_home(
        config,
        AgentKind::Antigravity,
        mail_inject,
        cwd,
        resume_argv,
        pane_env,
        None,
    )
}

pub(super) fn build_restart_shell_command_with_agy_home(
    config: &crate::config::AppConfig,
    agent: AgentKind,
    mail_inject: Option<&PanelMailInject>,
    cwd: &FsPath,
    resume_argv: &mut Vec<String>,
    pane_env: &mut Vec<(String, String)>,
    preserved_agy_home: Option<&FsPath>,
) -> String {
    if let Some(inject) = mail_inject {
        apply_panel_mail_inject_with_env_list(resume_argv, pane_env, inject);
        if let Err(err) = materialize_panel_mail_files(cwd, &inject.files) {
            eprintln!("[agent-panel] 邮局注入文件落盘失败（面板启动继续）: {err:#}");
        }
    }
    build_restart_shell_command_for_preserved_home(
        &config.user_home,
        agent,
        cwd,
        resume_argv,
        pane_env,
        preserved_agy_home,
    )
}

/// The account home to persist in the `codinghub.agy_home` label for a
/// launch/resume/switch: the resolved zero-copy account home when known,
/// otherwise the `HOME` already present in the launch env map.
pub(super) fn agy_home_label_value(
    agent: AgentKind,
    host_default_target: &Option<(PathBuf, bool)>,
    env_map: &HashMap<String, String>,
) -> Option<PathBuf> {
    if agent != AgentKind::Antigravity {
        return None;
    }
    if let Some((dir, _)) = host_default_target {
        return Some(dir.clone());
    }
    env_map.get("HOME").map(PathBuf::from)
}

pub(super) fn profile_host_default_target(
    agent: AgentKind,
    payload: &crate::models::SecretPayload,
    user_home: &FsPath,
) -> Result<Option<(PathBuf, bool)>> {
    match agent {
        AgentKind::Antigravity => {
            Ok(Some(crate::providers::antigravity::resolve_account_home(
                payload, user_home,
            )?))
        }
        AgentKind::Claude | AgentKind::Codex | AgentKind::Kimi | AgentKind::Grok => {
            match crate::account_dirs::resolve_account_dir(agent, payload, user_home) {
                Some(Ok(resolved)) => Ok(Some(resolved)),
                Some(Err(err)) => Err(err),
                None => Ok(None),
            }
        }
        _ => Ok(None),
    }
}

pub(super) fn build_host_default_runtime_cli_flags(
    state: &AppState,
    agent: AgentKind,
    profile_id: &str,
    cached_models: Option<&[crate::models::RuntimeModelOption]>,
    settings: &crate::models::ProfileRuntimeSettings,
    extra_args: &[String],
    env_map: &mut HashMap<String, String>,
) -> Vec<String> {
    let raw_model = settings
        .default_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    // I-135: never inject an obsolete/invalid Antigravity model name in CLI flags.
    let effective_model = match raw_model {
        Some(m)
            if agent == AgentKind::Antigravity
                && !crate::api::profiles::is_agy_model_valid_in_cache(
                    Some(&state.config.data_dir),
                    profile_id,
                    cached_models,
                    m,
                ) =>
        {
            None
        }
        other => other,
    };

    let effective_effort = effective_model
        .and_then(|m| {
            settings
                .model_thinking_levels
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(m))
                .map(|(_, v)| v.as_str())
        })
        .or(settings.default_thinking_level.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty() && !matches!(*s, "auto" | "default"));

    let mut flags = crate::engines::load_for_paths(&state.config.data_dir, &state.config.user_home)
        .unwrap_or_else(|_| crate::engines::load_default())
        .build_runtime_flag_args(agent, effective_model, effective_effort, extra_args);

    match agent {
        AgentKind::Codex => {
            let has_compact_override = extra_args
                .iter()
                .any(|arg| arg.contains("model_auto_compact_token_limit"));
            if !has_compact_override {
                if let Some(toks) = settings.auto_compact_trigger_tokens.filter(|&n| n > 0) {
                    flags.push("-c".to_string());
                    flags.push(format!("model_auto_compact_token_limit={toks}"));
                }
            }
        }
        AgentKind::Claude => {
            if let Some(sub_model) = settings
                .subagent_model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                env_map
                    .entry("CLAUDE_CODE_SUBAGENT_MODEL".to_string())
                    .or_insert_with(|| sub_model.to_string());
            }
            if let Some(sub_effort) = settings
                .subagent_thinking_level
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && !matches!(*s, "inherit" | "auto"))
            {
                env_map
                    .entry("CLAUDE_CODE_SUBAGENT_EFFORT".to_string())
                    .or_insert_with(|| sub_effort.to_string());
            }
        }
        _ => {}
    }

    flags
}

pub(super) fn format_fast_exit_error(
    agent: AgentKind,
    details: &crate::herdr::HerdrTerminalDetails,
    screen_text: Option<&str>,
) -> String {
    let mut reason_parts = Vec::new();
    if let Some(code) = details.exit_code {
        reason_parts.push(format!("退出码 {code}"));
    }
    if let Some(sig) = details.signal {
        reason_parts.push(format!("信号 {sig}"));
    }
    if let Some(r) = details
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        reason_parts.push(format!("原因: {r}"));
    }
    let why = if reason_parts.is_empty() {
        "进程启动后立即退出".to_string()
    } else {
        reason_parts.join("，")
    };

    let snippet = screen_text
        .map(|raw| {
            let lines: Vec<&str> = raw
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .collect();
            let tail = lines.iter().rev().take(8).copied().collect::<Vec<_>>();
            let joined = tail.into_iter().rev().collect::<Vec<_>>().join("\n");
            if joined.chars().count() > 400 {
                joined.chars().take(400).collect::<String>()
            } else {
                joined
            }
        })
        .filter(|s| !s.is_empty());

    match snippet {
        Some(out) => format!("{agent} 启动失败（{why}）：\n{out}"),
        None => format!("{agent} 启动失败（{why}）"),
    }
}

/// 「重启会话」重建终端时应继承的标签：原样保留 herdr.*/ovis.*/codinghub.* 等全部
/// 非隔离绑定标签（含 `codinghub.lifecycle=rotating_blocked`，不擅自抹掉），
/// 仅剥离面板托管与隔离目录绑定键。
pub(super) fn restart_inherited_labels(term_labels: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut labels = term_labels.clone();
    labels.remove("agent_panel.managed");
    labels.remove("agent_panel.profile_id");
    labels.remove("agent_panel.profile_name");
    labels.remove("agent_panel.instance_dir");
    labels
}

pub(super) enum RestartApiTarget {
    NotApiBound,
    /// 目标条目：`Some` 为挂载条目或原绑定条目；`None` 表示两处均已删除 → 409。
    ApiBound(Option<String>),
}

pub(super) fn resolve_restart_api_target(
    state: &AppState,
    agent: AgentKind,
    db_rec: Option<&StoredInstanceRecord>,
    term: &HerdrTerminal,
) -> RestartApiTarget {
    if !matches!(agent, AgentKind::Claude | AgentKind::Codex) {
        return RestartApiTarget::NotApiBound;
    }
    let mounted = state.db.get_api_environment(agent.as_str()).ok().flatten();
    let orig_id = db_rec
        .map(|rec| rec.profile_id.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            term.labels
                .get("agent_panel.profile_id")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        });
    let Some(orig_id) = orig_id else {
        return RestartApiTarget::NotApiBound;
    };
    if let Ok(Some(orig_row)) = state.db.get_profile(&orig_id) {
        if is_api_environment_eligible_profile(
            agent,
            orig_row.summary.auth_kind,
            &orig_row.summary.tags,
        ) {
            return RestartApiTarget::ApiBound(mounted.or(Some(orig_row.summary.id.clone())));
        }
        return RestartApiTarget::NotApiBound;
    }
    // 原绑定已删除：以快照目录的 API Key 形态区分（API 会话 → 挂载/409；
    // OAuth 会话保持既有宿主默认重启行为）。
    let instance_dir = db_rec
        .map(|rec| rec.profile_dir.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            term.labels
                .get("agent_panel.instance_dir")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        });
    match instance_dir {
        Some(dir) if snapshot_dir_looks_like_api_key(agent, FsPath::new(&dir)) => {
            RestartApiTarget::ApiBound(mounted)
        }
        _ => RestartApiTarget::NotApiBound,
    }
}

pub async fn switch_instance_profile(
    State(state): State<AppState>,
    Path(target): Path<String>,
    Json(req): Json<SwitchInstanceProfileRequest>,
) -> Result<(StatusCode, Json<InstanceView>), ApiError> {
    let term = state.herdr.get_terminal(&target).await?;
    // 会话新生防撞硬门禁：目标终端正在新生中（rotating/rotating_blocked）一律拒止原壳换号
    guard_lifecycle(&term.labels, false)?;
    let db_rec = lookup_instance_for_terminal(&state.db, &term)?;

    let agent = resolve_terminal_agent(&term, db_rec.as_ref())
        .ok_or_else(|| ApiError::bad_request("无法识别该运行中终端的 Agent 类型"))?;
    if !crate::sessions::supports_session_resume_from_config(&state.config, agent) {
        return Err(ApiError::bad_request(format!(
            "平台 {agent} 暂不支持原生会话恢复，无法无感切换账号"
        )));
    }
    // I-076：单卡隔离换号双表硬禁（Deny 绝对优先于 Allow）——命中不可用表
    // 一律 400，仅保留运行中「重启会话」
    if !supports_isolated_profile_switch(agent) {
        return Err(ApiError::bad_request(format!(
            "平台 {agent} 已被单卡隔离换号/选鉴权恢复防呆双表硬禁（不可用平台）：请改用运行中「重启会话」以宿主默认鉴权按原会话 ID 拉起"
        )));
    }

    let row = state
        .db
        .get_profile(&req.profile_id)?
        .ok_or_else(|| ApiError::not_found(format!("profile {} not found", req.profile_id)))?;
    if row.summary.agent != agent {
        return Err(ApiError::bad_request(format!(
            "Profile '{}' 属于 {}，与当前实例 {} 不匹配",
            row.summary.name, row.summary.agent, agent
        )));
    }

    let session_id = match req
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => crate::sessions::validate_session_id(raw)
            .map_err(|e| ApiError::bad_request(e.to_string()))?,
        None => {
            let user_home = state.config.user_home.clone();
            let term_clone = term.clone();
            tokio::task::spawn_blocking(move || {
                crate::sessions::lookup_session_id_for_terminal(&user_home, agent, &term_clone)
            })
            .await
            .map_err(|e| ApiError::internal(format!("会话识别任务失败: {e}")))?
            .ok_or_else(|| {
                ApiError::bad_request(
                    "未能自动识别该运行中终端的原生会话 ID，请在切换弹窗中手动填写，或前往「历史会话恢复」选择对应会话",
                )
            })?
        }
    };

    let cwd_raw = if !term.cwd.trim().is_empty() {
        term.cwd.trim().to_string()
    } else {
        db_rec
            .as_ref()
            .map(|r| r.cwd.trim().to_string())
            .unwrap_or_default()
    };
    if cwd_raw.is_empty() {
        return Err(ApiError::bad_request("实例工作目录 cwd 不能为空"));
    }
    let cwd_path = PathBuf::from(&cwd_raw);
    if !cwd_path.exists() || !cwd_path.is_dir() {
        return Err(ApiError::bad_request(format!(
            "工作目录不存在或不是目录: {}",
            cwd_path.display()
        )));
    }

    if let Some((running_name, running_addr, running_labels)) =
        find_other_live_terminal_running_session(&state, agent, &session_id, Some(&term.address))
            .await
    {
        // 会话新生防撞硬门禁：另一终端正在新生中同样拒止，防跨终端并发冲突
        guard_lifecycle(&running_labels, false)?;
        return Err(ApiError::conflict(format!(
            "会话「{session_id}」当前已在另一活跃终端「{running_name} ({running_addr})」中运行，请直接对「{running_addr}」执行换号续聊，避免双终端同时打开同一会话"
        )));
    }

    let instance_name = term
        .name
        .as_deref()
        .and_then(|n| sanitize_instance_name(n).ok())
        .unwrap_or_else(|| {
            let short_id: String = session_id.chars().take(8).collect();
            let addr_slug: String = term
                .address
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .map(|c| c.to_ascii_lowercase())
                .take(8)
                .collect();
            let addr_part = if addr_slug.is_empty() {
                "term"
            } else {
                addr_slug.as_str()
            };
            sanitize_instance_name(&format!("{}-s-{}-{}", agent.as_str(), addr_part, short_id))
                .unwrap_or_else(|_| format!("{}-s-{}", agent.as_str(), addr_part))
        });

    let mut payload = decrypt_row_payload(&state, &row)?;
    if let Ok(true) =
        crate::quota::ensure_fresh_oauth_payload(&state, &row, &mut payload, false).await
    {
        let check = crate::api::profiles::check_payload_with_panel_home(
            agent,
            &payload,
            &state.config.user_home,
        );
        let _ = state.db.update_check_result(
            &row.summary.id,
            &check.checked_at,
            &check.status,
            &check.message,
        );
    }

    let instance_dir = state.config.instances_dir().join(&instance_name);
    // S2 单源：ApiKey 卡先在内存 payload 副本上做运行配置视图投影（清掉的参数
    // 不会从旧 encrypted_payload 复活进隔离目录）。
    let runtime_settings = row
        .summary
        .runtime_settings
        .clone()
        .filter(|s| !s.is_empty());
    if let Some(settings) = runtime_settings.as_ref() {
        if row.summary.auth_kind == AuthKind::ApiKey {
            apply_runtime_settings_overlay_to_api_view(
                agent,
                settings,
                &mut payload.model,
                &mut payload.provider_options,
            );
        }
    }

    // 阶段 137 S2（C597 #1）：快照生成与启停统一走共用函数四步流程
    //（零写盘前置检查 → 停旧 → 备份/写快照/脚本（失败还原）→ 启新/更新绑定）。
    // 邮局注入在此只解析一次（只读脚本调用），落盘合入在共用函数第 3 步。
    let mail_inject =
        resolve_panel_mail_inject(&state.config, agent, &instance_name, &cwd_path).await;
    let base_labels = term.labels.clone();
    let view = execute_profile_snapshot_switch(
        &state,
        ProfileSnapshotSwitchPlan {
            target: target.clone(),
            term,
            db_rec,
            agent,
            row,
            payload,
            session_id,
            cwd_path,
            instance_name,
            instance_dir,
            full_access: req.full_access,
            extra_resume_args: Vec::new(),
            mail_inject,
            base_labels,
            // I-310 / C643 #1：换号调用点一律传空——不带新建时临时模型/等级，
            // 成功后两列清空。
            launch_override: None,
        },
    )
    .await?;
    Ok((StatusCode::OK, Json(view)))
}

/// C601 #4：词法规范化路径（消除 `.` / `..`，不触碰文件系统）——
/// `..` 不得越出根目录；相对路径前导 `..` 保留。
pub(super) fn normalize_path_lexically(path: &FsPath) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::RootDir => out.push("/"),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if out == PathBuf::from("/") {
                    // 绝对路径的 `..` 不越出根
                } else if !out.pop() {
                    out.push("..");
                }
            }
            std::path::Component::Normal(part) => out.push(part),
            std::path::Component::Prefix(prefix) => out.push(prefix.as_os_str()),
        }
    }
    out
}

/// C601 #4：`restart_instance` 的 `api_instance_dir` 来源限定——候选（DB /
/// 终端标签）必须规范化后严格位于 `instances_root` 之下、且不等于根本身，
/// 且候选自身及其向根方向的父级不得是软链接（父级不得借软链穿越出根）；
/// 任一不符回退默认安全目录 `instances_root/<instance_name>`，绝不往
/// `instances/` 之外写文件。纯判定（仅元数据读取），不写盘。
pub(super) fn resolve_safe_restart_instance_dir(
    instances_root: &FsPath,
    instance_name: &str,
    candidate: Option<&FsPath>,
) -> PathBuf {
    let safe_default = instances_root.join(instance_name);
    let Some(candidate) = candidate else {
        return safe_default;
    };
    if candidate.as_os_str().is_empty() {
        return safe_default;
    }
    let root_norm = normalize_path_lexically(instances_root);
    let candidate_norm = normalize_path_lexically(candidate);
    if candidate_norm == root_norm || !candidate_norm.starts_with(&root_norm) {
        return safe_default;
    }
    // 软链硬拒：候选自身至根以下每一级父级，symlink_metadata 命中软链即回退。
    let mut current: Option<&FsPath> = Some(&candidate_norm);
    while let Some(path) = current {
        if path == root_norm.as_path() {
            break;
        }
        if let Ok(meta) = std::fs::symlink_metadata(path) {
            if meta.file_type().is_symlink() {
                return safe_default;
            }
        }
        current = path.parent();
    }
    // 已存在候选再以真实路径复核未逃出真实根目录（覆盖根之上层软链等形态）。
    if candidate_norm.exists() {
        match (
            std::fs::canonicalize(&root_norm),
            std::fs::canonicalize(&candidate_norm),
        ) {
            (Ok(canon_root), Ok(canon_candidate)) => {
                if canon_candidate == canon_root || !canon_candidate.starts_with(&canon_root) {
                    return safe_default;
                }
            }
            _ => return safe_default,
        }
    }
    candidate_norm
}

pub async fn restart_instance(
    State(state): State<AppState>,
    Path(target): Path<String>,
    body: Option<Json<RestartInstanceRequest>>,
) -> Result<(StatusCode, Json<InstanceView>), ApiError> {
    let req = body.map(|Json(v)| v).unwrap_or_default();
    let term = state.herdr.get_terminal(&target).await?;
    // 会话新生防撞硬门禁：rotating 一律拒止；rotating_blocked 放行
    // （仅拉活老进程，不擅自篡改 codinghub.lifecycle 新生状态，交由 human 决策下一步）
    guard_lifecycle(&term.labels, true)?;
    let db_rec = lookup_instance_for_terminal(&state.db, &term)?;

    let agent = resolve_terminal_agent(&term, db_rec.as_ref())
        .or_else(|| db_rec.as_ref().map(|r| r.agent))
        .or_else(|| {
            term.labels
                .get("agent_panel.agent")
                .and_then(|s| AgentKind::from_str(s).ok())
        })
        .ok_or_else(|| ApiError::bad_request("无法识别该终端的 Agent 类型"))?;

    if !crate::sessions::supports_session_resume_from_config(&state.config, agent) {
        return Err(ApiError::bad_request(format!(
            "平台 {agent} 暂不支持原生会话恢复，无法按原会话 ID 重启"
        )));
    }

    let session_id = match req
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => crate::sessions::validate_session_id(raw)
            .map_err(|e| ApiError::bad_request(e.to_string()))?,
        None => {
            if let Some(sid) = resolve_terminal_session_id(&term, agent).or_else(|| {
                term.labels
                    .get("agent_panel.session_id")
                    .and_then(|s| crate::sessions::validate_session_id(s).ok())
            }) {
                sid
            } else {
                let user_home = state.config.user_home.clone();
                let term_clone = term.clone();
                tokio::task::spawn_blocking(move || {
                    crate::sessions::lookup_session_id_for_terminal(&user_home, agent, &term_clone)
                })
                .await
                .map_err(|e| ApiError::internal(format!("会话识别任务失败: {e}")))?
                .ok_or_else(|| {
                    // T140/I-327（C657）：仅此查不到原生 session_id 一处——
                    // `turn == Some(0)` 的空会话给专门提示（400+code），旧进程
                    // 未停、零改动、绝不自动新开会话；其余回合保持原提示不变。
                    if term.turn == Some(0) {
                        ApiError::bad_request_with_code(
                            "empty_session",
                            "这个会话还没有对话内容，不需要重启；想换模型或账户，请关闭后新建。",
                        )
                    } else {
                        ApiError::bad_request(
                            "未能自动识别该终端的原生会话 ID，请前往「历史会话恢复」找到对应会话后点击「重启会话」",
                        )
                    }
                })?
            }
        }
    };

    let cwd_raw = if !term.cwd.trim().is_empty() {
        term.cwd.trim().to_string()
    } else {
        db_rec
            .as_ref()
            .map(|r| r.cwd.trim().to_string())
            .unwrap_or_default()
    };
    if cwd_raw.is_empty() {
        return Err(ApiError::bad_request("实例工作目录 cwd 不能为空"));
    }
    let cwd_path = PathBuf::from(&cwd_raw);
    if !cwd_path.exists() || !cwd_path.is_dir() {
        return Err(ApiError::bad_request(format!(
            "工作目录不存在或不是目录: {}",
            cwd_path.display()
        )));
    }

    if let Some((running_name, running_addr, running_labels)) =
        find_other_live_terminal_running_session(&state, agent, &session_id, Some(&term.address))
            .await
    {
        // 会话新生防撞硬门禁：另一终端正在新生中同样拒止，防跨终端并发冲突
        guard_lifecycle(&running_labels, true)?;
        return Err(ApiError::conflict(format!(
            "会话「{session_id}」当前已在另一活跃终端「{running_name} ({running_addr})」中运行，请直接对「{running_addr}」执行重启会话，避免双终端同时打开同一会话"
        )));
    }

    // T140/C656 #1 + R1 #2：停旧进程之前先检查旧副本会话目录——pi/omp 目标
    // 会话仅存于旧副本非空实目录或旧副本不可读时直接 409（零写盘、不停旧
    // 进程、不删旧记录）。旧副本目录来源：DB 记录 profile_dir、终端
    // instance_dir 标签，并按会话扫描 `instances/*` 全部旧副本（去重）。
    // 软链正常 / opencode 则放行下方原生宿主续接（不删旧副本目录）。
    let mut restart_old_copy_dirs: Vec<PathBuf> = Vec::new();
    if let Some(dir) = db_rec
        .as_ref()
        .map(|rec| rec.profile_dir.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
    {
        restart_old_copy_dirs.push(dir);
    }
    if let Some(dir) = term
        .labels
        .get("agent_panel.instance_dir")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
    {
        if !restart_old_copy_dirs.contains(&dir) {
            restart_old_copy_dirs.push(dir);
        }
    }
    let instances_root = state.config.instances_dir();
    check_native_old_copy_sessions_conflict_for_dirs(
        agent,
        &state.config.user_home,
        &restart_old_copy_dirs,
        Some(&instances_root),
        &session_id,
    )?;

    // 邮局通道注入的席位名：优先终端名，其次 DB 记录名，最后回落终端地址（保证非空）。
    let seat_name = term
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            db_rec
                .as_ref()
                .map(|r| r.name.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| term.address.clone());

    // 阶段 137 S2（C597 #1/#4）：绑定 claude/codex 非 test-full-copy API 卡的
    // 会话重启走共用快照函数——目标条目 = 当前挂载条目（无挂载回退原绑定）；
    // 两处均已删除 → 409「请先挂载一条 API」，绝不退回原生账号；不继承旧的
    // 模型与思考参数（不走 resume-runtime），续接原 session_id 并保留 DB 绑定
    // 与标签（更新为目标条目）。非 API / test-full-copy 会话走下方既有路径零变化。
    // T140：四家原生名单内 agent 绝不走 API 卡快照分支，一律原生宿主续接。
    let restart_api_target = if NATIVE_HOST_ONLY_AGENTS.contains(&agent) {
        RestartApiTarget::NotApiBound
    } else {
        resolve_restart_api_target(&state, agent, db_rec.as_ref(), &term)
    };
    match restart_api_target {
        RestartApiTarget::NotApiBound => {}
        RestartApiTarget::ApiBound(None) => {
            return Err(ApiError::conflict("请先挂载一条 API"));
        }
        RestartApiTarget::ApiBound(Some(target_profile_id)) => {
            let target_row = state.db.get_profile(&target_profile_id)?.ok_or_else(|| {
                ApiError::conflict("请先挂载一条 API")
            })?;
            if !is_api_environment_eligible_profile(
                agent,
                target_row.summary.auth_kind,
                &target_row.summary.tags,
            ) {
                return Err(ApiError::conflict("请先挂载一条 API"));
            }
            // 第 1 步前置（调用方部分）：解密 + 刷新 + 运行配置投影；任一失败
            // 在停旧进程之前直接返回，旧会话继续跑、目录零写入。
            let mut target_payload = decrypt_row_payload(&state, &target_row)?;
            if let Ok(true) = crate::quota::ensure_fresh_oauth_payload(
                &state,
                &target_row,
                &mut target_payload,
                false,
            )
            .await
            {
                let check = crate::api::profiles::check_payload_with_panel_home(
                    agent,
                    &target_payload,
                    &state.config.user_home,
                );
                let _ = state.db.update_check_result(
                    &target_row.summary.id,
                    &check.checked_at,
                    &check.status,
                    &check.message,
                );
            }
            let target_runtime_settings = target_row
                .summary
                .runtime_settings
                .clone()
                .filter(|s| !s.is_empty());
            if let Some(settings) = target_runtime_settings.as_ref() {
                apply_runtime_settings_overlay_to_api_view(
                    agent,
                    settings,
                    &mut target_payload.model,
                    &mut target_payload.provider_options,
                );
            }
            // 邮局注入：保留既有 restartArgv 消费（与下方非 API 路径同源解析）。
            let mail_inject =
                resolve_panel_mail_inject(&state.config, agent, &seat_name, &cwd_path).await;
            let extra_resume_args: Vec<String> = mail_inject
                .as_ref()
                .map(|inject| inject.restart_argv.clone())
                .unwrap_or_default();
            let api_instance_name = term
                .name
                .as_deref()
                .and_then(|n| sanitize_instance_name(n).ok())
                .or_else(|| {
                    db_rec
                        .as_ref()
                        .and_then(|rec| sanitize_instance_name(&rec.name).ok())
                })
                .unwrap_or_else(|| {
                    let short_id: String = session_id.chars().take(8).collect();
                    let addr_slug: String = term
                        .address
                        .chars()
                        .filter(|c| c.is_ascii_alphanumeric())
                        .map(|c| c.to_ascii_lowercase())
                        .take(8)
                        .collect();
                    let addr_part = if addr_slug.is_empty() {
                        "term"
                    } else {
                        addr_slug.as_str()
                    };
                    sanitize_instance_name(&format!(
                        "{}-s-{}-{}",
                        agent.as_str(),
                        addr_part,
                        short_id
                    ))
                    .unwrap_or_else(|_| format!("{}-s-{}", agent.as_str(), addr_part))
                });
            // C601 #4：DB/标签来源的目录先限定在 instances/ 之内（非软链、严格
            // 子级），不合规回退默认安全目录，绝不往 instances/ 之外写文件。
            let api_instance_dir_candidate = db_rec
                .as_ref()
                .map(|rec| rec.profile_dir.trim().to_string())
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .or_else(|| {
                    term.labels
                        .get("agent_panel.instance_dir")
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .map(PathBuf::from)
                });
            let api_instance_dir = resolve_safe_restart_instance_dir(
                &state.config.instances_dir(),
                &api_instance_name,
                api_instance_dir_candidate.as_deref(),
            );
            let base_labels = restart_inherited_labels(&term.labels);
            // I-310 / C643 #1：仅当目标条目 == 原绑定条目时，调用方显式传入
            // 原实例记录里新建时明确选择的 (launch_model, launch_effort)；
            // 目标已换（挂载条目变更）一律传 None，函数内不自行判断。
            let orig_profile_id = db_rec
                .as_ref()
                .map(|rec| rec.profile_id.trim().to_string())
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    term.labels
                        .get("agent_panel.profile_id")
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                });
            let launch_override: Option<(Option<String>, Option<String>)> =
                if orig_profile_id.as_deref() == Some(target_profile_id.as_str()) {
                    db_rec.as_ref().and_then(|rec| {
                        state
                            .db
                            .get_instance_launch_override(&rec.name)
                            .ok()
                            .flatten()
                    })
                } else {
                    None
                };
            let view = execute_profile_snapshot_switch(
                &state,
                ProfileSnapshotSwitchPlan {
                    target: target.clone(),
                    term,
                    db_rec,
                    agent,
                    row: target_row,
                    payload: target_payload,
                    session_id,
                    cwd_path,
                    instance_name: api_instance_name,
                    instance_dir: api_instance_dir,
                    full_access: req.full_access,
                    extra_resume_args,
                    mail_inject,
                    base_labels,
                    launch_override,
                },
            )
            .await?;
            return Ok((StatusCode::OK, Json(view)));
        }
    }

    // R1-1：停旧进程之前只读采集运行时上下文（前台 argv/pid、隔离目录、agy home），
    // 交给唯一真源 `scripts/engines.mjs --resume-runtime` 解析当前模型/档位。
    let resume_fg_argv = term.foreground_argv();
    let old_isolated_dir = db_rec
        .as_ref()
        .map(|rec| rec.profile_dir.trim())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            term.labels
                .get("agent_panel.instance_dir")
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from)
        });
    let resume_agy_home = term
        .labels
        .get("codinghub.agy_home")
        .map(|home| home.trim())
        .filter(|home| !home.is_empty())
        .map(PathBuf::from);
    // I-231 / T442：重启前确定 `agy` 原账号 HOME。标签优先；标签缺失时
    // 尽力只读前台进程 `/proc/<pid>/environ` 的 HOME，拿不到则回退既有宿主默认行为。
    let preserved_agy_home = if agent == AgentKind::Antigravity {
        resume_agy_home.clone().or_else(|| {
            term.foreground_pid().and_then(|pid| {
                read_home_from_proc_environ(FsPath::new("/proc"), pid)
            })
        })
    } else {
        None
    };
    // 尽力只读抓屏：拿不到不影响重启，仅作为脚本解析模型/档位的补充来源。
    let resume_screen_text = state
        .herdr
        .read_screen(&target, 1000)
        .await
        .ok()
        .map(|read| read.text);
    let resume_probe = PanelResumeRuntimeProbe {
        fg_pid: term.foreground_pid(),
        term_pid: term.pid,
        fg_argv: resume_fg_argv,
        screen_text: resume_screen_text,
        config_dir: old_isolated_dir.clone(),
        home: preserved_agy_home.clone().or(resume_agy_home),
    };
    // 子进程解析放进阻塞线程池，保持既有 tokio 关键链路不被 node 启动阻塞。
    let runtime_cfg = {
        let config = state.config.clone();
        let seat_name = seat_name.clone();
        let session_id = session_id.clone();
        let cwd = cwd_path.clone();
        let probe = resume_probe;
        tokio::task::spawn_blocking(move || {
            resolve_panel_resume_runtime(
                &config,
                agent,
                &seat_name,
                &session_id,
                &cwd,
                &probe,
            )
        })
        .await
        .unwrap_or_else(|err| {
            PanelResumeRuntime::empty(format!("续接模型/档位解析任务失败: {err}"))
        })
    };
    if runtime_cfg.extra_args.is_empty() {
        eprintln!(
            "[agent-panel] restart_instance {seat_name}: 未追加续接模型/档位，按原样续接（原因: {}）",
            runtime_cfg.reason.as_deref().unwrap_or("unknown")
        );
    }

    // I-224：邮局注入只在此处（重启续接）消费 `restartArgv`，普通新建实例
    // `launch_instance` 绝不使用。与后续 argv/env/files 注入共用同一次脚本解析。
    let mail_inject = resolve_panel_mail_inject(&state.config, agent, &seat_name, &cwd_path).await;
    let mut resume_argv = crate::sessions::build_resume_argv_from_config(
        &state.config,
        agent,
        &session_id,
        req.full_access,
        &runtime_cfg.extra_args,
    )
    .map_err(|e| ApiError::bad_request(e.to_string()))?;
    if let Some(inject) = mail_inject.as_ref() {
        if !inject.restart_argv.is_empty() {
            // 这些 token 随后由 build_host_default_shell_cmd_with_env 逐项 shell_quote，
            // 含空格 / 换行 / 双引号 / 单引号的提示词不会被 shell 拆分或二次展开。
            resume_argv.extend(inject.restart_argv.iter().cloned());
        }
    }
    let mut resume_argv =
        crate::sessions::wrap_pane_launch_argv_from_config(&state.config, agent, resume_argv);
    let mut pane_env = crate::sessions::codex_pane_env_from_config(&state.config, agent);
    // I-188：重启始终回落到宿主默认恢复命令，Antigravity 显式剥 ssh 变量。
    append_antigravity_host_default_ssh_strip(agent, &mut pane_env);
    // B5-06: a terminal bound to a zero-copy secondary card keeps that
    // account's directory env vars (and bypass env) across the restart
    // instead of falling back to the host default dirs.
    for (key, value) in
        resolve_restart_preserved_account_env(&state, agent, db_rec.as_ref(), &term)
    {
        pane_env.retain(|(existing, _)| existing != &key);
        pane_env.push((key, value));
    }
    // 092 S8 panel 路径：重启会话与启动/恢复同源接入邮局通道注入；原壳复用与
    // 重建两条分支共用同一条注入后的 cmd（含 argv / env / 落盘 files）。
    let cmd = build_restart_shell_command_with_agy_home(
        &state.config,
        agent,
        mail_inject.as_ref(),
        &cwd_path,
        &mut resume_argv,
        &mut pane_env,
        preserved_agy_home.as_deref(),
    );
    // T140/C656 #3：四家原生重启命令前追加条件剥离（原壳/重建两分支共用此 cmd，
    // 其他 agent 逐字节不变）。
    let cmd = prepend_native_conditional_strip(cmd, agent, &state.config.data_dir);
    // C220：omp `--model` 会回写 config.yml；必须在旧进程停止/新进程启动前快照。
    let mut omp_guard = OmpConfigGuard::new(
        runtime_cfg.preserve_config_yml,
        runtime_cfg.omp_config_path.as_deref(),
    );

    // Preserve any rotated OAuth tokens written inside the old isolated dir before unbinding it
    if let Some(ref prev_rec) = db_rec {
        let prev_trimmed = prev_rec.profile_dir.trim();
        let prev_dir = PathBuf::from(prev_trimmed);
        if !prev_trimmed.is_empty() && prev_dir.exists() {
            let switch_lock = crate::quota::agent_switch_lock(agent);
            let _switch_guard = switch_lock.lock().await;
            let _ = crate::quota::sync_live_oauth_back_to_profile(
                &state,
                &prev_rec.profile_id,
                agent,
                &prev_dir,
                true,
            );
        }
    }

    // C672：按根进程现在是不是 shell 判断（不看启动 term.argv，防原生 exec 后误判）。
    let can_reuse_shell = can_reuse_terminal_shell(&term);
    if can_reuse_shell {
        let fg_argv = term.foreground_argv();
        let has_foreground_agent = !is_idle_shell_terminal(&term)
            && (!is_shell_binary(&fg_argv)
                || is_shell_command_wrapper(&fg_argv)
                || fg_argv.iter().any(|a| a.contains("run-session.sh"))
                || (term.foreground_pid().is_some()
                    && term.pid.is_some()
                    && term.foreground_pid() != term.pid));
        if has_foreground_agent {
            stop_foreground_agent_in_shell(&state.herdr, &target, &term).await?;
        }
        // I-059：无论前台是否曾驻留 Agent，回壳后一律彻底复位 PTY 脏模式再拉起
        reset_shell_pty_after_stop(term.pid).await;
        // I-087：回壳后先 ctrl+c 清残留草稿，秒解 herdr-core draft_wait=60s 锁再注入启动命令
        let _ = state.herdr.send_keys(&target, vec![String::from("ctrl+c")]).await;
        let shell_line = format!(" {cmd}");
        state
            .herdr
            .send_text(&target, &wrap_shell_reset_command(&shell_line))
            .await?;

        // I-087：短探活窗（~2.5s，每 350ms 采样）：新进程秒退回空闲 shell 时
        // 抓取终端尾部真实报错并返回非 200，绝不静默 200。
        let immediate_exit =
            probe_restarted_shell_for_immediate_exit(&state.herdr, &target).await;
        // R1-1/C220：探活完成即显式还原 omp config.yml 快照（Drop 兜底）。
        if let Some(guard) = omp_guard.as_mut() {
            guard.restore();
        }
        if let Some(snippet) = immediate_exit {
            return Err(ApiError::internal(format!(
                "重启会话后进程立即退出回退到 Shell：{snippet}"
            )));
        }

        // Strip isolated profile labels while preserving herdr.*/ovis.* and agent/session_id
        // （set_labels 为部分更新：codinghub.lifecycle 等其余标签原样保留，不擅自抹掉）
        let mut label_updates = BTreeMap::new();
        label_updates.insert("agent_panel.managed".to_string(), String::new());
        label_updates.insert("agent_panel.profile_id".to_string(), String::new());
        label_updates.insert("agent_panel.profile_name".to_string(), String::new());
        label_updates.insert("agent_panel.instance_dir".to_string(), String::new());
        label_updates.insert("agent_panel.agent".to_string(), agent.as_str().to_string());
        label_updates.insert("agent_panel.session_id".to_string(), session_id.clone());
        sync_antigravity_preserved_home_label(
            agent,
            preserved_agy_home.as_deref(),
            &mut label_updates,
        );
        let labeled_term = state.herdr.set_labels(&target, label_updates).await.ok();

        let _ = state.db.delete_instance(&target);
        if let Some(ref name) = term.name {
            if name != &target {
                let _ = state.db.delete_instance(name);
            }
        }
        if term.address != target {
            let _ = state.db.delete_instance(&term.address);
        }

        // I-077：原壳复用分支与重建分支同款——解绑后未被其他实例引用的
        // old_isolated_dir 孤儿进程清理（防 reparent 后逃逸进程残留）
        if let Some(dir) = old_isolated_dir {
            let instances_root = state.config.instances_dir();
            if dir.starts_with(&instances_root)
                && dir != instances_root
                && dir.exists()
                && !dir.is_symlink()
            {
                let other_ref = state
                    .db
                    .list_instances()
                    .unwrap_or_default()
                    .iter()
                    .any(|rec| PathBuf::from(&rec.profile_dir) == dir);
                if !other_ref {
                    terminate_orphaned_dir_processes(&dir).await;
                }
            }
        }

        let updated_term = match labeled_term {
            Some(t) => t,
            None => state.herdr.get_terminal(&target).await.unwrap_or(term),
        };
        let mut view = build_instance_view(&updated_term, None, Some(&state.db));
        view.agent = Some(agent);
        view.profile_id = None;
        view.profile_name = None;
        view.profile_dir = None;
        view.managed_by_panel = false;
        view.session_id = Some(session_id);
        view.reused_shell = Some(true);
        return Ok((StatusCode::OK, Json(view)));
    }

    // Non-shell or dead terminal: preserve non-isolation labels and rebuild cleanly with host default auth.
    // 重建终端标签：继承全部非隔离标签（含 codinghub.lifecycle=rotating_blocked，不擅自抹掉）
    let mut labels = restart_inherited_labels(&term.labels);
    labels.insert("agent_panel.agent".to_string(), agent.as_str().to_string());
    labels.insert("agent_panel.session_id".to_string(), session_id.clone());
    sync_antigravity_preserved_home_label(agent, preserved_agy_home.as_deref(), &mut labels);

    let _ = state.herdr.kill(&target).await;
    let _ = state.db.delete_instance(&target);
    if let Some(ref name) = term.name {
        if name != &target {
            let _ = state.db.delete_instance(name);
        }
    }
    if term.address != target {
        let _ = state.db.delete_instance(&term.address);
    }

    if let Some(dir) = old_isolated_dir {
        let instances_root = state.config.instances_dir();
        if dir.starts_with(&instances_root)
            && dir != instances_root
            && dir.exists()
            && !dir.is_symlink()
        {
            let other_ref = state
                .db
                .list_instances()
                .unwrap_or_default()
                .iter()
                .any(|rec| PathBuf::from(&rec.profile_dir) == dir);
            if !other_ref {
                terminate_orphaned_dir_processes(&dir).await;
            }
        }
    }
    let _ = state.herdr.rm(&target).await;

    let rebuild_name = term
        .name
        .as_deref()
        .and_then(|n| sanitize_instance_name(n).ok());

    // C672：重建分支失败时如实说明旧终端已停，并提示从「历史会话」恢复
    // （旧终端已在上方 kill，此处绝不谎称仍可续接）。
    let new_term = match state
        .herdr
        .run_terminal(RunTerminalParams {
            argv: vec!["/bin/bash".to_string()],
            cwd: cwd_path.display().to_string(),
            name: rebuild_name,
            env: BTreeMap::new(),
            labels,
            outlive_parent: true,
            no_parent: true,
            no_notify: true,
        })
        .await
    {
        Ok(t) => t,
        Err(err) => {
            return Err(ApiError::internal(format!(
                "旧终端 `{target}` 已停止，重建新终端失败，请从「历史会话」恢复（会话 `{session_id}`）：{err}"
            )));
        }
    };

    // I-077：空壳就绪等待取代裸 sleep(150ms)，注入前套 PTY 复位前缀
    wait_for_fresh_bash_ready(&state.herdr, &new_term.address).await;
    if let Err(err) = state
        .herdr
        .send_text(&new_term.address, &wrap_shell_reset_command(&cmd))
        .await
    {
        // I-077：发送失败清理刚建空壳（kill + rm），不留孤儿 bash 终端；
        // 按实际清理结果报告，失败时带终端编号要求手动清理（R1 #4）。
        let cleanup_failed =
            terminal_cleanup_failed(&state.herdr, &new_term.address, true).await;
        if cleanup_failed {
            return Err(ApiError::internal(format!(
                "旧终端 `{target}` 已停止，向重建空壳终端 {} 注入宿主默认启动命令失败，清理失败，终端 {} 仍残留，请手动清理，请从「历史会话」恢复（会话 `{session_id}`）：{err}",
                new_term.address, new_term.address
            )));
        }
        return Err(ApiError::internal(format!(
            "旧终端 `{target}` 已停止，向重建空壳终端 {} 注入宿主默认启动命令失败，已清理该终端，请从「历史会话」恢复（会话 `{session_id}`）：{err}",
            new_term.address
        )));
    }

    // R1-1：重建分支同样确认新进程未秒退；探活完成即显式还原 omp config.yml
    // 快照（Drop 兜底），避免 `--model` 把用户默认模型写脏。
    let immediate_exit =
        probe_restarted_shell_for_immediate_exit(&state.herdr, &new_term.address).await;
    if let Some(guard) = omp_guard.as_mut() {
        guard.restore();
    }
    if let Some(snippet) = immediate_exit {
        // C672：按实际清理结果报告（terminal_cleanup_failed），并如实说明旧终端已停。
        let cleanup_failed =
            terminal_cleanup_failed(&state.herdr, &new_term.address, true).await;
        let message = format!(
            "旧终端 `{target}` 已停止，重建终端后进程立即退出回退到 Shell（请从「历史会话」恢复，会话 `{session_id}`）：{snippet}"
        );
        return Err(ApiError::internal(append_cleanup_failure_note(
            message,
            &new_term.address,
            cleanup_failed,
        )));
    }

    let mut view = build_instance_view(&new_term, None, Some(&state.db));
    view.agent = Some(agent);
    view.profile_id = None;
    view.profile_name = None;
    view.profile_dir = None;
    view.managed_by_panel = false;
    view.session_id = Some(session_id);
    view.reused_shell = Some(false);
    Ok((StatusCode::OK, Json(view)))
}
