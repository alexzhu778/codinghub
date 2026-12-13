use super::*;

// I-094：Claude 伪造查额常量（内部 OAuth usage 端点 + 伪造 CLI UA）已随
// 伪造查额/代发刷新函数整体物理拆除。

/// D-017 零拷贝账号目录环境变量：零拷贝卡在 `payload.extra_env` 中以
/// `PANEL_ACCOUNT_DIR=<dir>` 绑定固定账号目录（与 S1 `account_dirs` 的
/// `ACCOUNT_DIR_ENV` 同值，S1 落地后可归并引用）。
pub(super) const PANEL_ACCOUNT_DIR_ENV: &str = "PANEL_ACCOUNT_DIR";

/// D-017 宿主默认目录哨兵：绑定宿主主号目录的零拷贝卡以此占位。
pub(super) const HOST_DEFAULT_DIR_SENTINEL: &str = "__HOST_DEFAULT__";


/// Per-agent async mutex serializing OAuth refresh and account switching so background
/// quota/token refreshes never race with single-use refresh token rotation during a switch.
pub fn agent_switch_lock(agent: AgentKind) -> Arc<TokioMutex<()>> {
    static LOCKS: OnceLock<StdMutex<HashMap<AgentKind, Arc<TokioMutex<()>>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(|| StdMutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .entry(agent)
        .or_insert_with(|| Arc::new(TokioMutex::new(())))
        .clone()
}


/// Ensure OAuth access tokens are fresh (acquires per-agent serialization lock).
pub async fn ensure_fresh_oauth_payload(
    state: &AppState,
    row: &ProfileRow,
    payload: &mut SecretPayload,
    force_refresh: bool,
) -> Result<bool> {
    let lock = agent_switch_lock(row.summary.agent);
    let _guard = lock.lock().await;
    ensure_fresh_oauth_payload_unlocked(state, row, payload, force_refresh).await
}


/// Inner implementation for callers that already hold `agent_switch_lock(agent)`.
pub async fn ensure_fresh_oauth_payload_unlocked(
    state: &AppState,
    row: &ProfileRow,
    payload: &mut SecretPayload,
    force_refresh: bool,
) -> Result<bool> {
    match row.summary.agent {
        // D-015 方案 A1：Antigravity 凭据由原版 agy CLI 自动续期，面板零代发刷新。
        AgentKind::Antigravity => {
            if force_refresh {
                bail!("Antigravity 凭据由原版 agy CLI 自动续期，面板不再代发刷新请求");
            }
            Ok(false)
        }
        // I-094 / D-017：Claude 凭据由固定账号目录内的原版 claude CLI 自动续期，
        // 面板零代发刷新（消除 RT 双端重放）。
        AgentKind::Claude => {
            if force_refresh {
                bail!("Claude 凭据由原版 claude CLI 自动续期，面板不再代发刷新请求");
            }
            Ok(false)
        }
        AgentKind::Codex => ensure_fresh_codex(state, row, payload, force_refresh).await,
        AgentKind::Grok => ensure_fresh_grok(state, row, payload, force_refresh).await,
        AgentKind::Kimi => ensure_fresh_kimi(state, row, payload, force_refresh).await,
        AgentKind::Copilot => {
            if force_refresh {
                bail!("GitHub Copilot 使用长期 GitHub OAuth Token，无需手动刷新续期");
            }
            Ok(false)
        }
        AgentKind::Gemini
        | AgentKind::Zcode
        | AgentKind::Pi
        | AgentKind::Omp
        | AgentKind::Opencode
        | AgentKind::Devin
        | AgentKind::Muse => {
            if force_refresh {
                bail!("{} 暂不支持控制面自动续期 Token", row.summary.agent);
            }
            Ok(false)
        }
    }
}


// ---- D-017 zero-copy account dirs: disk is the single source of truth ----

/// D-017：零拷贝卡片的活凭据所在目录；`__HOST_DEFAULT__` 哨兵解析为各平台
/// 宿主默认目录，使宿主主号卡保持磁盘直读宿主活文件。未携带
/// `PANEL_ACCOUNT_DIR`（含空白值）时返回 None，调用方按存量旧快照卡回退。
pub(super) fn zero_copy_target_dir(
    agent: AgentKind,
    payload: &SecretPayload,
    user_home: &Path,
) -> Option<PathBuf> {
    let raw = payload.extra_env.get(PANEL_ACCOUNT_DIR_ENV)?.trim();
    if raw.is_empty() {
        return None;
    }
    if raw == HOST_DEFAULT_DIR_SENTINEL {
        return match agent {
            AgentKind::Kimi => Some(KimiProvider::resolve_live_dir(user_home)),
            AgentKind::Codex => Some(user_home.join(".codex")),
            AgentKind::Grok => Some(user_home.join(".grok")),
            _ => None,
        };
    }
    Some(PathBuf::from(raw))
}


/// D-017：零拷贝卡片账号目录内的活凭据文件相对路径（注意 Codex 的
/// payload 快照键带宿主相对 `.codex/` 前缀，账号目录内不含该前缀）。
pub(super) fn zero_copy_live_file(
    agent: AgentKind,
    payload: &SecretPayload,
    user_home: &Path,
) -> Option<PathBuf> {
    let dir = zero_copy_target_dir(agent, payload, user_home)?;
    let rel = match agent {
        AgentKind::Codex => "auth.json",
        AgentKind::Grok => GROK_AUTH_KEY,
        AgentKind::Kimi => {
            // Prefer the v2 managed credentials file when present, then
            // fall back to the legacy flat credentials file in the same
            // bound directory.
            if dir.join(KIMI_CODE_CREDENTIALS_KEY).is_file() {
                KIMI_CODE_CREDENTIALS_KEY
            } else if dir.join(KIMI_CREDENTIALS_KEY).is_file() {
                KIMI_CREDENTIALS_KEY
            } else {
                KIMI_CODE_CREDENTIALS_KEY
            }
        }
        _ => return None,
    };
    Some(dir.join(rel))
}


/// D-017：读取零拷贝卡片账号目录里的最新活凭据 JSON；文件缺失或损坏时
/// 返回 None，调用方安全回退加密快照副本。
pub(super) fn zero_copy_live_json(agent: AgentKind, payload: &SecretPayload, user_home: &Path) -> Option<Value> {
    let path = zero_copy_live_file(agent, payload, user_home)?;
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}


pub(super) fn read_trimmed_nonempty_text_file(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let trimmed = text.trim().to_string();
    (!trimmed.is_empty()).then_some(trimmed)
}


pub(super) fn paths_equal_for_live_scan(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    let normalize = |path: &Path| {
        std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    };
    if normalize(left) == normalize(right) {
        return true;
    }
    left.to_string_lossy().trim_end_matches('/')
        == right.to_string_lossy().trim_end_matches('/')
}


pub(super) fn cmdline_belongs_to_agent(words: &[String], agent: AgentKind) -> bool {
    let Some(first) = words.first() else {
        return false;
    };
    let first_token = first.split_whitespace().next().unwrap_or(first.as_str());
    let base = first_token.rsplit('/').next().unwrap_or(first_token);
    match agent {
        AgentKind::Codex => {
            base == "codex" || base.starts_with("codex-") || first_token.ends_with("/codex")
        }
        AgentKind::Grok => {
            base == "grok" || base.starts_with("grok-") || first_token.ends_with("/grok")
        }
        _ => false,
    }
}


/// Linux-only live scan: a native Codex/Grok CLI process is alive for
/// `target_dir` when some `/proc/<pid>` (under the injectable
/// `proc_root`, so offline tests can use a fake tree) runs the
/// corresponding CLI binary and its `environ` binds
/// `CODEX_HOME=<target_dir>` / `GROK_HOME=<target_dir>`. Permission
/// errors and vanished processes are safely ignored.
pub(crate) fn has_live_native_cli_process(
    proc_root: &Path,
    agent: AgentKind,
    target_dir: &Path,
) -> bool {
    let env_key = match agent {
        AgentKind::Codex => "CODEX_HOME",
        AgentKind::Grok => "GROK_HOME",
        _ => return false,
    };
    let Ok(entries) = std::fs::read_dir(proc_root) else {
        return false;
    };
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        if pid == std::process::id() {
            continue;
        }
        let proc_dir = entry.path();
        let Ok(cmdline) = std::fs::read(proc_dir.join("cmdline")) else {
            continue;
        };
        let words: Vec<String> = cmdline
            .split(|&byte| byte == 0)
            .filter(|word| !word.is_empty())
            .map(|word| String::from_utf8_lossy(word).into_owned())
            .collect();
        if !cmdline_belongs_to_agent(&words, agent) {
            continue;
        }
        let Ok(environ) = std::fs::read(proc_dir.join("environ")) else {
            continue;
        };
        let prefix = format!("{env_key}=");
        let bound = environ.split(|&byte| byte == 0).any(|item| {
            let Ok(text) = std::str::from_utf8(item) else {
                return false;
            };
            let Some(value) = text.strip_prefix(&prefix) else {
                return false;
            };
            !value.trim().is_empty() && paths_equal_for_live_scan(Path::new(value), target_dir)
        });
        if bound {
            return true;
        }
    }
    false
}


