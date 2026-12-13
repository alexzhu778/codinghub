use super::*;


/// pi 二进制测试注入环境变量（优先 `AGENT_PANEL_PI_BIN`，其次
/// `AGENT_PANEL_PI_AUTH_BIN` 别名）；未设置时走 PATH 上的 `pi`。
pub(super) const PI_BIN_ENV: &str = "AGENT_PANEL_PI_BIN";

pub(super) const PI_AUTH_BIN_ENV: &str = "AGENT_PANEL_PI_AUTH_BIN";

/// pi auth check 硬超时环境变量（秒，测试可调小）；缺省 5s（与既有 pi
/// `--list-models` 探针同口径）。
pub(super) const PI_AUTH_CHECK_TIMEOUT_ENV: &str = "AGENT_PANEL_PI_AUTH_CHECK_TIMEOUT_SECS";

/// opencode 登录终端二进制测试注入环境变量；未设置时走 PATH 的 `opencode`。
pub(super) const OPENCODE_BIN_ENV: &str = "AGENT_PANEL_OPENCODE_BIN";

/// OpenCode agent 级模型缓存文件名（落 `<data_dir>`，与 agy 磁盘缓存同通道）。
pub(super) const OPENCODE_MODELS_CACHE_FILE: &str = "opencode-models-cache.json";


/// `POST /api/v1/agents/pi/login-terminal` 请求体（camelCase）。
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PiLoginTerminalRequest {
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub no_browser: Option<bool>,
    #[serde(default)]
    pub confirm_replace: Option<bool>,
}


/// `GET /api/v1/agents/pi/auth-check?provider=<p>` 查询参数。
#[derive(Debug, Default, Deserialize)]
pub struct PiAuthCheckQuery {
    #[serde(default)]
    pub provider: Option<String>,
}


pub(super) fn validate_pi_provider(raw: Option<&str>) -> Result<String, ApiError> {
    let provider = raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ApiError::bad_request("缺少 provider 参数"))?;
    if PI_LOGIN_PROVIDERS.contains(&provider) {
        Ok(provider.to_string())
    } else {
        Err(ApiError::bad_request(format!(
            "不支持的 provider '{provider}'：仅支持 {}",
            PI_LOGIN_PROVIDERS.join("/")
        )))
    }
}


pub(super) fn pi_binary() -> String {
    for key in [PI_BIN_ENV, PI_AUTH_BIN_ENV] {
        if let Ok(value) = std::env::var(key) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    "pi".to_string()
}


pub(super) fn opencode_login_binary() -> String {
    if let Ok(value) = std::env::var(OPENCODE_BIN_ENV) {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    "opencode".to_string()
}


/// 只读识别 `~/.pi/agent/auth.json` 中某 provider 的凭据类型：
/// `"api_key" | "oauth" | None`。复用 pi.rs 既有识别函数
/// （[`crate::providers::pi::read_pi_auth_oauth_providers_in`] /
/// [`crate::providers::pi::read_pi_auth_provider_keys_in`] 仅取
/// `Some(_)` 判定，凭据值绝不进入响应或日志）；两者未命中时再按
/// `type` 字段兜底（结构仅含 `type`，其余字段不反序列化、不回传）。
pub(super) fn pi_auth_type_for_provider(user_home: &FsPath, provider: &str) -> Option<&'static str> {
    let dir = crate::providers::pi::pi_family_dir(user_home, AgentKind::Pi);
    if crate::providers::pi::read_pi_auth_oauth_providers_in(&dir)
        .iter()
        .any(|pid| pid == provider)
    {
        return Some("oauth");
    }
    if matches!(
        crate::providers::pi::read_pi_auth_provider_keys_in(&dir).get(provider),
        Some(Some(_))
    ) {
        return Some("api_key");
    }
    #[derive(Deserialize)]
    struct TypeOnlyEntry {
        #[serde(rename = "type", default)]
        auth_type: Option<String>,
    }
    let bytes = std::fs::read(dir.join("auth.json")).ok()?;
    let map: BTreeMap<String, TypeOnlyEntry> = serde_json::from_slice(&bytes).ok()?;
    let raw = map
        .get(provider)?
        .auth_type
        .as_deref()?
        .trim()
        .to_ascii_lowercase();
    match raw.as_str() {
        "api_key" => Some("api_key"),
        "oauth" => Some("oauth"),
        _ => None,
    }
}


/// 阶段 137 C605：登录终端名冲突处理策略——
/// 1. 活动终端中已有同名且带相同 `agent_panel.purpose` 标签 → 直接复用（`Reuse(address)`），不新开；
/// 2. 活动终端中无同名 → 用原名新开（`Spawn(base_name)`）；
/// 3. 活动终端中已有同名但不带该登录标签 → 追加 `-2`, `-3`, ... 后缀避免冲突。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum LoginTerminalPlan {
    Reuse(String),
    Spawn(String),
}


