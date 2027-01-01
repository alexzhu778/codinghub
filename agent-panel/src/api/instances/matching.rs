use super::*;


/// I-301（契约 3）：在接口处为每个 engine 增补 `installed: boolean`
/// （不动封箱的 `models.rs` 的 `EngineLaunchMeta` / `SystemEnginesResponse`）。
/// `installed` 由注入的探测函数判定（生产路径为
/// `config::resolve_cli_binary`，它跳过 CodingHub 自身 shims 目录）。
pub(super) fn build_system_engines_value(
    engines: &std::collections::HashMap<
        AgentKind,
        crate::models::EngineLaunchMeta,
    >,
    installed_for: &dyn Fn(&str) -> bool,
) -> Value {
    // 先按封箱的 SystemEnginesResponse 原样序列化（字段一字不改），
    // 再在接口处逐项叠加 installed。
    let mut base = serde_json::to_value(crate::models::SystemEnginesResponse {
        engines: engines.clone(),
    })
    .unwrap_or_else(|_| json!({ "engines": {} }));
    if let Some(map) = base
        .get_mut("engines")
        .and_then(|v| v.as_object_mut())
    {
        for (agent, meta) in engines {
            if let Some(entry) = map
                .get_mut(agent.as_str())
                .and_then(|v| v.as_object_mut())
            {
                entry.insert(
                    "installed".to_string(),
                    Value::Bool(installed_for(&meta.binary)),
                );
            }
        }
    }
    base
}

pub async fn system_engines(
    State(state): State<AppState>,
) -> Result<Json<Value>, ApiError> {
    let table =
        crate::engines::load_for_paths(&state.config.data_dir, &state.config.user_home)?;
    let engines = table.launch_meta_map();
    Ok(Json(build_system_engines_value(&engines, &|binary: &str| {
        crate::config::resolve_cli_binary(binary).is_some()
    })))
}

/// D2：subcli 子代理池只读接口。无 server / 无精确 `subcli` session 时返回空数组。
pub async fn list_subclis(
    State(state): State<AppState>,
) -> Result<Json<Vec<SubcliPoolEntry>>, ApiError> {
    Ok(Json(
        crate::subcli_pool::list_subcli_pool(&state.config.user_home).await,
    ))
}

/// 阶段 134 S6a（T564 / I-277）：在 `instances.rs` 内薄包装 `InstanceView`（不动封箱的 `models.rs`），
/// 为 `GET /_panel/api/v1/instances` 增补推断账户字段，原有字段一字不改。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EnrichedInstanceView {
    #[serde(flatten)]
    pub instance: InstanceView,
    pub account_label: Option<String>,
    pub account_profile_id: Option<String>,
    pub account_source: &'static str,
}

impl std::ops::Deref for EnrichedInstanceView {
    type Target = InstanceView;

    fn deref(&self) -> &Self::Target {
        &self.instance
    }
}

#[derive(Debug, Clone)]
pub(super) struct ProfileAccountMeta {
    pub(super) profile_id: String,
    pub(super) name: String,
    pub(super) auth_kind: AuthKind,
    pub(super) is_host_default: bool,
}