#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn has_live_codex_cli_process(proc_root: &Path, target_dir: &Path) -> bool {
    has_live_native_cli_process(proc_root, AgentKind::Codex, target_dir)
}


#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn has_live_grok_cli_process(proc_root: &Path, target_dir: &Path) -> bool {
    has_live_native_cli_process(proc_root, AgentKind::Grok, target_dir)
}


/// Panel custody skip judgement: true when a live native CLI owns the
/// bound directory, so the panel must not race its OAuth refresh-token
/// rotation.
pub(crate) fn should_skip_panel_oauth_refresh(
    proc_root: &Path,
    agent: AgentKind,
    target_dir: &Path,
) -> bool {
    has_live_native_cli_process(proc_root, agent, target_dir)
}


pub(super) fn live_native_cli_skip_message(agent: AgentKind, target_dir: &Path) -> String {
    format!(
        "检测到存活的原生 {agent} CLI 进程正在使用目录 {}，已跳过面板代刷 OAuth Refresh Token 以避免 RT 并发竞争吊销；保留磁盘现态，请等待原生 CLI 自行续期",
        target_dir.display()
    )
}


/// When a live native CLI owns `target_dir`, preserve the on-disk
/// state: forced refreshes fail with an explicit skip message, while
/// opportunistic refreshes return `Ok(true)` (skip) without touching
/// any credential.
pub(super) fn panel_refresh_skip_for_live_native(
    proc_root: &Path,
    agent: AgentKind,
    target_dir: &Path,
    force_refresh: bool,
) -> Result<bool> {
    if should_skip_panel_oauth_refresh(proc_root, agent, target_dir) {
        if force_refresh {
            bail!("{}", live_native_cli_skip_message(agent, target_dir));
        }
        return Ok(true);
    }
    Ok(false)
}