pub(super) fn plan_login_terminal_from_list(
    terminals: &[crate::herdr::HerdrTerminal],
    base_name: &str,
    expected_purpose: &str,
) -> LoginTerminalPlan {
    let mut occupied_names = std::collections::HashSet::new();
    for term in terminals {
        if term.state.eq_ignore_ascii_case("exited") || term.state.eq_ignore_ascii_case("closed") {
            continue;
        }
        let Some(name) = term.name.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        if name == base_name
            && term
                .labels
                .get("agent_panel.purpose")
                .map(String::as_str)
                == Some(expected_purpose)
        {
            return LoginTerminalPlan::Reuse(term.address.clone());
        }
        occupied_names.insert(name.to_string());
    }
    if !occupied_names.contains(base_name) {
        return LoginTerminalPlan::Spawn(base_name.to_string());
    }
    for idx in 2..=999 {
        let candidate = format!("{base_name}-{idx}");
        if !occupied_names.contains(&candidate) {
            return LoginTerminalPlan::Spawn(candidate);
        }
    }
    LoginTerminalPlan::Spawn(format!("{base_name}-{}", chrono::Utc::now().timestamp()))
}


pub(super) async fn resolve_login_terminal_plan(
    state: &AppState,
    base_name: &str,
    expected_purpose: &str,
) -> LoginTerminalPlan {
    let terminals = state.herdr.list_terminals(false).await.unwrap_or_default();
    plan_login_terminal_from_list(&terminals, base_name, expected_purpose)
}


/// `POST /api/v1/agents/pi/login-terminal`：已存 api_key 且未确认取代时
/// 409 拒止（不开终端）；通过后以 argv 数组拉起 `pi auth login <provider>`
/// 终端，绝不拼 shell、绝不导出凭据。
pub async fn pi_login_terminal(
    State(state): State<AppState>,
    body: Bytes,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let req: PiLoginTerminalRequest = if body.is_empty() {
        PiLoginTerminalRequest::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|e| ApiError::bad_request(format!("无效的登录终端请求体: {e}")))?
    };
    let provider = validate_pi_provider(req.provider.as_deref())?;
    let auth_type = pi_auth_type_for_provider(&state.config.user_home, &provider);
    if auth_type == Some("api_key") && req.confirm_replace != Some(true) {
        return Ok((
            StatusCode::CONFLICT,
            Json(json!({
                "error": "登录会取代已保存的 key",
                "authType": "api_key",
            })),
        ));
    }
    let mut argv = vec![
        pi_binary(),
        "auth".to_string(),
        "login".to_string(),
        provider.clone(),
    ];
    if req.no_browser == Some(true) {
        argv.push("--no-browser".to_string());
    }
    let base_name = format!("pi-login-{provider}");
    let term_name = match resolve_login_terminal_plan(&state, &base_name, "pi-login").await {
        LoginTerminalPlan::Reuse(addr) => {
            return Ok((
                StatusCode::OK,
                Json(json!({
                    "paneId": addr,
                    "provider": provider,
                    "authType": auth_type,
                    "reused": true,
                })),
            ));
        }
        LoginTerminalPlan::Spawn(name) => name,
    };
    let mut labels = BTreeMap::new();
    labels.insert("agent_panel.managed".to_string(), "true".to_string());
    labels.insert("agent_panel.agent".to_string(), "pi".to_string());
    labels.insert("agent_panel.purpose".to_string(), "pi-login".to_string());
    labels.insert("agent_panel.pi_provider".to_string(), provider.clone());
    let term = state
        .herdr
        .run_terminal(RunTerminalParams {
            argv,
            cwd: state.config.user_home.display().to_string(),
            name: Some(term_name),
            env: BTreeMap::new(),
            labels,
            outlive_parent: true,
            no_parent: true,
            no_notify: true,
        })
        .await?;
    Ok((
        StatusCode::OK,
        Json(json!({
            "paneId": term.address,
            "provider": provider,
            "authType": auth_type,
            "reused": false,
        })),
    ))
}