impl ProfileAccountMeta {
    pub(super) fn format_label(&self) -> String {
        match self.auth_kind {
            AuthKind::ApiKey => format!("API·{}", self.name),
            AuthKind::OAuth | AuthKind::LiveSnapshot => {
                if self.is_host_default {
                    "原生".to_string()
                } else {
                    format!("副本·{}", self.name)
                }
            }
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct ProfileAccountIndex {
    pub(super) by_id: HashMap<String, ProfileAccountMeta>,
    pub(super) by_agent_dir: Vec<(AgentKind, PathBuf, ProfileAccountMeta)>,
    pub(super) host_default_by_agent: HashMap<AgentKind, ProfileAccountMeta>,
}

impl ProfileAccountIndex {
    pub(super) fn from_state(state: &AppState) -> Self {
        let mut index = Self::default();
        let summaries = match state.db.list_profiles(None) {
            Ok(list) => list,
            Err(_) => return index,
        };
        let user_home = &state.config.user_home;
        for summary in summaries {
            let is_builtin_host = crate::api::system::is_builtin_host_profile_id(&summary.id);
            let (account_dir, is_host_default) = if summary.auth_kind == AuthKind::ApiKey {
                (None, false)
            } else {
                let resolved = state
                    .db
                    .get_profile(&summary.id)
                    .ok()
                    .flatten()
                    .and_then(|row| decrypt_row_payload(state, &row).ok())
                    .and_then(|payload| {
                        profile_host_default_target(summary.agent, &payload, user_home).ok()
                    })
                    .flatten();
                if let Some((dir, is_host)) = resolved {
                    (Some(dir), is_host || is_builtin_host)
                } else if is_builtin_host {
                    let host_dir = if summary.agent == AgentKind::Antigravity {
                        Some(user_home.clone())
                    } else {
                        crate::account_dirs::builtin_manifest(summary.agent)
                            .map(|m| user_home.join(&m.host_dir_rel))
                    };
                    (host_dir, true)
                } else {
                    (None, false)
                }
            };

            let meta = ProfileAccountMeta {
                profile_id: summary.id.clone(),
                name: summary.name.clone(),
                auth_kind: summary.auth_kind,
                is_host_default,
            };
            index.by_id.insert(summary.id.clone(), meta.clone());
            if let Some(dir) = account_dir {
                let norm = std::fs::canonicalize(&dir).unwrap_or(dir);
                index.by_agent_dir.push((summary.agent, norm, meta.clone()));
            }
            if is_host_default {
                for host_dir in zero_copy_host_dirs(user_home, summary.agent) {
                    let norm = std::fs::canonicalize(&host_dir).unwrap_or(host_dir);
                    if !index
                        .by_agent_dir
                        .iter()
                        .any(|(ag, p, _)| *ag == summary.agent && p == &norm)
                    {
                        index.by_agent_dir.push((summary.agent, norm, meta.clone()));
                    }
                }
                index
                    .host_default_by_agent
                    .entry(summary.agent)
                    .or_insert(meta);
            }
        }
        index
    }

    pub(super) fn match_dir(&self, agent: AgentKind, dir: &FsPath) -> Option<&ProfileAccountMeta> {
        let norm = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        self.by_agent_dir
            .iter()
            .find(|(ag, p, _)| *ag == agent && p == &norm)
            .map(|(_, _, meta)| meta)
    }
}

/// I-567: Parse agent kind from herdr `status.app` / `term.agent` / labels (incl. `"claude-code"`).
pub(super) fn parse_terminal_agent_name(raw: &str) -> Option<AgentKind> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "claude-code" | "claude_code" => Some(AgentKind::Claude),
        other => AgentKind::from_str(other).ok(),
    }
}

/// I-567: Whether shell argv runs a script/command (e.g. `bash start-supervisor.sh`), not a bare prompt.
fn is_shell_script_wrapper_argv(argv: &[String]) -> bool {
    is_shell_binary(argv)
        && argv.iter().skip(1).map(|s| s.trim()).any(|a| {
            !a.is_empty() && (matches!(a, "-c" | "-lc") || !a.starts_with('-'))
        })
}

/// I-567: Find a running child engine process (up to depth 3) under the terminal's foreground/root PID.
pub(super) fn find_child_engine_in_proc(
    proc_root: &FsPath,
    term: &HerdrTerminal,
) -> Option<(AgentKind, u32)> {
    if !term.state.eq_ignore_ascii_case("live") {
        return None;
    }
    let mut frontier: Vec<(u32, u8)> = [term.foreground_pid(), term.pid]
        .into_iter()
        .flatten()
        .map(|p| (p, 0))
        .collect();
    if frontier.is_empty() {
        return None;
    }
    let mut by_ppid: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut cmds: HashMap<u32, Vec<String>> = HashMap::new();
    for entry in std::fs::read_dir(proc_root).ok()?.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse::<u32>().ok()).filter(|&p| p > 1) else {
            continue;
        };
        let dir = entry.path();
        let Ok(stat) = std::fs::read_to_string(dir.join("stat")) else { continue };
        let Some(ppid) = stat
            .rsplit_once(')')
            .and_then(|(_, r)| r.split_whitespace().nth(1))
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        by_ppid.entry(ppid).or_default().push(pid);
        if let Ok(raw) = std::fs::read(dir.join("cmdline")) {
            let words: Vec<String> = raw
                .split(|&b| b == 0)
                .filter(|w| !w.is_empty())
                .map(|w| String::from_utf8_lossy(w).into_owned())
                .collect();
            if !words.is_empty() {
                cmds.insert(pid, words);
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    while let Some((pid, depth)) = frontier.pop() {
        if !seen.insert(pid) || depth >= 3 {
            continue;
        }
        for &kid in by_ppid.get(&pid).into_iter().flatten() {
            if let Some(ag) = cmds.get(&kid).and_then(|w| infer_agent_from_argv(w)) {
                return Some((ag, kid));
            }
            frontier.push((kid, depth + 1));
        }
    }
    None
}

fn infer_account_from_labels(
    user_home: &FsPath,
    term: &HerdrTerminal,
    agent: AgentKind,
    index: &ProfileAccountIndex,
) -> (Option<String>, Option<String>, &'static str) {
    let label_home = term
        .labels
        .get("agent_panel.account_home")
        .or_else(|| (agent == AgentKind::Antigravity).then(|| term.labels.get("codinghub.agy_home")).flatten())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let Some(home) = label_home else { return (None, None, "unknown") };
    if let Some(m) = index.match_dir(agent, &home).or_else(|| {
        crate::account_dirs::builtin_manifest(agent)
            .and_then(|mf| index.match_dir(agent, &home.join(&mf.host_dir_rel)))
    }) {
        return (Some(m.format_label()), Some(m.profile_id.clone()), "panel");
    }
    let norm_l = std::fs::canonicalize(&home).unwrap_or(home);
    let norm_u = std::fs::canonicalize(user_home).unwrap_or_else(|_| user_home.to_path_buf());
    if norm_l == norm_u {
        if let Some(m) = index.host_default_by_agent.get(&agent) {
            return (Some(m.format_label()), Some(m.profile_id.clone()), "panel");
        }
    }
    (None, None, "unknown")
}

/// 阶段 134 S6a（T564 / I-277）：推断实例归属账户标签与来源（`panel` / `proc` / `unknown`）。
pub(super) fn infer_instance_account(
    proc_root: &FsPath,
    user_home: &FsPath,
    term: &HerdrTerminal,
    view: &InstanceView,
    index: &ProfileAccountIndex,
) -> (Option<String>, Option<String>, &'static str) {
    if let Some(pid) = view
        .profile_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Some(meta) = index.by_id.get(pid) {
            return (Some(meta.format_label()), Some(pid.to_string()), "panel");
        }
        if crate::api::system::is_builtin_host_profile_id(pid) {
            return (Some("原生".to_string()), Some(pid.to_string()), "panel");
        }
    }

    if !term.state.eq_ignore_ascii_case("live") {
        return (None, None, "unknown");
    }
    let Some(agent) = view.agent else {
        return (None, None, "unknown");
    };

    // 复用 restart_account_dir_from_proc 识别非宿主零拷贝账户目录（Claude/Codex/Kimi/Grok）
    if let Some(non_host_dir) = restart_account_dir_from_proc(proc_root, agent, term, user_home) {
        return match index.match_dir(agent, &non_host_dir) {
            Some(meta) => (Some(meta.format_label()), Some(meta.profile_id.clone()), "proc"),
            None => (None, None, "unknown"),
        };
    }

    // I-567: Prefer live child engine PID over a wrapper shell (`bash start-*.sh`) PID.
    let pid_opt = find_child_engine_in_proc(proc_root, term)
        .map(|(_, p)| p)
        .or_else(|| term.foreground_pid().or(term.pid));
    let Some(pid) = pid_opt else {
        return infer_account_from_labels(user_home, term, agent, index);
    };
    let Ok(env_bytes) = std::fs::read(proc_root.join(pid.to_string()).join("environ")) else {
        return infer_account_from_labels(user_home, term, agent, index);
    };
    if env_bytes.is_empty() {
        return infer_account_from_labels(user_home, term, agent, index);
    }

    match agent {
        AgentKind::Antigravity => {
            let Some(home_val) = proc_environ_value_from_bytes(&env_bytes, "HOME") else {
                return infer_account_from_labels(user_home, term, agent, index);
            };
            match index.match_dir(agent, FsPath::new(&home_val)) {
                Some(meta) => (Some(meta.format_label()), Some(meta.profile_id.clone()), "proc"),
                None => infer_account_from_labels(user_home, term, agent, index),
            }
        }
        AgentKind::Claude | AgentKind::Codex | AgentKind::Kimi | AgentKind::Grok => {
            if let Some(key) = zero_copy_account_env_key(agent) {
                if let Some(raw_dir) = proc_environ_value_from_bytes(&env_bytes, key) {
                    // restart_account_dir_from_proc 已排除非宿主，能走到此处即为宿主原生目录
                    let matched = index
                        .match_dir(agent, FsPath::new(&raw_dir))
                        .or_else(|| index.host_default_by_agent.get(&agent));
                    return match matched {
                        Some(meta) => (Some(meta.format_label()), Some(meta.profile_id.clone()), "proc"),
                        None => (None, None, "unknown"),
                    };
                }
            }
            let Some(home_val) = proc_environ_value_from_bytes(&env_bytes, "HOME") else {
                return infer_account_from_labels(user_home, term, agent, index);
            };
            let home_path = PathBuf::from(&home_val);
            if let Some(manifest) = crate::account_dirs::builtin_manifest(agent) {
                let effective_dir = home_path.join(&manifest.host_dir_rel);
                if let Some(meta) = index.match_dir(agent, &effective_dir) {
                    return (Some(meta.format_label()), Some(meta.profile_id.clone()), "proc");
                }
            }
            let norm_home = std::fs::canonicalize(&home_path).unwrap_or(home_path);
            let norm_user =
                std::fs::canonicalize(user_home).unwrap_or_else(|_| user_home.to_path_buf());
            if norm_home == norm_user {
                if let Some(meta) = index.host_default_by_agent.get(&agent) {
                    return (Some(meta.format_label()), Some(meta.profile_id.clone()), "proc");
                }
            }
            infer_account_from_labels(user_home, term, agent, index)
        }
        _ => (None, None, "unknown"),
    }
}

/// C654 #3：四处新建/恢复路径共用的 DB 失败后终端清理与如实上报函数：
/// 先尝试 `kill` + `rm`，再以 `get_terminal` 确认终端是否已结束；
/// 已结束返回现有文案，未结束在错误中写明「终端 <编号> 仍在运行，请手动关闭」。
pub(super) async fn cleanup_new_terminal_and_format_db_error(
    herdr: &crate::herdr::HerdrClient,
    addr: &str,
    action_desc: &str,
    db_err: &anyhow::Error,
) -> ApiError {
    let kill_res = herdr.kill(addr).await;
    let rm_res = herdr.rm(addr).await;
    let still_running = match herdr.get_terminal(addr).await {
        Ok(t) => t.state.eq_ignore_ascii_case("live"),
        Err(_) => kill_res.is_err() && rm_res.is_err(),
    };
    if still_running {
        ApiError::internal(format!(
            "{action_desc}，清理刚建终端失败：终端 {addr} 仍在运行，请手动关闭（数据库错误：{db_err}）"
        ))
    } else {
        ApiError::internal(format!("{action_desc}，已清理刚建终端 {addr}: {db_err}"))
    }
}

/// C671（verifier R2）：判定 herdr 错误是否为「终端已不存在」
/// （`not_found`）。禁止文本兜底盖过结构化错误：
/// - `Rpc` 且 `kind` 非空时，只认 `kind.trim()` 等于 `not_found`
///   （忽略大小写），严禁再看 `message` 文本——故 `kind: "failed"` 且
///   `message` 含 `not found` 必须返回 `false`；
/// - 仅当 `kind.trim()` 为空时，才按 `message` 文本兜底
///   （`not_found` / `not found` / `no such terminal`）；
/// - `Unavailable` 一律返回 `false`（绝不算 `not_found`）。
pub(super) fn is_herdr_not_found(err: &crate::herdr::HerdrError) -> bool {
    fn message_is_not_found(message: &str) -> bool {
        let lower = message.to_ascii_lowercase();
        lower.contains("not_found")
            || lower.contains("not found")
            || lower.contains("no such terminal")
    }
    match err {
        crate::herdr::HerdrError::Rpc { kind, message } => {
            if !kind.trim().is_empty() {
                kind.trim().eq_ignore_ascii_case("not_found")
            } else {
                message_is_not_found(message)
            }
        }
        crate::herdr::HerdrError::Unavailable { .. } => false,
    }
}

/// anyhow 包装层：`herdr` 方法返回 `anyhow::Error`。若
/// `downcast_ref::<HerdrError>()` 命中，直接返回
/// `is_herdr_not_found(herdr_err)`，不再做外层文本兜底（防止
/// `kind: "failed"` 或 `Unavailable` 被外层文本盖过）；仅当不是
/// `HerdrError` 时，才按错误文本兜底。
pub(super) fn is_anyhow_herdr_not_found(err: &anyhow::Error) -> bool {
    if let Some(herdr_err) = err.downcast_ref::<crate::herdr::HerdrError>() {
        return is_herdr_not_found(herdr_err);
    }
    let lower = err.to_string().to_ascii_lowercase();
    lower.contains("not_found")
        || lower.contains("not found")
        || lower.contains("no such terminal")
}

/// R1 #4 / C669 / C671：启动快退 / 注入失败路径共用的终端清理如实判定。
/// 按需先 `kill` 再 `rm`，随后以 `get_terminal` 复核：`rm` 返回
/// `not_found`（终端已自行消失）视为已清理；`rm` 其他错误时再查
/// `get_terminal`，仅当查询为 `not_found` 时视为已清理，仍能查到终端
/// 或查询出错均视为残留；`rm` 返回 `Ok` 后复查——真实链路中 `rm` 在锁内
/// 同步移除终端，故 `get_terminal` 若仍返回 `Ok(_)`（不论 `live` 还是
/// `finished`）即视为残留，返回 `Err`（例如 `not_found`）才视为已清理。
/// 返回 `true` 表示清理失败，调用方必须在错误消息中写明「清理失败，
/// 终端 <编号> 仍残留，请手动清理」，绝不吞掉清理结果后声称已清理。
pub(super) async fn terminal_cleanup_failed(
    herdr: &crate::herdr::HerdrClient,
    addr: &str,
    kill_first: bool,
) -> bool {
    if kill_first {
        let _ = herdr.kill(addr).await;
    }
    match herdr.rm(addr).await {
        Ok(_) => herdr.get_terminal(addr).await.is_ok(),
        Err(rm_err) => {
            if is_anyhow_herdr_not_found(&rm_err) {
                return false;
            }
            match herdr.get_terminal(addr).await {
                Err(get_err) if is_anyhow_herdr_not_found(&get_err) => false,
                _ => true,
            }
        }
    }
}

pub(super) fn append_cleanup_failure_note(message: String, addr: &str, cleanup_failed: bool) -> String {
    if cleanup_failed {
        format!("{message}，清理失败，终端 {addr} 仍残留，请手动清理")
    } else {
        message
    }
}

pub async fn list_instances(
    State(state): State<AppState>,
    Query(query): Query<ListInstancesQuery>,
) -> Result<Json<Vec<EnrichedInstanceView>>, ApiError> {
    let terminals = state.herdr.list_terminals(true).await?;
    let terminals = enrich_live_terminals(&state.herdr, terminals).await;
    let _ = reconcile_rotated_instances(&state.db, &terminals);
    let stored = state.db.list_instances()?;
    let account_index = ProfileAccountIndex::from_state(&state);
    let only_managed = query.only_managed.unwrap_or(false);

    let mut by_name: HashMap<String, StoredInstanceRecord> = HashMap::new();
    let mut by_addr: HashMap<String, StoredInstanceRecord> = HashMap::new();
    for rec in stored {
        by_name.insert(rec.name.clone(), rec.clone());
        if let Some(ref addr) = rec.herdr_address {
            by_addr.insert(addr.clone(), rec);
        }
    }

    let mut views = Vec::with_capacity(terminals.len());
    for term in terminals {
        let db_rec = match_indexed_instance_for_terminal(&term, &by_addr, &by_name);

        let view = build_instance_view(&term, db_rec, Some(&state.db));
        if only_managed && !view.managed_by_panel {
            continue;
        }
        let (account_label, account_profile_id, account_source) = infer_instance_account(
            FsPath::new("/proc"),
            &state.config.user_home,
            &term,
            &view,
            &account_index,
        );
        views.push(EnrichedInstanceView {
            instance: view,
            account_label,
            account_profile_id,
            account_source,
        });
    }

    Ok(Json(views))
}

/// I-567: Resolve active agent from terminal argv, live status protocol (`status.app`),
/// child engine process under `proc_root`, or script-wrapper + account/agent labels
/// BEFORE `is_idle_shell_terminal` short-circuits a wrapper shell like `bash start-supervisor.sh`.
pub(super) fn resolve_terminal_agent_with_proc(
    proc_root: &FsPath,
    term: &HerdrTerminal,
    db_rec: Option<&StoredInstanceRecord>,
) -> Option<AgentKind> {
    let fg_argv = term.foreground_argv();
    if let Some(ag) = infer_agent_from_argv(&fg_argv).or_else(|| infer_agent_from_argv(&term.argv)) {
        return Some(ag);
    }
    if let Some(ag) = term.status_app().and_then(parse_terminal_agent_name) {
        return Some(ag);
    }
    if let Some((ag, _)) = find_child_engine_in_proc(proc_root, term) {
        return Some(ag);
    }
    let has_account_home_label = term
        .labels
        .get("agent_panel.account_home")
        .is_some_and(|s| !s.trim().is_empty());
    let wrapper_running =
        is_shell_script_wrapper_argv(&fg_argv) || is_shell_script_wrapper_argv(&term.argv);
    if wrapper_running && has_account_home_label {
        if let Some(ag) = term
            .agent
            .as_deref()
            .and_then(parse_terminal_agent_name)
            .or_else(|| db_rec.map(|r| r.agent))
            .or_else(|| {
                term.labels
                    .get("agent_panel.agent")
                    .and_then(|s| parse_terminal_agent_name(s))
            })
        {
            return Some(ag);
        }
    }
    if is_idle_shell_terminal(term) {
        return None;
    }
    term.agent
        .as_deref()
        .and_then(parse_terminal_agent_name)
        .or_else(|| db_rec.map(|r| r.agent))
        .or_else(|| {
            term.labels
                .get("agent_panel.agent")
                .and_then(|s| parse_terminal_agent_name(s))
        })
}

pub(super) fn resolve_terminal_agent(
    term: &HerdrTerminal,
    db_rec: Option<&StoredInstanceRecord>,
) -> Option<AgentKind> {
    resolve_terminal_agent_with_proc(FsPath::new("/proc"), term, db_rec)
}

fn terminal_effectively_idle_shell(term: &HerdrTerminal, agent: Option<AgentKind>) -> bool {
    if !is_idle_shell_terminal(term) {
        return false;
    }
    // If an active agent was detected (via status.app, child engine process, or
    // script wrapper with account_home label), the terminal is NOT an idle shell.
    agent.is_none()
}

pub(super) fn resolve_terminal_session_id(term: &HerdrTerminal, agent: AgentKind) -> Option<String> {
    if terminal_effectively_idle_shell(term, Some(agent)) {
        return None;
    }
    crate::sessions::extract_session_id_from_argv(agent, &term.foreground_argv())
        .or_else(|| crate::sessions::extract_session_id_from_argv(agent, &term.argv))
        .or_else(|| {
            let label_agent_matches = term
                .labels
                .get("agent_panel.agent")
                .and_then(|s| parse_terminal_agent_name(s))
                .map(|a| a == agent)
                .unwrap_or(true);
            if !label_agent_matches {
                return None;
            }
            term.labels
                .get("agent_panel.session_id")
                .and_then(|s| crate::sessions::validate_session_id(s).ok())
        })
}

pub(crate) fn env_bytes_match_profile_dir(raw_environ: &[u8], profile_dir: &str) -> bool {
    let trimmed = profile_dir.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return false;
    }
    const ISOLATION_ENV_KEYS: &[&str] = &[
        "HOME",
        "CLAUDE_CONFIG_DIR",
        "CODEX_HOME",
        "KIMI_CODE_HOME",
        "GROK_HOME",
        "GEMINI_CLI_HOME",
        "ANTIGRAVITY_CONFIG_DIR",
        "ZCODE_DATA_BASE_DIR",
        "ZCODE_HOME",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        INSTANCE_DIR_MARKER_ENV,
    ];
    let prefix = format!("{trimmed}/");
    for entry in raw_environ.split(|&b| b == 0) {
        let Ok(s) = std::str::from_utf8(entry) else {
            continue;
        };
        let Some((k, v)) = s.split_once('=') else {
            continue;
        };
        if !ISOLATION_ENV_KEYS.contains(&k) {
            continue;
        }
        let val = v.trim().trim_end_matches('/');
        if val == trimmed || val.starts_with(&prefix) {
            return true;
        }
    }
    false
}