pub(super) fn parse_rfc3339_or_ms_ts(val: &Value) -> Option<i64> {
    if let Some(n) = val.as_i64() {
        return Some(if n > 10_000_000_000 { n } else { n * 1000 });
    }
    if let Some(s) = val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
            return Some(dt.timestamp_millis());
        }
    }
    None
}


pub(super) fn jwt_exp_ms(token: &str) -> Option<i64> {
    let (exp, _) = inspect_jwt(token)?;
    let raw = exp?;
    Some(if raw > 10_000_000_000 {
        raw
    } else {
        raw * 1000
    })
}


/// Before switching away from an active default or isolated instance, capture any newer
/// rotated OAuth refresh/access tokens written to disk by the live CLI back into the
/// vault record. Strictly verifies account identity and expiry monotonicity so stale or
/// foreign credentials can never overwrite a fresher vault record.
pub fn sync_live_oauth_back_to_profile(
    state: &AppState,
    profile_id: &str,
    agent: AgentKind,
    source_dir: &Path,
    is_isolated_dir: bool,
) -> Result<bool> {
    let Some(row) = state.db.get_profile(profile_id)? else {
        return Ok(false);
    };
    if row.summary.agent != agent {
        return Ok(false);
    }
    let cipher_text = std::str::from_utf8(&row.encrypted_payload)
        .context("invalid utf-8 in encrypted payload")?;
    let mut payload: SecretPayload = state.crypto.decrypt_json(cipher_text)?;

    let (changed, new_hint) = match agent {
        // D-017 零拷贝（I-094）：Claude 凭据由固定账号目录内的原版 claude CLI
        // 自管，面板绝不把 live token 回写进 SQLite（对齐 Antigravity）。
        AgentKind::Claude => (false, None),
        AgentKind::Codex => sync_codex_live_oauth(&mut payload, source_dir, is_isolated_dir)?,
        // D-015 方案 A1：Antigravity 零拷贝 —— 凭据保留在各账号目录内由原版 agy
        // 管理，面板绝不把 live token 回写进 DB（零回写）。
        AgentKind::Antigravity => (false, None),
        AgentKind::Grok => sync_grok_live_oauth(&mut payload, source_dir, is_isolated_dir)?,
        // I-089：Kimi 凭据优先以宿主活文件为准回采进库（单调更新）。
        AgentKind::Kimi => sync_kimi_live_oauth(&mut payload, source_dir, is_isolated_dir)?,
        _ => (false, None),
    };

    if !changed {
        return Ok(false);
    }

    let encrypted = state.crypto.encrypt_json(&payload)?;
    let now = Utc::now().to_rfc3339();
    state.db.update_payload(
        &row.summary.id,
        encrypted.as_bytes(),
        new_hint.as_deref(),
        &now,
    )?;
    tracing::info!(
        "synced rotated live OAuth credentials back into profile '{}' ({}) before switch",
        row.summary.name,
        agent
    );
    Ok(true)
}