pub(super) fn pi_auth_check_timeout() -> Duration {
    std::env::var(PI_AUTH_CHECK_TIMEOUT_ENV)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .map(Duration::from_secs)
        .unwrap_or(Duration::from_secs(5))
}


/// 把 `pi auth check --json` 的状态词归一为 `ready | not_ready | invalid`。
pub(super) fn map_pi_auth_status_token(token: &str) -> Option<&'static str> {
    let normalized = token
        .trim()
        .to_ascii_lowercase()
        .replace('-', "_")
        .replace(' ', "_");
    match normalized.as_str() {
        "ready" | "ok" | "valid" | "success" | "successful" | "authenticated" | "logged_in"
        | "loggedin" | "is_authenticated" => Some("ready"),
        "not_ready" | "notready" | "missing" | "not_logged_in" | "unauthenticated"
        | "no_credentials" | "not_authenticated" | "logged_out" | "expired" => {
            Some("not_ready")
        }
        "invalid" | "error" | "failed" | "failure" | "unknown" => Some("invalid"),
        _ => None,
    }
}


/// 解析 auth check 输出：优先 JSON 的状态词 / 布尔标记，其次可读文本，
/// 最后按退出码兜底（成功且空输出视作 ready，成功但不可解析为 invalid，
/// 非零退出不可解析为 not_ready）。输出原文绝不进入响应。
pub(super) fn pi_auth_check_status_from_output(exit_success: bool, stdout: &str) -> &'static str {
    let text = stdout.trim();
    if let Ok(value) = serde_json::from_str::<Value>(text) {
        if let Some(obj) = value.as_object() {
            for key in ["status", "state", "result", "authStatus", "checkStatus"] {
                if let Some(word) = obj.get(key).and_then(Value::as_str) {
                    if let Some(mapped) = map_pi_auth_status_token(word) {
                        return mapped;
                    }
                }
            }
            for key in [
                "ready",
                "ok",
                "valid",
                "authenticated",
                "loggedIn",
                "logged_in",
                "isAuthenticated",
            ] {
                if let Some(flag) = obj.get(key).and_then(Value::as_bool) {
                    return if flag { "ready" } else { "not_ready" };
                }
            }
        }
    }
    let lower = text.to_ascii_lowercase();
    if lower.contains("not_ready")
        || lower.contains("not ready")
        || lower.contains("not logged")
        || lower.contains("unauthenticated")
        || lower.contains("no credential")
        || lower.contains("logged_out")
        || lower.contains("logged out")
    {
        return "not_ready";
    }
    if lower.contains("invalid") {
        return "invalid";
    }
    if lower.contains("missing") {
        return "not_ready";
    }
    if lower.contains("ready") || lower.contains("authenticated") {
        return "ready";
    }
    if exit_success {
        if text.is_empty() {
            "ready"
        } else {
            "invalid"
        }
    } else {
        "not_ready"
    }
}


/// 执行 `pi auth check --provider <p> --json --no-refresh`（硬超时；超时 /
/// 拉起失败一律 `invalid`；stdout/stderr 并发排空防死锁、内容不外泄）。
pub(super) async fn run_pi_auth_check(provider: &str, user_home: &FsPath) -> &'static str {
    let mut child = match tokio::process::Command::new(pi_binary())
        .args(["auth", "check", "--provider", provider, "--json", "--no-refresh"])
        .env("HOME", user_home)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return "invalid",
    };
    let mut stdout_pipe = child.stdout.take();
    let stdout_task = tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        if let Some(pipe) = stdout_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut buf).await;
        }
        buf
    });
    let mut stderr_pipe = child.stderr.take();
    let stderr_task = tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        if let Some(pipe) = stderr_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut buf).await;
        }
        buf
    });
    match tokio::time::timeout(pi_auth_check_timeout(), child.wait()).await {
        Ok(Ok(status)) => {
            let stdout = stdout_task.await.unwrap_or_default();
            let _ = stderr_task.await;
            pi_auth_check_status_from_output(status.success(), &String::from_utf8_lossy(&stdout))
        }
        Ok(Err(_)) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            // 不等待读任务收 EOF：被杀子进程的孙进程可能仍占着管道，
            // 等它自然退出会让超时形同虚设；直接 abort 读任务。
            stdout_task.abort();
            stderr_task.abort();
            "invalid"
        }
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            stdout_task.abort();
            stderr_task.abort();
            "invalid"
        }
    }
}