pub(super) fn home_path_from_proc_environ_bytes(raw_environ: &[u8]) -> Option<PathBuf> {
    for entry in raw_environ.split(|&b| b == 0) {
        let Ok(text) = std::str::from_utf8(entry) else {
            continue;
        };
        let Some((key, value)) = text.split_once('=') else {
            continue;
        };
        if key != "HOME" {
            continue;
        }
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        let path = PathBuf::from(value);
        if path.is_absolute() {
            return Some(path);
        }
    }
    None
}

/// I-231 / T442：重启前尽力只读抓取前台 `agy` 的 HOME（标签缺失时的保号兜底）。
/// `proc_root` 便于测试注入临时 `/proc` 目录；生产固定传 `/proc`。
pub(super) fn read_home_from_proc_environ(proc_root: &FsPath, pid: u32) -> Option<PathBuf> {
    let raw = std::fs::read(proc_root.join(pid.to_string()).join("environ")).ok()?;
    home_path_from_proc_environ_bytes(&raw)
}

pub(super) fn proc_environ_value_from_bytes(raw: &[u8], key: &str) -> Option<String> {
    let prefix = format!("{key}=");
    for entry in raw.split(|&b| b == 0) {
        let Ok(text) = std::str::from_utf8(entry) else {
            continue;
        };
        if let Some(val) = text.strip_prefix(&prefix) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

pub(super) fn read_proc_environ_value(proc_root: &FsPath, pid: u32, key: &str) -> Option<String> {
    let raw = std::fs::read(proc_root.join(pid.to_string()).join("environ")).ok()?;
    proc_environ_value_from_bytes(&raw, key)
}

/// Host account dirs per zero-copy agent (normalized comparison roots).
pub(super) fn zero_copy_host_dirs(user_home: &FsPath, agent: AgentKind) -> Vec<PathBuf> {
    match agent {
        AgentKind::Antigravity => vec![user_home.to_path_buf()],
        AgentKind::Claude => vec![user_home.join(".claude")],
        AgentKind::Codex => vec![user_home.join(".codex")],
        AgentKind::Kimi => vec![user_home.join(".kimi-code"), user_home.join(".kimi")],
        AgentKind::Grok => vec![user_home.join(".grok")],
        _ => Vec::new(),
    }
}

/// B5-06: launch env for a bound zero-copy secondary account dir
/// (`<AGENT>_DIR`/`HOME` + shim bypass, via the shared manifest builder).
/// Returns empty for the host dir itself or non-zero-copy agents so host
/// restarts keep their existing byte-identical command.
pub(super) fn zero_copy_restart_env(
    agent: AgentKind,
    account_dir: &FsPath,
    user_home: &FsPath,
) -> Vec<(String, String)> {
    let norm = std::fs::canonicalize(account_dir)
        .unwrap_or_else(|_| account_dir.to_path_buf());
    let is_host = zero_copy_host_dirs(user_home, agent).iter().any(|host| {
        let host_norm =
            std::fs::canonicalize(host).unwrap_or_else(|_| host.to_path_buf());
        norm == host_norm
    });
    if is_host {
        return Vec::new();
    }
    crate::account_dirs::build_account_launch_env(
        agent,
        account_dir,
        false,
        FsPath::new(""),
    )
}

/// Account-dir env key carrying the zero-copy binding into the live process.
pub(super) fn zero_copy_account_env_key(agent: AgentKind) -> Option<&'static str> {
    match agent {
        AgentKind::Claude => Some("CLAUDE_CONFIG_DIR"),
        AgentKind::Codex => Some("CODEX_HOME"),
        AgentKind::Kimi => Some("KIMI_CODE_HOME"),
        AgentKind::Grok => Some("GROK_HOME"),
        _ => None,
    }
}

/// Live-process fallback: read the account dir env var from the terminal's
/// foreground process; only a non-host value counts as a preserved binding.
pub(super) fn restart_account_dir_from_proc(
    proc_root: &FsPath,
    agent: AgentKind,
    term: &HerdrTerminal,
    user_home: &FsPath,
) -> Option<PathBuf> {
    let key = zero_copy_account_env_key(agent)?;
    let pid = term.foreground_pid().or(term.pid)?;
    let raw = read_proc_environ_value(proc_root, pid, key)?;
    let dir = PathBuf::from(raw);
    let norm = std::fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
    let is_host = zero_copy_host_dirs(user_home, agent).iter().any(|host| {
        let host_norm =
            std::fs::canonicalize(host).unwrap_or_else(|_| host.to_path_buf());
        norm == host_norm
    });
    (!is_host).then_some(dir)
}

/// B5-06 restart identity preservation: when the terminal is bound to a
/// zero-copy secondary card, keep its account-dir env vars (and bypass env)
/// instead of falling back to the host default dirs. Resolution order: the
/// DB-bound profile's zero-copy pointer payload, then the live process env.
pub(super) fn resolve_restart_preserved_account_env(
    state: &AppState,
    agent: AgentKind,
    db_rec: Option<&StoredInstanceRecord>,
    term: &HerdrTerminal,
) -> Vec<(String, String)> {
    if agent == AgentKind::Antigravity {
        return Vec::new();
    }
    if let Some(rec) = db_rec {
        if let Ok(Some(row)) = state.db.get_profile(&rec.profile_id) {
            if let Ok(payload) = decrypt_row_payload(state, &row) {
                if let Ok(Some((dir, false))) =
                    profile_host_default_target(agent, &payload, &state.config.user_home)
                {
                    let env = zero_copy_restart_env(agent, &dir, &state.config.user_home);
                    if !env.is_empty() {
                        return env;
                    }
                }
            }
        }
    }
    match restart_account_dir_from_proc(FsPath::new("/proc"), agent, term, &state.config.user_home)
    {
        Some(dir) => zero_copy_restart_env(agent, &dir, &state.config.user_home),
        None => Vec::new(),
    }
}

pub(super) fn verify_profile_dir_matches_live_process(term: &HerdrTerminal, profile_dir: &str) -> bool {
    if !term.state.eq_ignore_ascii_case("live") {
        return true;
    }
    #[cfg(target_os = "linux")]
    {
        let Some(pid) = term.foreground_pid().or(term.pid) else {
            return true;
        };
        let env_path = PathBuf::from(format!("/proc/{pid}/environ"));
        match std::fs::read(&env_path) {
            Ok(bytes) if !bytes.is_empty() => {
                if profile_dir.trim().is_empty() {
                    let prefix = format!("{INSTANCE_DIR_MARKER_ENV}=");
                    return !bytes
                        .split(|&b| b == 0)
                        .filter_map(|e| std::str::from_utf8(e).ok())
                        .any(|s| s.starts_with(&prefix));
                }
                env_bytes_match_profile_dir(&bytes, profile_dir)
            }
            _ => true,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = profile_dir;
        true
    }
}

pub(super) fn find_live_pids_using_dir(dir: &FsPath) -> Vec<u32> {
    #[cfg(target_os = "linux")]
    {
        let dir_str = dir.display().to_string();
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        let self_pid = std::process::id();
        let mut pids = Vec::new();
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let Ok(pid) = name.parse::<u32>() else {
                continue;
            };
            if pid <= 1 || pid == self_pid {
                continue;
            }
            let env_path = entry.path().join("environ");
            if let Ok(bytes) = std::fs::read(&env_path) {
                if !bytes.is_empty() && env_bytes_match_profile_dir(&bytes, &dir_str) {
                    pids.push(pid);
                }
            }
        }
        pids
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = dir;
        Vec::new()
    }
}

pub(crate) fn is_dir_in_use_by_live_process(dir: &FsPath) -> bool {
    !find_live_pids_using_dir(dir).is_empty()
}

/// 阶段 137 S2（C597 #2）：Codex managed-daemon 命令行判定（与
/// `providers/codex.rs` 既有口径一致：首词基名 codex 且参数同时含
/// `app-server` 与 `--managed-daemon`）。
pub(super) fn is_codex_managed_daemon_words(words: &[String]) -> bool {
    let Some(first) = words.first() else {
        return false;
    };
    let base = first.rsplit('/').next().unwrap_or(first);
    let is_codex_binary = base == "codex" || base.starts_with("codex-") || first.ends_with("/codex");
    if !is_codex_binary {
        return false;
    }
    words.iter().skip(1).any(|arg| arg == "app-server")
        && words.iter().skip(1).any(|arg| arg == "--managed-daemon")
}

/// 阶段 137 S2（C597 #2）：扫描占用 `instance_dir` 的活进程并按
/// 「CLI 本体 / Codex 残留 managed daemon」分类（`proc_root` 可注入单测）。
/// 占用判定与既有 `find_live_pids_using_dir` 同口径（`environ` 命中隔离目录
/// 环境变量）；仅 Codex managed daemon 被排除在 CLI 本体之外。
/// C601 #2：外层 `bash -c "bash run-session.sh; exec /bin/bash"` 继承了
/// `CLAUDE_CONFIG_DIR` / `CODEX_HOME`，CLI 退出后只剩空闲 shell 进程——shell
/// 进程本身（`is_shell_binary` 命中 bash/sh/zsh/fish/dash/ash 等）不计入
/// CLI 占用；CLI 运行时其自身进程必定另有 pid 命中，包装 shell 不冒充本体。
pub(super) fn scan_instance_dir_occupancy(
    proc_root: &FsPath,
    instance_dir: &FsPath,
    agent: AgentKind,
) -> (Vec<u32>, Vec<u32>) {
    let mut cli_pids = Vec::new();
    let mut daemon_pids = Vec::new();
    let dir_str = instance_dir.display().to_string();
    let Ok(entries) = std::fs::read_dir(proc_root) else {
        return (cli_pids, daemon_pids);
    };
    let self_pid = std::process::id();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        if pid <= 1 || pid == self_pid {
            continue;
        }
        let proc_dir = entry.path();
        let Ok(environ) = std::fs::read(proc_dir.join("environ")) else {
            continue;
        };
        if environ.is_empty() || !env_bytes_match_profile_dir(&environ, &dir_str) {
            continue;
        }
        let words: Vec<String> = std::fs::read(proc_dir.join("cmdline"))
            .map(|raw| {
                raw.split(|&byte| byte == 0)
                    .filter(|word| !word.is_empty())
                    .map(|word| String::from_utf8_lossy(word).into_owned())
                    .collect()
            })
            .unwrap_or_default();
        if is_shell_binary(&words) {
            // C601 #2：空闲/包装 shell 继承了隔离目录环境变量但不是 CLI 本体
            continue;
        }
        if agent == AgentKind::Codex && is_codex_managed_daemon_words(&words) {
            daemon_pids.push(pid);
        } else {
            cli_pids.push(pid);
        }
    }
    (cli_pids, daemon_pids)
}