pub(super) fn persist_synced_payload(
    state: &AppState,
    row: &ProfileRow,
    payload: &SecretPayload,
    hint: Option<String>,
) -> Result<()> {
    let encrypted = state.crypto.encrypt_json(payload)?;
    let now = Utc::now().to_rfc3339();
    state
        .db
        .update_payload(&row.summary.id, encrypted.as_bytes(), hint.as_deref(), &now)?;
    Ok(())
}


/// Resolve the vendor quota target for a third-party API-key profile from
/// its effective `base_url`, falling back to `piProviderId` and (when
/// `base_url` is absent/empty) `presetId == "opencode-go"`.
pub(crate) fn resolve_api_vendor_quota_target(
    row: &ProfileRow,
    payload: &SecretPayload,
) -> Option<ApiVendorQuotaTarget> {
    let base_url = payload
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            row.summary
                .base_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        });
    if let Some(target) = classify_api_vendor_quota_target(base_url) {
        return Some(target);
    }
    let pi_provider = payload
        .provider_options
        .get("piProviderId")
        .map(String::as_str)
        .or_else(|| payload.provider_options.get("providerId").map(String::as_str))
        .or(row.summary.pi_provider_id.as_deref());
    // C676 #4 guard: the bare `opencode` provider id maps to the Go quota
    // target only for empty-base_url cards. A card carrying an explicit
    // non-Go URL (pay-as-you-go `/zen/v1`, relay, …) is authoritative —
    // its URL already failed Go classification above, so it stays
    // unsupported instead of being routed to the Go usage endpoint.
    let bare_opencode_with_url = base_url.is_some()
        && pi_provider
            .map(|p| p.trim().eq_ignore_ascii_case("opencode"))
            .unwrap_or(false);
    if !bare_opencode_with_url {
        if let Some(target) = classify_pi_provider_quota_target(pi_provider) {
            return Some(target);
        }
    }
    if base_url.is_none()
        && payload.provider_options.get("presetId").map(|s| s.trim()).is_some_and(|p| {
            p.eq_ignore_ascii_case("opencode-go") || p.eq_ignore_ascii_case("opencode")
        })
    {
        return Some(ApiVendorQuotaTarget::OpenCodeGo);
    }
    None
}


/// I-173 方案 ②：为一张 OpenCode `LiveSnapshot` 卡在同一面板保险库内寻找可
/// 复用的 OpenCode Go API 档案。返回 `(api_key, source_profile_name)`，仅用于
/// 本次即时查询——零凭据复制、零凭据回写、零卡片改写。遍历所有平台档案
/// （`pi` / `omp` / `opencode` / `claude` / `codex` …），确定性排序：
/// 非 `test-full-copy` 标签优先 → `is_active_default` 优先 → OpenCode/Pi/Omp
/// 优先 → `id` 字典序。解密失败或非 Go 目标的候选被静默跳过。
pub(super) fn find_linked_opencode_go_api_key(
    state: &AppState,
    exclude_profile_id: &str,
) -> Option<(String, String)> {
    let mut candidates: Vec<(bool, bool, bool, String)> = Vec::new();
    for summary in state.db.list_profiles(None).ok()? {
        if summary.id == exclude_profile_id || summary.auth_kind != AuthKind::ApiKey {
            continue;
        }
        let is_test_full_copy = summary
            .tags
            .iter()
            .any(|tag| tag.trim().eq_ignore_ascii_case("test-full-copy"));
        let preferred_agent = matches!(
            summary.agent,
            AgentKind::Opencode | AgentKind::Pi | AgentKind::Omp
        );
        candidates.push((
            is_test_full_copy,
            !summary.is_active_default,
            !preferred_agent,
            summary.id.clone(),
        ));
    }
    candidates.sort();

    for (_, _, _, profile_id) in candidates {
        let Some(row) = state.db.get_profile(&profile_id).ok().flatten() else {
            continue;
        };
        let Ok(encoded) = std::str::from_utf8(&row.encrypted_payload) else {
            continue;
        };
        let Ok(payload) = state.crypto.decrypt_json::<SecretPayload>(encoded) else {
            continue;
        };
        if resolve_api_vendor_quota_target(&row, &payload)
            != Some(ApiVendorQuotaTarget::OpenCodeGo)
        {
            continue;
        }
        let Some(api_key) = payload
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|key| !key.is_empty())
        else {
            continue;
        };
        return Some((api_key.to_string(), row.summary.name.clone()));
    }
    None
}