/// `GET /api/v1/agents/pi/auth-check?provider=<p>`：只读检测登录状态，
/// 响应仅含 provider / status / authType，零凭据。
pub async fn pi_auth_check(
    State(state): State<AppState>,
    Query(query): Query<PiAuthCheckQuery>,
) -> Result<Json<Value>, ApiError> {
    let provider = validate_pi_provider(query.provider.as_deref())?;
    let auth_type = pi_auth_type_for_provider(&state.config.user_home, &provider);
    let status = run_pi_auth_check(&provider, &state.config.user_home).await;
    Ok(Json(json!({
        "provider": provider,
        "status": status,
        "authType": auth_type,
    })))
}


/// `POST /api/v1/agents/opencode/login-terminal`：拉起 `opencode auth login`
/// 终端（argv 数组，绝不 `auth export`、绝不做副本）。
pub async fn opencode_login_terminal(
    State(state): State<AppState>,
) -> Result<Json<Value>, ApiError> {
    let term_name = match resolve_login_terminal_plan(&state, "opencode-login", "opencode-login").await {
        LoginTerminalPlan::Reuse(addr) => {
            return Ok(Json(json!({ "paneId": addr, "reused": true })));
        }
        LoginTerminalPlan::Spawn(name) => name,
    };
    let mut labels = BTreeMap::new();
    labels.insert("agent_panel.managed".to_string(), "true".to_string());
    labels.insert("agent_panel.agent".to_string(), "opencode".to_string());
    labels.insert(
        "agent_panel.purpose".to_string(),
        "opencode-login".to_string(),
    );
    let term = state
        .herdr
        .run_terminal(RunTerminalParams {
            argv: vec![
                opencode_login_binary(),
                "auth".to_string(),
                "login".to_string(),
            ],
            cwd: state.config.user_home.display().to_string(),
            name: Some(term_name),
            env: BTreeMap::new(),
            labels,
            outlive_parent: true,
            no_parent: true,
            no_notify: true,
        })
        .await?;
    Ok(Json(json!({ "paneId": term.address, "reused": false })))
}


/// OpenCode agent 级模型磁盘缓存（`<data_dir>/opencode-models-cache.json`）：
/// 供 `GET default-runtime-settings` 秒返缓存、刷新失败回退读取。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OpencodeModelsCache {
    pub models: Vec<RuntimeModelOption>,
    pub updated_at: String,
}


pub(crate) fn opencode_models_cache_path(data_dir: &FsPath) -> PathBuf {
    data_dir.join(OPENCODE_MODELS_CACHE_FILE)
}


/// 读取已有 OpenCode 模型缓存；文件缺失 / 损坏 → `None`（视作从未刷新）。
pub(crate) fn load_opencode_models_cache(data_dir: &FsPath) -> Option<OpencodeModelsCache> {
    let bytes = std::fs::read(opencode_models_cache_path(data_dir)).ok()?;
    serde_json::from_slice(&bytes).ok()
}


/// 原子落盘 OpenCode 模型缓存并返回落盘时间戳（ISO）；空列表拒绝写入，
/// 防止一次空探测抹掉既有缓存。
pub(crate) fn save_opencode_models_cache(
    data_dir: &FsPath,
    models: &[RuntimeModelOption],
) -> anyhow::Result<String> {
    if models.is_empty() {
        anyhow::bail!("cannot write empty opencode models cache");
    }
    let updated_at = Utc::now().to_rfc3339();
    let payload = OpencodeModelsCache {
        models: models.to_vec(),
        updated_at: updated_at.clone(),
    };
    let bytes = serde_json::to_vec_pretty(&payload)?;
    backup::atomic_write_file(&opencode_models_cache_path(data_dir), &bytes, true)?;
    Ok(updated_at)
}


pub(super) fn sanitize_opencode_models_error(message: &str) -> String {
    let cleaned: String = message
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim();
    if trimmed.is_empty() {
        "opencode models 执行失败".to_string()
    } else {
        trimmed.chars().take(300).collect()
    }
}