/// C601 #2 附带核实：后续同名启动终端不能在写完目录后才因重名失败——绑定
/// 同一实例目录（标签/DB 对齐）的活终端若与待启动实例同名，必须在写盘前
/// 拦截（零写入）。仅剩空闲 shell 的旧同名终端同样命中（进程扫描已放行、
/// 但 `run_terminal(name)` 仍会重名失败）；未绑定该目录的同名终端不扩大
/// 拦截面（既有门禁口径不变）。
pub(super) fn live_terminal_name_conflicts(
    terminals: &[HerdrTerminal],
    instance_name: &str,
    dir_str: &str,
    db_bound: &[(String, String)],
) -> bool {
    !instance_name.is_empty()
        && terminals.iter().any(|term| {
            if !term.state.eq_ignore_ascii_case("live")
                || term.name.as_deref() != Some(instance_name)
            {
                return false;
            }
            let label_bound = term
                .labels
                .get("agent_panel.instance_dir")
                .is_some_and(|v| v.trim().trim_end_matches('/') == dir_str);
            let db_matches = db_bound.iter().any(|(addr, name)| {
                (!addr.is_empty() && addr == &term.address)
                    || term.name.as_deref() == Some(name.as_str())
            });
            label_bound || db_matches
        })
}

/// C601 #3：停旧进程后、写目录前的二次确认——短轮询（上限 `timeout`，生产 2s）
/// 直到扫描确认 `instance_dir` 已无活 CLI 进程；仍有活 CLI 则报错返回，
/// 调用方必须零写入（绝不覆写运行中进程正在用的目录）。空闲 shell 已由扫描
/// 排除，Codex 残留 managed daemon 不算活 CLI 本体。
pub(super) async fn ensure_no_live_cli_in_instance_dir(
    proc_root: &FsPath,
    instance_dir: &FsPath,
    agent: AgentKind,
    timeout: std::time::Duration,
) -> Result<(), ApiError> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let (cli_pids, _daemon_pids) = scan_instance_dir_occupancy(proc_root, instance_dir, agent);
        if cli_pids.is_empty() {
            return Ok(());
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            let pid_list = cli_pids
                .iter()
                .map(|pid| pid.to_string())
                .collect::<Vec<_>>()
                .join(",");
            return Err(ApiError::conflict(format!(
                "停旧进程后实例目录仍有活 CLI 进程（pid: {pid_list}），已中止重启，目录未改写"
            )));
        }
        let remaining = deadline - now;
        tokio::time::sleep(remaining.min(std::time::Duration::from_millis(100))).await;
    }
}