/// Route third-party API-key profiles to their vendor balance / coding-plan quota
/// endpoint. The plaintext api_key is only ever sent in the Authorization header and
/// must never appear in any error string or log line produced here.
pub async fn fetch_api_vendor_quota(
    http: &reqwest::Client,
    row: &ProfileRow,
    payload: &SecretPayload,
    updated_at: String,
) -> Result<QuotaSnapshot> {
    fetch_api_vendor_quota_inner(http, row, payload, updated_at, None).await
}


/// 阶段 135 S2a（C568）：API 账号池条目单次查额入口。先以现行纯分类器
/// `classify_api_vendor_quota_target`（按 `base_url`）与
/// `classify_pi_provider_quota_target`（按 Pi provider id 兜底）路由，
/// 命中后委托 `fetch_api_vendor_quota_inner` 复用既有厂商余额端点——
/// 一个池条目只构造一张合成卡、只发一次查额请求，绝不逐张受管卡重复查询。
/// `quota_url_override` 仅对 OpenCode Go 目标生效（loopback mock 注入面，
/// 与 `fetch_api_vendor_quota_inner` 既有 override 语义一致），生产端点
/// 常量（`OPENCODE_GO_USAGE_URL` 等）零改动。
pub async fn fetch_api_pool_entry_quota(
    http: &reqwest::Client,
    api_key: &str,
    base_url: Option<&str>,
    provider_id: Option<&str>,
    quota_url_override: Option<&str>,
    updated_at: String,
) -> Result<QuotaSnapshot> {
    let target = classify_api_vendor_quota_target(base_url).or_else(|| {
        // Same bare-`opencode` guard as `resolve_api_vendor_quota_target`:
        // explicit non-Go URLs never fall back to the Go quota target.
        let bare_opencode_with_url = base_url
            .map(str::trim)
            .is_some_and(|u| !u.is_empty())
            && provider_id
                .map(|p| p.trim().eq_ignore_ascii_case("opencode"))
                .unwrap_or(false);
        if bare_opencode_with_url {
            None
        } else {
            classify_pi_provider_quota_target(provider_id)
        }
    });
    let Some(_target) = target else {
        return Ok(QuotaSnapshot {
            supported: false,
            plan_tier: Some("API Key".to_string()),
            account_email: None,
            windows: Vec::new(),
            is_forbidden: false,
            error: Some("该 API 供应商暂未开放公开余额查询接口".to_string()),
            updated_at,
        });
    };
    if api_key.trim().is_empty() {
        return Ok(QuotaSnapshot {
            supported: false,
            plan_tier: Some("API Key".to_string()),
            account_email: None,
            windows: Vec::new(),
            is_forbidden: false,
            error: Some("该 API 供应商暂未开放公开余额查询接口".to_string()),
            updated_at,
        });
    }
    // 合成一张最小卡片承载既有路由：agent 仅影响未支持供应商的占位档名，
    // 已命中目标的条目不会走到 unsupported 分支；provider_options 透传
    // piProviderId 使 inner 的 resolve 能与上行分类保持同一兜底口径。
    let now = updated_at.clone();
    let row = ProfileRow {
        summary: crate::models::ProfileSummary {
            id: "api-pool-entry".to_string(),
            agent: AgentKind::Claude,
            name: "API Pool Entry".to_string(),
            auth_kind: AuthKind::ApiKey,
            base_url: base_url
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            model: None,
            credential_hint: None,
            tags: Vec::new(),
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
            pi_provider_id: provider_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            pi_live_enabled: None,
            is_host_default: None,
            host_api_remnants: None,
        },
        encrypted_payload: Vec::new(),
    };
    let mut provider_options: HashMap<String, String> = HashMap::new();
    if let Some(provider) = provider_id.map(str::trim).filter(|s| !s.is_empty()) {
        provider_options.insert("piProviderId".to_string(), provider.to_string());
    }
    let payload = SecretPayload {
        api_key: Some(api_key.to_string()),
        base_url: row.summary.base_url.clone(),
        model: None,
        extra_env: HashMap::new(),
        files: HashMap::new(),
        provider_options,
    };
    fetch_api_vendor_quota_inner(http, &row, &payload, updated_at, quota_url_override).await
}