pub(super) fn opencode_models_fallback_response(
    previous: Option<&OpencodeModelsCache>,
    error: String,
) -> Json<Value> {
    let (models, updated_at) = match previous {
        Some(cache) => (cache.models.clone(), Some(cache.updated_at.clone())),
        None => (Vec::new(), None),
    };
    Json(json!({
        "models": models,
        "fromCache": true,
        "updatedAt": updated_at,
        "error": sanitize_opencode_models_error(&error),
    }))
}


/// `POST /api/v1/agents/opencode/refresh-models`：实时执行
/// `opencode models`（带超时；`AGENT_PANEL_OPENCODE_MODELS_BIN` 可注入
/// 假二进制），成功持久化缓存并返回 `fromCache: false`；失败 / 超时回退
/// 已有缓存返回 `fromCache: true` 与脱敏错误，绝不 500 化。
pub async fn refresh_opencode_models(
    State(state): State<AppState>,
) -> Result<Json<Value>, ApiError> {
    let data_dir = state.config.data_dir.clone();
    let user_home = state.config.user_home.clone();
    let previous = load_opencode_models_cache(&data_dir);
    let live_command = load_agent_config_for_paths(AgentKind::Opencode, &data_dir, &user_home)
        .map(|config| config.models.effective(None).1)
        .unwrap_or(None);
    let models = match opencode_cli_models(live_command.as_deref(), &user_home).await {
        Ok(models) if !models.is_empty() => models,
        Ok(_) => {
            return Ok(opencode_models_fallback_response(
                previous.as_ref(),
                "`opencode models` 未解析到任何模型行".to_string(),
            ));
        }
        Err(err) => {
            return Ok(opencode_models_fallback_response(
                previous.as_ref(),
                format!("`opencode models` 探测失败: {err}"),
            ));
        }
    };
    // 与既有单卡通道同口径：直播行仅补宿主声明的逐模型 variants，
    // 绝不增删/改名直播条目。
    let enrich_home = user_home.clone();
    let models = tokio::task::spawn_blocking(move || {
        let mut models = models;
        enrich_opencode_live_models_with_host_variants(&enrich_home, &mut models);
        models
    })
    .await
    .map_err(|e| ApiError::internal(format!("opencode variant enrich task failed: {e}")))?;
    let updated_at = match save_opencode_models_cache(&data_dir, &models) {
        Ok(ts) => ts,
        Err(err) => {
            return Ok(opencode_models_fallback_response(
                previous.as_ref(),
                format!("模型缓存落盘失败: {err}"),
            ));
        }
    };
    // 同步刷新各 OpenCode 卡的持久化模型缓存（尽力而为，失败不回滚磁盘缓存）。
    if let Ok(summaries) = state.db.list_profiles(Some(AgentKind::Opencode)) {
        for summary in &summaries {
            let _ = state.db.set_profile_cached_models(&summary.id, Some(&models));
        }
    }
    Ok(Json(json!({
        "models": models,
        "fromCache": false,
        "updatedAt": updated_at,
        "error": Value::Null,
    })))
}


/// D-017：读取五家当前生效的账号目录清单及各自落盘文件路径
/// （落盘 JSON 实时生效，未落盘时回内置默认）。
pub async fn list_account_manifests(
    State(state): State<AppState>,
) -> Result<Json<Value>, ApiError> {
    let data_dir = state.config.data_dir.clone();
    let rows = tokio::task::spawn_blocking(
        move || -> anyhow::Result<Vec<(AgentKind, AccountManifest, std::path::PathBuf)>> {
            let mut rows = Vec::new();
            for agent in ZERO_COPY_AGENTS {
                let manifest = load_manifest(&data_dir, *agent)?;
                let path = data_dir
                    .join("account-manifests")
                    .join(format!("{}.json", agent.as_str()));
                rows.push((*agent, manifest, path));
            }
            Ok(rows)
        },
    )
    .await
    .map_err(|e| ApiError::internal(format!("manifest load task failed: {e}")))?
    .map_err(|e| ApiError::internal(e.to_string()))?;

    let mut manifests = Vec::new();
    let mut files = serde_json::Map::new();
    for (agent, manifest, path) in rows {
        files.insert(
            agent.as_str().to_string(),
            Value::String(path.display().to_string()),
        );
        manifests.push(
            serde_json::to_value(&manifest)
                .map_err(|e| ApiError::internal(format!("manifest serialize failed: {e}")))?,
        );
    }
    Ok(Json(json!({ "manifests": manifests, "files": files })))
}