/// 阶段 137 S2（C597 #2）：写 `instance_dir` 之前的重名占用硬门禁。
/// CLI 本体仍在运行（进程扫描命中非 daemon 进程，或 herdr 活终端已绑定同一
/// 实例目录）→ 409「同名会话正在运行」、零写入；仅剩 Codex 残留 managed
/// daemon → 按既有清理逻辑清孤儿后放行继续。
pub(super) async fn guard_instance_dir_not_in_use_by_cli(
    state: &AppState,
    agent: AgentKind,
    instance_dir: &FsPath,
) -> Result<(), ApiError> {
    let proc_root = resolve_liveness_proc_root();
    let (cli_pids, daemon_pids) = scan_instance_dir_occupancy(&proc_root, instance_dir, agent);
    if !cli_pids.is_empty() {
        return Err(ApiError::conflict("同名会话正在运行"));
    }
    // herdr 活终端绑定同一实例目录（标签或 DB 记录对齐）同样视为同名在跑；
    // herdr 不可用/无活终端时仅以进程扫描为准（不扩大拦截面）。
    if let Ok(terminals) = state.herdr.list_terminals(true).await {
        let dir_str = instance_dir.display().to_string();
        // DB 记录对齐（profile_dir 与目标实例目录一致的活终端）。
        let db_bound: Vec<(String, String)> = state
            .db
            .list_instances()
            .unwrap_or_default()
            .into_iter()
            .filter(|rec| rec.profile_dir.trim().trim_end_matches('/') == dir_str.as_str())
            .filter_map(|rec| {
                rec.herdr_address
                    .clone()
                    .map(|addr| (addr, rec.name.clone()))
                    .or(Some((String::new(), rec.name.clone())))
            })
            .collect();
        // C601 #2 附带：绑定同一目录的同名活终端（含只剩空闲 shell 的旧终端）
        // 在写目录前拦截，避免写完 instance_dir 后 run_terminal 才因重名失败。
        let instance_name = instance_dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if live_terminal_name_conflicts(&terminals, instance_name, &dir_str, &db_bound) {
            return Err(ApiError::conflict("同名会话正在运行"));
        }
        for term in &terminals {
            if !term.state.eq_ignore_ascii_case("live") || is_idle_shell_terminal(term) {
                continue;
            }
            let label_dir = term.labels.get("agent_panel.instance_dir");
            if label_dir.is_some_and(|v| v.trim().trim_end_matches('/') == dir_str.as_str()) {
                return Err(ApiError::conflict("同名会话正在运行"));
            }
            if db_bound.iter().any(|(addr, name)| {
                (!addr.is_empty() && addr == &term.address)
                    || term.name.as_deref() == Some(name.as_str())
            }) {
                return Err(ApiError::conflict("同名会话正在运行"));
            }
        }
    }
    if !daemon_pids.is_empty() {
        // 孤儿 daemon：走既有精准清理（同 CODEX_HOME 才命中），清理后继续。
        crate::providers::codex::cleanup_stale_codex_managed_daemons(
            instance_dir,
            &state.config.user_home.join(".codex"),
        );
    }
    Ok(())
}