/// 阶段 137 契约 5：失败保旧合并（形态 B）。
///
/// 当新快照属于「`error.is_some()` 且 `windows` 为空」且旧快照存在非空
/// `windows` 时，保留旧快照的全部字段（含旧 `windows` 与旧 `updatedAt`），
/// 仅把 `error` 更新为新快照的错误文案；其余情形（新快照成功、旧快照为
/// `None`/空 windows）原样返回新快照。账户已退出登录的例外不在此处理：
/// 调用方须先按既有规则清空旧快照（传入 `None`），本函数绝不误保旧值。
pub fn merge_quota_snapshot_preserving_old(
    previous: Option<&QuotaSnapshot>,
    next: QuotaSnapshot,
) -> QuotaSnapshot {
    if next.error.is_some() && next.windows.is_empty() {
        if let Some(prev) = previous.filter(|p| !p.windows.is_empty()) {
            let mut merged = prev.clone();
            merged.error = next.error.clone();
            return merged;
        }
    }
    next
}


/// 阶段 137 契约 5：失败保旧合并（形态 A + B 统一入口）。
///
/// `Err(err)` 先归一为错误快照（空 windows + `error = err` 文案，档位/邮箱
/// 尽量沿用旧快照），再走 [`merge_quota_snapshot_preserving_old`]：旧快照有
/// 非空 windows 时保留旧 windows 与旧 updatedAt、仅更新 error。整体刷新、
/// 单项 profile 查额与 API 池查额三条路径统一调用本函数。
pub fn merge_quota_result_preserving_old(
    previous: Option<&QuotaSnapshot>,
    result: Result<QuotaSnapshot>,
) -> QuotaSnapshot {
    match result {
        Ok(next) => merge_quota_snapshot_preserving_old(previous, next),
        Err(err) => {
            let err_snapshot = QuotaSnapshot {
                supported: previous.map(|p| p.supported).unwrap_or(true),
                plan_tier: previous.and_then(|p| p.plan_tier.clone()),
                account_email: previous.and_then(|p| p.account_email.clone()),
                windows: Vec::new(),
                is_forbidden: false,
                error: Some(err.to_string()),
                updated_at: Utc::now().to_rfc3339(),
            };
            merge_quota_snapshot_preserving_old(previous, err_snapshot)
        }
    }
}


/// Purely on-demand quota fetch for a single profile. Never polls in background.
pub async fn fetch_profile_quota(state: &AppState, row: &ProfileRow) -> Result<QuotaSnapshot> {
    fetch_profile_quota_inner(state, row, None, true).await
}


/// 阶段 137 契约 5：可控续期语义的单卡额度查询入口。
/// 手动刷新传 `allow_oauth_refresh == true`（维持既有行为：查额前机会性续期、
/// Kimi 401 后强制续期一次）；自动刷新传 `false`（绝不触发任何官方登录续期
/// 请求，凭据文件与库内密文零改动，过期/401 直接返回错误快照由保旧合并兜底）。
pub async fn fetch_profile_quota_with_oauth_refresh(
    state: &AppState,
    row: &ProfileRow,
    allow_oauth_refresh: bool,
) -> Result<QuotaSnapshot> {
    fetch_profile_quota_inner(state, row, None, allow_oauth_refresh).await
}


/// 单测专用入口：完整单卡额度查询并允许注入 OpenCode Go usage URL override，
/// 使 I-173 的 LiveSnapshot 复用同库 Go key 路径可用本地 loopback mock 100% 离线实证。
#[cfg(test)]
pub(super) async fn fetch_quota_for_profile_with_overrides(
    state: &AppState,
    row: &ProfileRow,
    opencode_go_url_override: Option<&str>,
) -> Result<QuotaSnapshot> {
    fetch_profile_quota_inner(state, row, opencode_go_url_override, true).await
}