pub(super) async fn find_other_live_terminal_running_session(
    state: &AppState,
    agent: AgentKind,
    session_id: &str,
    exclude_target: Option<&str>,
) -> Option<(String, String, BTreeMap<String, String>)> {
    let terminals = state.herdr.list_terminals(true).await.ok()?;
    let terminals = enrich_live_terminals(&state.herdr, terminals).await;
    let stored = state.db.list_instances().unwrap_or_default();
    let mut by_name: HashMap<String, StoredInstanceRecord> = HashMap::new();
    let mut by_addr: HashMap<String, StoredInstanceRecord> = HashMap::new();
    for rec in stored {
        by_name.insert(rec.name.clone(), rec.clone());
        if let Some(ref addr) = rec.herdr_address {
            by_addr.insert(addr.clone(), rec);
        }
    }

    let exclude_owned = exclude_target.map(str::to_string);
    let session_owned = session_id.to_string();
    let user_home = state.config.user_home.clone();

    tokio::task::spawn_blocking(move || {
        for term in terminals {
            if !term.state.eq_ignore_ascii_case("live") || is_idle_shell_terminal(&term) {
                continue;
            }
            if let Some(ref ex) = exclude_owned {
                if term.address == *ex || term.name.as_deref() == Some(ex.as_str()) {
                    continue;
                }
            }
            let db_rec = match_indexed_instance_for_terminal(&term, &by_addr, &by_name);
            let Some(ag) = resolve_terminal_agent(&term, db_rec) else {
                continue;
            };
            if ag != agent {
                continue;
            }
            let sid_opt = resolve_terminal_session_id(&term, ag)
                .or_else(|| crate::sessions::lookup_session_id_for_terminal(&user_home, ag, &term));
            if sid_opt.as_deref() == Some(session_owned.as_str()) {
                let display_name = term
                    .name
                    .clone()
                    .or_else(|| db_rec.map(|r| r.name.clone()))
                    .unwrap_or_else(|| term.address.clone());
                return Some((display_name, term.address, term.labels.clone()));
            }
        }
        None
    })
    .await
    .ok()
    .flatten()
}

pub(super) fn is_terminal_binding_valid(
    term: &HerdrTerminal,
    db_rec: Option<&StoredInstanceRecord>,
    agent: Option<AgentKind>,
) -> bool {
    !terminal_effectively_idle_shell(term, agent)
        && db_rec.map_or(true, |rec| {
            agent.map_or(true, |ag| ag == rec.agent)
                && verify_profile_dir_matches_live_process(term, &rec.profile_dir)
        })
        && term
            .labels
            .get("agent_panel.agent")
            .and_then(|s| parse_terminal_agent_name(s))
            .map_or(true, |lbl_ag| agent.map_or(true, |ag| ag == lbl_ag))
}

/// C622：按 `profile_id` 实时从 DB 读取卡当前 `name`；卡已删（或无
/// profile_id / 无 DB）才回落 `fallback`（记录里的旧 `profile_name` 或
/// 标签）。纯读：绝不回写历史/实例记录、不改终端标签、不重启会话。
pub(super) fn resolve_live_profile_name(
    db: Option<&crate::db::Db>,
    profile_id: Option<&str>,
    fallback: Option<String>,
) -> Option<String> {
    if let (Some(db), Some(pid)) = (
        db,
        profile_id.map(str::trim).filter(|s| !s.is_empty()),
    ) {
        if let Ok(Some(row)) = db.get_profile(pid) {
            let name = row.summary.name.trim().to_string();
            if !name.is_empty() {
                return Some(name);
            }
        }
    }
    fallback
}

/// C622：会话列表后处理——有 `profile_id` 且已有卡名的会话按该 id 实时
/// 刷新 `profile_name`（卡已删则保留发现时的旧名）。卡名为空/冲突置 None
/// 的会话不复活（保留既有 ProfileMergeState 冲突语义）。纯读不回写。
pub(super) fn refresh_session_profile_names_live(sessions: &mut [DiscoveredSession], db: &crate::db::Db) {
    for s in sessions.iter_mut() {
        if s.profile_id.is_some() && s.profile_name.is_some() {
            s.profile_name = resolve_live_profile_name(
                Some(db),
                s.profile_id.as_deref(),
                s.profile_name.clone(),
            );
        }
    }
}

pub(super) fn build_instance_view(
    term: &HerdrTerminal,
    db_rec: Option<&StoredInstanceRecord>,
    db: Option<&crate::db::Db>,
) -> InstanceView {
    let labels: HashMap<String, String> = term
        .labels
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    let agent = resolve_terminal_agent(term, db_rec);

    // Verify that any DB/label profile binding still matches the live process's real environment.
    let binding_valid = is_terminal_binding_valid(term, db_rec, agent);

    let effective_db = if binding_valid { db_rec } else { None };

    let managed_by_panel = if !binding_valid {
        false
    } else {
        effective_db.is_some()
            || labels
                .get("agent_panel.managed")
                .is_some_and(|v| v == "true")
    };

    let session_id = agent.and_then(|ag| resolve_terminal_session_id(term, ag));

    let profile_id = if binding_valid {
        effective_db
            .map(|r| r.profile_id.clone())
            .or_else(|| labels.get("agent_panel.profile_id").cloned())
    } else {
        None
    };

    let profile_name = if binding_valid {
        // C622：按 profile_id 实时读卡名（改名后会话卡名同步更新）；
        // 卡已删才回落记录/标签里的旧名。只改读取，不回写任何记录。
        let fallback = effective_db
            .map(|r| r.profile_name.clone())
            .or_else(|| labels.get("agent_panel.profile_name").cloned());
        resolve_live_profile_name(db, profile_id.as_deref(), fallback)
    } else {
        None
    };

    let display_name = term
        .name
        .clone()
        .or_else(|| effective_db.map(|r| r.name.clone()))
        .unwrap_or_else(|| term.address.clone());

    let created_at = effective_db.map(|r| r.created_at.clone()).or_else(|| {
        term.created_ms.and_then(|ms| {
            DateTime::<Utc>::from_timestamp_millis(ms as i64).map(|dt| dt.to_rfc3339())
        })
    });

    InstanceView {
        name: display_name.clone(),
        address: term.address.clone(),
        agent,
        profile_id,
        profile_name,
        managed_by_panel,
        cwd: term.cwd.clone(),
        state: term.state.clone(),
        status: term.status_word().or_else(|| {
            Some(if term.state.is_empty() {
                "unknown".to_string()
            } else {
                term.state.clone()
            })
        }),
        turn: term.turn,
        attach_command: format!("hc attach {display_name}"),
        labels,
        profile_dir: effective_db
            .map(|r| r.profile_dir.trim())
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        created_at,
        session_id,
        reused_shell: None,
        lifecycle: extract_codinghub_lifecycle(&term.labels),
    }
}

pub(super) fn infer_agent_from_argv(argv: &[String]) -> Option<AgentKind> {
    let bin = argv.first()?;
    let exe_name = FsPath::new(bin)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(bin);
    if let Ok(kind) = AgentKind::from_str(exe_name) {
        return Some(kind);
    }
    let wrapped_rest = if is_codex_pane_launcher_token(bin) {
        Some(&argv[1..])
    } else if is_shell_binary(argv) && argv.get(1).is_some_and(|a| is_codex_pane_launcher_token(a))
    {
        Some(&argv[2..])
    } else {
        None
    };
    if let Some(rest) = wrapped_rest {
        let next = rest.iter().find(|tok| tok.as_str() != "--");
        if let Some(target_bin) = next {
            let target_name = FsPath::new(target_bin)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(target_bin);
            if let Ok(kind) = AgentKind::from_str(target_name) {
                return Some(kind);
            }
        }
        return Some(AgentKind::Codex);
    }
    None
}

pub(crate) fn is_shell_binary(argv: &[String]) -> bool {
    let Some(bin) = argv.first() else {
        return false;
    };
    let base = FsPath::new(bin)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(bin);
    let name = base.trim_start_matches('-').to_ascii_lowercase();
    matches!(
        name.as_str(),
        "bash" | "sh" | "zsh" | "fish" | "dash" | "ash"
    )
}

/// T140/C656 #1：pi/omp 宿主原生会话根（旧副本冲突判定的宿主侧）。
pub(super) fn native_host_sessions_root(user_home: &FsPath, agent: AgentKind) -> Option<PathBuf> {
    match agent {
        AgentKind::Pi => Some(user_home.join(".pi").join("agent").join("sessions")),
        AgentKind::Omp => Some(user_home.join(".omp").join("agent").join("sessions")),
        _ => None,
    }
}

/// 在会话根（直下文件 + 一层项目子目录，如 `<root>/<proj>/<file>.jsonl`）中
/// 查找目标 session_id 是否存在：文件名尾段（`..._<sid>.jsonl`）或文件头
/// JSON（`{"type":"session","id":"<sid>",...}`）任一命中即视为存在。只读。
pub(super) fn sessions_root_contains_session(root: &FsPath, session_id: &str) -> bool {
    sessions_root_contains_session_fallible(root, session_id).unwrap_or(false)
}

/// `sessions_root_contains_session` 的可失败版本：根目录 / 一层子目录的
/// `read_dir` 与条目迭代错误向上抛出，供旧副本门禁 Fail-Closed（不可读
/// 不能当成空）；文件打开失败仍按既有语义跳过。
pub(super) fn sessions_root_contains_session_fallible(
    root: &FsPath,
    session_id: &str,
) -> std::io::Result<bool> {
    use std::io::{BufRead, BufReader};
    let mut files: Vec<PathBuf> = Vec::new();
    let entries = std::fs::read_dir(root)?;
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            let sub = std::fs::read_dir(&path)?;
            for f in sub {
                let f = f?;
                files.push(f.path());
            }
        } else {
            files.push(path);
        }
    }
    for path in files {
        if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
            if stem == session_id {
                return Ok(true);
            }
            if let Some((_, tail)) = stem.rsplit_once('_') {
                if tail == session_id {
                    return Ok(true);
                }
            }
        }
        let Ok(file) = std::fs::File::open(&path) else {
            continue;
        };
        let reader = BufReader::new(file);
        for line in reader.lines().take(8).flatten() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
                if val.get("id").and_then(Value::as_str) == Some(session_id) {
                    return Ok(true);
                }
            }
            // 头几行均非会话头 JSON 时停止深挖（普通文件不冒充会话文件）。
            if !trimmed.starts_with('{') {
                break;
            }
        }
    }
    Ok(false)
}

pub(super) fn native_host_has_session(user_home: &FsPath, agent: AgentKind, session_id: &str) -> bool {
    native_host_sessions_root(user_home, agent)
        .map(|host_root| sessions_root_contains_session(&host_root, session_id))
        .unwrap_or(false)
}

pub(super) fn old_copy_unable_to_confirm_error(path: &FsPath) -> ApiError {
    ApiError::conflict(format!(
        "无法确认该会话是否只在旧副本 {}",
        path.display()
    ))
}

/// 单个旧副本目录的 Fail-Closed 检查（调用方已先算 `host_has_session`）：
/// 不存在（NotFound）/ 软链 / 非目录 / 可读且为空放行；可读命中且宿主无此
/// 会话报「保存在旧副本目录」409；元信息或遍历的非 NotFound IO 错误报
/// 「无法确认」409，绝不把不可读当成空。
pub(super) fn check_one_old_copy_sessions_dir(
    instance_dir: &FsPath,
    session_id: &str,
    host_has_session: bool,
) -> Result<(), ApiError> {
    if host_has_session || instance_dir.as_os_str().is_empty() {
        return Ok(());
    }
    let sessions_dir = instance_dir.join("agent").join("sessions");
    let meta = match std::fs::symlink_metadata(&sessions_dir) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(old_copy_unable_to_confirm_error(&sessions_dir)),
    };
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Ok(());
    }
    match sessions_root_contains_session_fallible(&sessions_dir, session_id) {
        Ok(true) => Err(ApiError::conflict(format!(
            "该会话保存在旧副本目录 {}，未自动迁移",
            sessions_dir.display()
        ))),
        Ok(false) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(old_copy_unable_to_confirm_error(&sessions_dir)),
    }
}

/// T140/C656 #1：旧副本会话冲突硬门禁（仅 pi/omp，停旧进程之前调用）。
/// 旧副本 `<instance_dir>/agent/sessions` 为非空实目录（非软链）、目标
/// session_id 只存在于该旧副本而不在宿主原生会话目录时，直接 409——零写盘、
/// 不杀旧进程、不删旧记录，绝不启动空新会话冒充续接。其余情形（软链正常、
/// 宿主已有该会话、旧副本无此会话、opencode/copilot 等）放行原生续接。
/// 不可读目录 Fail-Closed：宿主无此会话时同样 409，绝不按空目录放行。
/// 生产调用方走多来源扫描版；本单目录版保留供既有助手级测试矩阵使用。
#[allow(dead_code)]
pub(super) fn check_native_old_copy_sessions_conflict(
    agent: AgentKind,
    user_home: &FsPath,
    instance_dir: Option<&FsPath>,
    session_id: &str,
) -> Result<(), ApiError> {
    if !matches!(agent, AgentKind::Pi | AgentKind::Omp) {
        return Ok(());
    }
    let Some(instance_dir) = instance_dir else {
        return Ok(());
    };
    if native_host_has_session(user_home, agent, session_id) {
        return Ok(());
    }
    check_one_old_copy_sessions_dir(instance_dir, session_id, false)
}

/// 多来源旧副本扫描（R1 #2）：先算 `host_has_session`，宿主已有直接放行
/// （即便无关副本不可读）；否则保留显式来源（DB/标签/同名目录），并额外
/// 枚举 `instances_dir` 下全部非软链实子目录（`instances/*/agent/sessions`），
/// 去重后逐个 Fail-Closed 检查。`instances_dir` 本身存在但枚举报非 NotFound
/// IO 错误同样 Fail-Closed，路径指向 `instances_dir` 本身。
pub(super) fn check_native_old_copy_sessions_conflict_for_dirs(
    agent: AgentKind,
    user_home: &FsPath,
    explicit_dirs: &[PathBuf],
    instances_dir: Option<&FsPath>,
    session_id: &str,
) -> Result<(), ApiError> {
    if !matches!(agent, AgentKind::Pi | AgentKind::Omp) {
        return Ok(());
    }
    if native_host_has_session(user_home, agent, session_id) {
        return Ok(());
    }
    let mut dirs: Vec<PathBuf> = Vec::new();
    for dir in explicit_dirs {
        if !dir.as_os_str().is_empty() && !dirs.contains(dir) {
            dirs.push(dir.clone());
        }
    }
    if let Some(root) = instances_dir.filter(|p| !p.as_os_str().is_empty()) {
        match std::fs::symlink_metadata(root) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(old_copy_unable_to_confirm_error(root)),
            Ok(_) => match std::fs::read_dir(root) {
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return Err(old_copy_unable_to_confirm_error(root)),
                Ok(entries) => {
                    let mut scanned: Vec<PathBuf> = Vec::new();
                    for entry in entries {
                        let entry =
                            entry.map_err(|_| old_copy_unable_to_confirm_error(root))?;
                        let file_type = entry
                            .file_type()
                            .map_err(|_| old_copy_unable_to_confirm_error(root))?;
                        if file_type.is_symlink() || !file_type.is_dir() {
                            continue;
                        }
                        scanned.push(entry.path());
                    }
                    scanned.sort();
                    for dir in scanned {
                        if !dirs.contains(&dir) {
                            dirs.push(dir);
                        }
                    }
                }
            },
        }
    }
    for dir in &dirs {
        check_one_old_copy_sessions_dir(dir, session_id, false)?;
    }
    Ok(())
}