pub(super) async fn fetch_profile_quota_inner(
    state: &AppState,
    row: &ProfileRow,
    opencode_go_url_override: Option<&str>,
    allow_oauth_refresh: bool,
) -> Result<QuotaSnapshot> {
    // Antigravity short-circuit: must fire before any OAuth refresh or network
    // call so the Google internal quota endpoints are never touched. D1 (T307):
    // the snapshot comes from the official `agy usage --json` CLI; deterministic
    // pre-check failures (legacy card, not logged in, missing agy) come back as
    // supported=false snapshots.
    if row.summary.agent == AgentKind::Antigravity {
        return crate::agy_usage::query_profile_quota_via_cli(state, row).await;
    }
    let encoded =
        std::str::from_utf8(&row.encrypted_payload).context("corrupted encrypted payload utf8")?;
    let mut payload = state
        .crypto
        .decrypt_json::<SecretPayload>(encoded)
        .context("failed to decrypt profile payload")?;

    let updated_at = Utc::now().to_rfc3339();

    // 阶段 137 契约 5：自动刷新绝不触发官方登录续期——`allow_oauth_refresh`
    // 为 false 时整段跳过（不发任何续期请求、不回写凭据），直接以现有令牌
    // 继续查额；遇过期由下游错误快照（形态 B）经保旧合并不误伤旧值。
    // 手动刷新维持既有机会性续期行为不变。
    if allow_oauth_refresh {
        match ensure_fresh_oauth_payload(state, row, &mut payload, false).await {
            Ok(true) => {
                // D-017 接缝：零拷贝卡（含 `__HOST_DEFAULT__` 哨兵）刷新后必须经
                // panel-home 感知分发检查账号目录活凭据，而非旧 `check_payload`
                // 误写陈旧快照检查结果；非 D-017 平台在分发内部原样回落，语义不变。
                let check = crate::api::profiles::check_payload_with_panel_home(
                    row.summary.agent,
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
            Ok(false) => {}
            Err(e) => {
                return Ok(QuotaSnapshot {
                    supported: true,
                    plan_tier: None,
                    account_email: None,
                    windows: Vec::new(),
                    is_forbidden: false,
                    error: Some(format!(
                        "Token 自动续期失败: {}",
                        sanitize_vendor_error_text(&e.to_string(), "")
                    )),
                    updated_at,
                });
            }
        }
    }

    // Stage 024 (S3): third-party API-key profiles query vendor balance/quota endpoints
    // directly before entering any agent OAuth quota branch; Zcode keeps its legacy
    // OAuth/Billing flow completely untouched.
    if row.summary.auth_kind == AuthKind::ApiKey && row.summary.agent != AgentKind::Zcode {
        let has_api_key = payload
            .api_key
            .as_deref()
            .map(str::trim)
            .is_some_and(|k| !k.is_empty());
        if has_api_key {
            return match opencode_go_url_override {
                Some(_) => {
                    fetch_api_vendor_quota_inner(
                        state.oauth.http_client(),
                        row,
                        &payload,
                        updated_at,
                        opencode_go_url_override,
                    )
                    .await
                }
                None => {
                    fetch_api_vendor_quota(state.oauth.http_client(), row, &payload, updated_at)
                        .await
                }
            };
        }
    }

    match row.summary.agent {
        // Antigravity never reaches this match: it is short-circuited above
        // before any payload decryption or OAuth refresh.
        AgentKind::Codex => {
            fetch_codex_quota(
                state.oauth.http_client(),
                &state.config.user_home,
                row,
                &payload,
                updated_at,
            )
            .await
        }
        // I-094：Claude 官方订阅卡（非 ApiKey）额度走原生 statusLine
        // `rate_limits` 纯本地读盘通道（062 S3：零网络/零刷新/零回写）；
        // 第三方 ApiKey 卡已在上方分支照常路由到厂商余额端点。
        AgentKind::Claude => Ok(read_claude_statusline_quota(
            &state.config.user_home,
            &payload,
            updated_at,
        )),
        AgentKind::Gemini => Ok(QuotaSnapshot {
            supported: false,
            plan_tier: Some("Gemini CLI".to_string()),
            account_email: None,
            windows: Vec::new(),
            is_forbidden: false,
            error: Some("Gemini CLI 暂未提供官方配额查询接口".to_string()),
            updated_at,
        }),
        AgentKind::Copilot => {
            fetch_copilot_quota(state.oauth.http_client(), row, &payload, updated_at).await
        }
        AgentKind::Grok => {
            fetch_grok_quota(
                state.oauth.http_client(),
                &state.config.user_home,
                row,
                &payload,
                updated_at,
            )
            .await
        }
        AgentKind::Kimi => {
            fetch_kimi_quota(state, row, &mut payload, updated_at, allow_oauth_refresh).await
        }
        AgentKind::Zcode => {
            fetch_zcode_quota(
                state.oauth.http_client(),
                &state.config.user_home,
                row,
                &payload,
                updated_at,
            )
            .await
        }
        AgentKind::Opencode => {
            // Imported OpenCode LiveSnapshot profiles pointing to an OpenCode Go endpoint
            // carry an extracted api_key + base_url from opencode.json and can query Go quota.
            let has_api_key = payload
                .api_key
                .as_deref()
                .map(str::trim)
                .is_some_and(|k| !k.is_empty());
            if has_api_key
                && resolve_api_vendor_quota_target(row, &payload)
                    == Some(ApiVendorQuotaTarget::OpenCodeGo)
            {
                return fetch_api_vendor_quota_inner(
                    state.oauth.http_client(),
                    row,
                    &payload,
                    updated_at,
                    opencode_go_url_override,
                )
                .await;
            }
            // I-173 方案 ②：`opencode 2.x` 导入的 `OpenCode-live` 快照卡没有
            // Go `base_url`，自身也从不携带 Go key。复用同保险库内 OpenCode Go
            // API 档案的 key 实时查询 Go 用量：零凭据复制、零凭据改写、零回写。
            if row.summary.auth_kind == AuthKind::LiveSnapshot {
                if let Some((api_key, _source_profile_name)) =
                    find_linked_opencode_go_api_key(state, &row.summary.id)
                {
                    let mut snapshot = match opencode_go_url_override {
                        Some(url) => {
                            fetch_opencode_go_vendor_quota_at(
                                state.oauth.http_client(),
                                url,
                                &api_key,
                                updated_at,
                            )
                            .await?
                        }
                        None => {
                            fetch_opencode_go_vendor_quota(
                                state.oauth.http_client(),
                                &api_key,
                                updated_at,
                            )
                            .await?
                        }
                    };
                    // 保留 Go 计划标识与三窗口额度（5 小时 / 7 天 / 月度）；
                    // 绝不携带 key 或邮箱（解析端已固定 account_email=None）。
                    if snapshot.plan_tier.is_none() {
                        snapshot.plan_tier = Some("Go".to_string());
                    }
                    return Ok(snapshot);
                }
                return Ok(QuotaSnapshot {
                    supported: false,
                    plan_tier: Some("Go".to_string()),
                    account_email: None,
                    windows: Vec::new(),
                    is_forbidden: false,
                    error: Some(
                        "该平台主要使用 API Key 或暂未开放统一远程配额接口（未在面板中找到可用的 OpenCode Go API 档案）"
                            .to_string(),
                    ),
                    updated_at,
                });
            }
            Ok(QuotaSnapshot {
                supported: false,
                plan_tier: Some(row.summary.agent.as_str().to_string()),
                account_email: None,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some("该平台主要使用 API Key 或暂未开放统一远程配额接口".to_string()),
                updated_at,
            })
        }
        AgentKind::Antigravity
        | AgentKind::Devin
        | AgentKind::Muse
        | AgentKind::Pi
        | AgentKind::Omp => Ok(QuotaSnapshot {
            supported: false,
            plan_tier: Some(row.summary.agent.as_str().to_string()),
            account_email: None,
            windows: Vec::new(),
            is_forbidden: false,
            error: Some("该平台主要使用 API Key 或暂未开放统一远程配额接口".to_string()),
            updated_at,
        }),
    }
}



pub(super) async fn fetch_api_vendor_quota_inner(
    http: &reqwest::Client,
    row: &ProfileRow,
    payload: &SecretPayload,
    updated_at: String,
    opencode_go_url_override: Option<&str>,
) -> Result<QuotaSnapshot> {
    // Legacy per-agent placeholder tier shown on quota cards for API-key profiles whose
    // vendor has no public balance endpoint (pinned by api::tests::api_quota_and_ws_routes_work).
    let placeholder_tier = match row.summary.agent {
        AgentKind::Claude | AgentKind::Grok => "API 预设",
        _ => "API Key",
    };
    let unsupported = |updated_at: String| QuotaSnapshot {
        supported: false,
        plan_tier: Some(placeholder_tier.to_string()),
        account_email: None,
        windows: Vec::new(),
        is_forbidden: false,
        error: Some("该 API 供应商暂未开放公开余额查询接口".to_string()),
        updated_at,
    };

    let Some(api_key) = payload
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(unsupported(updated_at));
    };

    let Some(target) = resolve_api_vendor_quota_target(row, payload) else {
        return Ok(unsupported(updated_at));
    };

    match target {
        ApiVendorQuotaTarget::BigmodelCn | ApiVendorQuotaTarget::ZaiGlobal => {
            fetch_bigmodel_vendor_quota(http, target, api_key, updated_at).await
        }
        ApiVendorQuotaTarget::DeepSeek => {
            fetch_deepseek_vendor_quota(http, api_key, updated_at).await
        }
        ApiVendorQuotaTarget::MoonshotCn | ApiVendorQuotaTarget::MoonshotAi => {
            fetch_moonshot_vendor_quota(http, target, api_key, updated_at).await
        }
        ApiVendorQuotaTarget::KimiCodingCn | ApiVendorQuotaTarget::KimiCodingGlobal => {
            fetch_kimi_coding_vendor_quota(http, target, api_key, updated_at).await
        }
        ApiVendorQuotaTarget::OpenCodeGo => match opencode_go_url_override {
            Some(url) => fetch_opencode_go_vendor_quota_at(http, url, api_key, updated_at).await,
            None => fetch_opencode_go_vendor_quota(http, api_key, updated_at).await,
        },
    }
}