pub(super) async fn enrich_live_terminals(
    herdr: &HerdrClient,
    terminals: Vec<HerdrTerminal>,
) -> Vec<HerdrTerminal> {
    let mut enriched = Vec::with_capacity(terminals.len());
    for t in terminals {
        if t.state.eq_ignore_ascii_case("live") && (t.argv.is_empty() || t.foreground.is_none()) {
            let detailed = match herdr.get_terminal(&t.address).await {
                Ok(mut d) => {
                    if d.name.is_none() {
                        d.name = t.name;
                    }
                    if d.state.is_empty() {
                        d.state = t.state;
                    }
                    if d.status.is_none() {
                        d.status = t.status;
                    }
                    if d.turn.is_none() {
                        d.turn = t.turn;
                    }
                    if d.agent.is_none() {
                        d.agent = t.agent;
                    }
                    if d.cwd.is_empty() {
                        d.cwd = t.cwd;
                    }
                    if d.created_ms.is_none() {
                        d.created_ms = t.created_ms;
                    }
                    if d.pid.is_none() {
                        d.pid = t.pid;
                    }
                    if d.labels.is_empty() && !t.labels.is_empty() {
                        d.labels = t.labels;
                    }
                    d
                }
                Err(_) => t,
            };
            enriched.push(detailed);
        } else {
            enriched.push(t);
        }
    }
    enriched
}

#[cfg(test)]
mod s196_i567_tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn i567_script_launched_seat_with_status_app_and_child_engine_resolves_account() {
        let tmp = tempdir().unwrap();
        let proc_root = tmp.path().join("proc");
        let user_home = tmp.path().join("home");
        let agy_copy = tmp.path().join("accounts/account-copy1");
        std::fs::create_dir_all(&user_home).unwrap();
        std::fs::create_dir_all(&agy_copy).unwrap();

        // Wrapper bash (pid 7001, HOME=user_home) spawning child agy (pid 7002, HOME=agy_copy)
        std::fs::create_dir_all(proc_root.join("7001")).unwrap();
        std::fs::write(proc_root.join("7001/stat"), "7001 (bash) S 1 7001 7001 0 0\n").unwrap();
        std::fs::write(proc_root.join("7001/cmdline"), b"bash\0start-supervisor.sh\0").unwrap();
        std::fs::write(
            proc_root.join("7001/environ"),
            format!("HOME={}\0", user_home.display()),
        )
        .unwrap();

        std::fs::create_dir_all(proc_root.join("7002")).unwrap();
        std::fs::write(proc_root.join("7002/stat"), "7002 (agy) S 7001 7001 7001 0 0\n").unwrap();
        std::fs::write(
            proc_root.join("7002/cmdline"),
            b"/usr/local/bin/agy\0--conversation\0ses-1\0",
        )
        .unwrap();
        std::fs::write(
            proc_root.join("7002/environ"),
            format!("HOME={}\0", agy_copy.display()),
        )
        .unwrap();

        let mut index = ProfileAccountIndex::default();
        let meta_copy = ProfileAccountMeta {
            profile_id: "p-agy-copy".to_string(),
            name: "agy2".to_string(),
            auth_kind: AuthKind::OAuth,
            is_host_default: false,
        };
        index.by_id.insert("p-agy-copy".to_string(), meta_copy.clone());
        index.by_agent_dir.push((
            AgentKind::Antigravity,
            std::fs::canonicalize(&agy_copy).unwrap(),
            meta_copy,
        ));

        let term = HerdrTerminal {
            address: "t10".into(),
            name: Some("supervisor".into()),
            labels: BTreeMap::from([
                ("agent_panel.agent".into(), "agy".into()),
                (
                    "agent_panel.account_home".into(),
                    agy_copy.display().to_string(),
                ),
            ]),
            argv: vec!["bash".into()],
            agent: None,
            cwd: "/tmp".into(),
            state: "live".into(),
            status: Some(json!({ "app": "antigravity", "state": "working" })),
            turn: Some(9),
            created_ms: None,
            pid: Some(7001),
            foreground: Some(json!({ "pid": 7001, "argv": ["bash", "start-supervisor.sh"] })),
        };

        // Even though `is_idle_shell_terminal` considers `bash start-supervisor.sh` idle,
        // `resolve_terminal_agent_with_proc` detects `antigravity` via status.app / child process.
        assert!(is_idle_shell_terminal(&term));
        let agent = resolve_terminal_agent_with_proc(&proc_root, &term, None);
        assert_eq!(agent, Some(AgentKind::Antigravity));

        let mut view = build_instance_view(&term, None, None);
        assert_eq!(view.agent, Some(AgentKind::Antigravity));
        // Infer account reads child agy's HOME (agy_copy) rather than wrapper bash's HOME.
        let (label, pid, source) =
            infer_instance_account(&proc_root, &user_home, &term, &view, &index);
        assert_eq!(label.as_deref(), Some("副本·agy2"));
        assert_eq!(pid.as_deref(), Some("p-agy-copy"));
        assert_eq!(source, "proc");

        // Label fallback when child proc is absent: still resolves via `agent_panel.account_home`.
        std::fs::remove_dir_all(proc_root.join("7002")).unwrap();
        view.agent = resolve_terminal_agent_with_proc(&proc_root, &term, None);
        assert_eq!(view.agent, Some(AgentKind::Antigravity));
        let (label2, pid2, source2) =
            infer_instance_account(&proc_root, &user_home, &term, &view, &index);
        assert_eq!(label2.as_deref(), Some("副本·agy2"));
        assert_eq!(pid2.as_deref(), Some("p-agy-copy"));
        assert_eq!(source2, "panel");
    }

    #[test]
    fn i567_bare_idle_shell_without_status_app_remains_none() {
        let tmp = tempdir().unwrap();
        let proc_root = tmp.path().join("proc");
        std::fs::create_dir_all(&proc_root).unwrap();

        let bare = HerdrTerminal {
            address: "t11".into(),
            name: None,
            labels: BTreeMap::from([
                ("agent_panel.agent".into(), "antigravity".into()),
                ("agent_panel.account_home".into(), "/tmp/stale".into()),
            ]),
            argv: vec!["/bin/bash".into()],
            agent: None,
            cwd: "/tmp".into(),
            state: "live".into(),
            status: Some(json!({ "state": "idle" })),
            turn: Some(1),
            created_ms: None,
            pid: Some(99999),
            foreground: Some(json!({ "pid": 99999, "argv": ["/bin/bash"] })),
        };
        assert_eq!(resolve_terminal_agent_with_proc(&proc_root, &bare, None), None);
    }

    #[test]
    fn i567_status_app_claude_code_maps_to_claude() {
        let tmp = tempdir().unwrap();
        let term = HerdrTerminal {
            address: "t13".into(),
            name: Some("leader".into()),
            labels: BTreeMap::new(),
            argv: vec!["/bin/bash".into()],
            agent: None,
            cwd: "/tmp".into(),
            state: "live".into(),
            status: Some(json!({ "app": "claude-code", "state": "working" })),
            turn: Some(10),
            created_ms: None,
            pid: Some(88888),
            foreground: Some(json!({ "pid": 88888, "argv": ["bash", "start-leader.sh"] })),
        };
        assert_eq!(
            resolve_terminal_agent_with_proc(tmp.path(), &term, None),
            Some(AgentKind::Claude)
        );
    }
}
