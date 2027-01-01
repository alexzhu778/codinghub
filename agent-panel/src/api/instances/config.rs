use super::*;


// ===== 阶段 137 S2（C597 #1）：共用快照重启动函数 =====
//
// `switch_instance_profile`（原壳换号）与 `restart_instance`（绑定
// claude/codex 非 test-full-copy API 卡的「重启会话」）共用本函数生成新快照，
// 无论复用壳还是重建终端都严格按四步执行：
//   1. 零写盘前置检查（条目存在、解密成功、session_id 可识别、cwd 存在、
//      argv 能生成）：任一步失败直接报错 returns，旧会话继续跑、目录零写入。
//   2. 停旧进程并确认目录无活 CLI 进程。
//   3. 备份 → 写快照与脚本（失败从备份还原）：写入前把将被改写的配置文件
//      备份到临时位置（0600）；写失败立刻还原并报错（会话已停、可重启动）。
//   4. 启新 → 成功后更新 DB 绑定与标签 → 删除临时备份。

pub(super) const SNAPSHOT_CONFIG_FILE_NAMES: &[&str] = &[
    "settings.json",
    ".claude.json",
    ".credentials.json",
    "config.toml",
    "auth.json",
    "agent-panel-model-catalog.json",
    "run-session.sh",
];

#[derive(Debug, Clone)]
pub(super) enum SnapshotFileBackupState {
    Missing,
    Directory,
    File(Vec<u8>),
}

pub(super) struct SnapshotDirBackup {
    pub(super) backup_dir: PathBuf,
    pub(super) entries: Vec<(&'static str, SnapshotFileBackupState)>,
}

pub(super) fn backup_instance_config_files(
    instance_dir: &FsPath,
) -> std::result::Result<SnapshotDirBackup, ApiError> {
    std::fs::create_dir_all(instance_dir).map_err(|err| {
        ApiError::internal(format!(
            "创建实例目录 {} 失败（会话已停止，可重新启动会话）: {err}",
            instance_dir.display()
        ))
    })?;
    let backup_dir = instance_dir.join(format!(
        ".snapshot-backup-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&backup_dir).map_err(|err| {
        ApiError::internal(format!(
            "创建快照临时备份目录失败（会话已停止，可重新启动会话）: {err}"
        ))
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(
            &backup_dir,
            std::fs::Permissions::from_mode(0o700),
        );
    }
    let mut entries: Vec<(&'static str, SnapshotFileBackupState)> = Vec::new();
    for name in SNAPSHOT_CONFIG_FILE_NAMES {
        let path = instance_dir.join(name);
        let state = match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
                SnapshotFileBackupState::Directory
            }
            Ok(_) => {
                // 符号链接按目标内容备份；恢复时以真实文件原子写回（内容一致，
                // 且 atomic rename 绝不顺软链改写宿主文件）。
                match std::fs::read(&path) {
                    Ok(bytes) => {
                        let backup_path = backup_dir.join(name);
                        match crate::backup::atomic_write_file(&backup_path, &bytes, true) {
                            Ok(()) => SnapshotFileBackupState::File(bytes),
                            Err(err) => {
                                let _ = std::fs::remove_dir_all(&backup_dir);
                                return Err(ApiError::internal(format!(
                                    "写入快照临时备份失败（会话已停止，可重新启动会话）: {err:#}"
                                )));
                            }
                        }
                    }
                    Err(_) => SnapshotFileBackupState::Directory,
                }
            }
            Err(_) => SnapshotFileBackupState::Missing,
        };
        entries.push((name, state));
    }
    Ok(SnapshotDirBackup {
        backup_dir,
        entries,
    })
}

pub(super) fn restore_instance_config_files(
    instance_dir: &FsPath,
    backup: &SnapshotDirBackup,
) -> std::result::Result<(), Vec<String>> {
    let mut failed_names: Vec<String> = Vec::new();
    for (name, state) in &backup.entries {
        let path = instance_dir.join(name);
        match state {
            SnapshotFileBackupState::Missing => {
                // 写入前不存在：新生成的文件一并移除，原目录条恢复空缺。
                match std::fs::symlink_metadata(&path) {
                    Ok(meta) => {
                        if !meta.is_dir() || meta.file_type().is_symlink() {
                            if let Err(err) = std::fs::remove_file(&path) {
                                eprintln!(
                                    "[agent-panel] 快照还原移除新文件失败 {name}: {err:#}"
                                );
                                failed_names.push((*name).to_string());
                            }
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => {
                        eprintln!(
                            "[agent-panel] 快照还原读取新文件元信息失败 {name}: {err:#}"
                        );
                        failed_names.push((*name).to_string());
                    }
                }
            }
            SnapshotFileBackupState::Directory => {
                // 原本就是目录（含失败注入）保持原样。
            }
            SnapshotFileBackupState::File(bytes) => {
                if let Err(err) = crate::backup::atomic_write_file(&path, bytes, true) {
                    eprintln!("[agent-panel] 快照还原写回失败 {name}: {err:#}");
                    failed_names.push((*name).to_string());
                }
            }
        }
    }
    if failed_names.is_empty() {
        Ok(())
    } else {
        Err(failed_names)
    }
}

pub(super) fn cleanup_snapshot_backup(backup: &SnapshotDirBackup) {
    let _ = std::fs::remove_dir_all(&backup.backup_dir);
}

pub(super) struct ProfileSnapshotSwitchPlan {
    pub(super) target: String,
    pub(super) term: HerdrTerminal,
    pub(super) db_rec: Option<StoredInstanceRecord>,
    pub(super) agent: AgentKind,
    pub(super) row: crate::db::ProfileRow,
    pub(super) payload: crate::models::SecretPayload,
    pub(super) session_id: String,
    pub(super) cwd_path: PathBuf,
    pub(super) instance_name: String,
    pub(super) instance_dir: PathBuf,
    pub(super) full_access: bool,
    pub(super) extra_resume_args: Vec<String>,
    pub(super) mail_inject: Option<PanelMailInject>,
    pub(super) base_labels: BTreeMap<String, String>,
    /// I-310 / C643 #1 / I-403（C941）：新建会话时明确指定的临时模型/等级，
    /// 由调用方显式传入实例记录里的 `(launch_model, launch_effort)`。
    /// C948：执行函数内按环境类重定目标——同类原样保留并去重携带；跨类换号
    /// 模型按目标环境（丢弃原模型）、档位保留原会话的（钳制到目标模型支持范围）。
    pub(super) launch_override: Option<(Option<String>, Option<String>)>,
}

/// C945：launch override 的环境类——原生宿主默认（builtin-host-*）、
/// 第三方 API 卡、其他隔离卡三类。跨类换号时原环境显式模型对目标端点
/// 无效（如原生 GPT 模型带到 DeepSeek API），必须以目标环境为准。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LaunchEnvClass {
    HostDefault,
    Api,
    Isolated,
}

pub(super) fn launch_env_class(profile_id: &str, is_api_auth: bool) -> LaunchEnvClass {
    if crate::api::system::is_builtin_host_profile_id(profile_id) {
        LaunchEnvClass::HostDefault
    } else if is_api_auth {
        LaunchEnvClass::Api
    } else {
        LaunchEnvClass::Isolated
    }
}

/// C948（leader 定）：跨环境类换号时**模型按目标环境、档位保留原会话的**——
/// 丢弃原模型、保留原档位（经目标模型支持范围钳制）；同类续接原样保留。
/// 原绑定类未知时按跨类处理（保留档位、丢弃模型）。无 override 返回 None。
pub(super) fn retarget_launch_override_for_env(
    bound_class: Option<LaunchEnvClass>,
    target_class: LaunchEnvClass,
    launch_override: Option<(Option<String>, Option<String>)>,
    agent: AgentKind,
    target_model: Option<&str>,
    cached_models: Option<&[crate::models::RuntimeModelOption]>,
) -> Option<(Option<String>, Option<String>)> {
    let (orig_model, orig_effort) = launch_override?;
    if bound_class == Some(target_class) {
        return Some((orig_model, orig_effort));
    }
    let clamped = orig_effort
        .as_deref()
        .and_then(|e| closest_supported_effort(agent, target_model, e, cached_models));
    if let (Some(orig), Some(chosen)) = (orig_effort.as_deref(), clamped.as_deref()) {
        if !orig.trim().eq_ignore_ascii_case(chosen) {
            eprintln!(
                "[agent-panel] C948 跨环境换号：目标模型 {} 不支持原档位 {}，改用最接近档位 {}",
                target_model.unwrap_or("(未指定)"),
                orig.trim(),
                chosen
            );
        }
    }
    match clamped {
        Some(effort) => Some((None, Some(effort))),
        None => None,
    }
}

/// 通用档位排序（none<minimal<low<medium<high<xhigh<max<ultra），未知词返回 None。
fn effort_universal_rank(level: &str) -> Option<i32> {
    match level.trim().to_ascii_lowercase().as_str() {
        "none" | "off" => Some(0),
        "minimal" => Some(1),
        "low" => Some(2),
        "medium" => Some(3),
        "high" => Some(4),
        "xhigh" => Some(5),
        "max" => Some(6),
        "ultra" => Some(7),
        _ => None,
    }
}

/// C948：把原档位钳制到目标模型支持范围内的最接近一档。
/// 支持列表来源：目标条目 cached_models 中该模型 `reasoning_levels`，缺失时回退引擎档位梯。
/// 返回 None 仅当原档位为空/auto/default（无显式档位）；自定义不可排序档位原样保留；
/// 无已知支持列表（未知引擎且无缓存）同样原样保留。距离相同取较低一档。
pub(super) fn closest_supported_effort(
    agent: AgentKind,
    target_model: Option<&str>,
    effort: &str,
    cached_models: Option<&[crate::models::RuntimeModelOption]>,
) -> Option<String> {
    let trimmed = effort.trim();
    let norm = trimmed.to_ascii_lowercase();
    if norm.is_empty() || matches!(norm.as_str(), "auto" | "default") {
        return None;
    }
    let mut supported: Vec<String> = Vec::new();
    if let (Some(model), Some(cache)) = (target_model, cached_models) {
        if let Some(entry) = cache.iter().find(|m| m.id.eq_ignore_ascii_case(model.trim())) {
            if let Some(levels) = entry.reasoning_levels.as_ref() {
                supported = levels
                    .iter()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
            }
        }
    }
    if supported.is_empty() {
        let ladder: &[&str] = match agent {
            AgentKind::Claude => crate::providers::claude::CLAUDE_GLOBAL_EFFORT_LEVELS,
            AgentKind::Codex => crate::api::profiles::CODEX_RUNTIME_EFFORT_LEVELS,
            AgentKind::Antigravity => crate::providers::antigravity::AGY_RUNTIME_THINKING_LEVELS,
            AgentKind::Pi => crate::providers::pi::PI_THINKING_LEVELS,
            _ => &[],
        };
        supported = ladder.iter().map(|s| s.to_string()).collect();
    }
    if supported.is_empty() {
        return Some(trimmed.to_string());
    }
    if let Some(hit) = supported.iter().find(|s| s.eq_ignore_ascii_case(&norm)) {
        return Some(hit.clone());
    }
    let Some(want) = effort_universal_rank(&norm) else {
        return Some(trimmed.to_string());
    };
    let mut ranked: Vec<(i32, String)> = supported
        .iter()
        .filter_map(|s| effort_universal_rank(s).map(|r| (r, s.clone())))
        .collect();
    if ranked.is_empty() {
        return Some(trimmed.to_string());
    }
    ranked.sort_by_key(|(r, _)| *r);
    let mut best: Option<(i32, i32, String)> = None; // (distance, rank, level)
    for (rank, level) in ranked {
        let dist = (rank - want).abs();
        let better = match &best {
            None => true,
            Some((bd, br, _)) => dist < *bd || (dist == *bd && rank < *br),
        };
        if better {
            best = Some((dist, rank, level));
        }
    }
    best.map(|(_, _, level)| level)
}

/// C945：由 DB 记录的原绑定条目解析其环境类（内置宿主坑位直接命中；
/// 其余查条目表按鉴权类型判定；查不到返回 None）。
pub(super) fn bound_launch_env_class(
    state: &AppState,
    db_rec: Option<&StoredInstanceRecord>,
) -> Option<LaunchEnvClass> {
    let rec = db_rec?;
    if crate::api::system::is_builtin_host_profile_id(&rec.profile_id) {
        return Some(LaunchEnvClass::HostDefault);
    }
    let row = state.db.get_profile(&rec.profile_id).ok().flatten()?;
    let is_api = row.summary.auth_kind == AuthKind::ApiKey
        || row.summary.base_url.as_deref().is_some_and(|s| !s.trim().is_empty());
    Some(launch_env_class(&row.summary.id, is_api))
}

/// C646 #2：真机 `codex-cli 0.177.4` 实测不可在 `[model_providers.<id>]` 中重定义为
/// 任意第三方 OpenAI-compatible 供应商的内置供应商名：
/// - `openai` / `ollama` / `lmstudio`：`model_providers contains reserved built-in provider IDs`
/// - `amazon-bedrock` / `gcp`：仅允许覆写其专属白名单字段（`other non-default provider fields are not supported`），
///   不能写入第三方 API 卡的 `name` / `wire_api` / `env_key` 等别名表。
pub(super) const CODEX_NON_REDEFINABLE_BUILTIN_PROVIDERS: &[&str] =
    &["openai", "ollama", "lmstudio", "amazon-bedrock", "gcp"];

/// C646 #2：真机 `codex-cli 0.177.4` 实测无需 `[model_providers.<id>]` 即可作为
/// `model_provider = "<id>"` 原生识别的内置供应商名（与不可重定义语义分离，便于
/// 后续 Codex 版本只增改其一而不互相污染）。恢复到官方/宿主默认时命中本表不算
/// 第三方 API 会话，不被 I-296 守卫误拦。
pub(super) const CODEX_BUILTIN_RECOGNIZED_PROVIDERS: &[&str] =
    &["openai", "ollama", "lmstudio", "amazon-bedrock", "gcp"];

/// 写实例目录配置文件前校验：实例目录本身及目标文件若已存在，均不得为软链，避免误写宿主文件。
pub(super) fn assert_instance_config_not_symlink(
    instance_dir: &FsPath,
    file_name: &str,
) -> Result<(), ApiError> {
    if let Ok(meta) = std::fs::symlink_metadata(instance_dir) {
        if meta.file_type().is_symlink() {
            return Err(ApiError::bad_request(format!(
                "拒绝写入软链实例目录: {}",
                instance_dir.display()
            )));
        }
    }
    let target = instance_dir.join(file_name);
    if let Ok(meta) = std::fs::symlink_metadata(&target) {
        if meta.file_type().is_symlink() {
            return Err(ApiError::bad_request(format!(
                "拒绝写入软链配置文件: {}",
                target.display()
            )));
        }
    }
    Ok(())
}

/// 严格只读查询单个 Codex 会话（按 `session_id` 精确匹配单文件）记录的 `model_provider`。
/// 绝不写入任何 `sessions/` 或 `state_*.sqlite` 文件。
pub(super) fn read_codex_session_model_provider(
    session_id: &str,
    instance_dir: &FsPath,
    user_home: &FsPath,
) -> Option<String> {
    let roots = [instance_dir.to_path_buf(), user_home.join(".codex")];
    read_codex_session_model_provider_in_roots(session_id, &roots)
}

pub(super) fn read_codex_session_model_provider_in_roots(
    session_id: &str,
    roots: &[PathBuf],
) -> Option<String> {
    fn read_provider_from_rollout_first_line(path: &FsPath, session_id: &str) -> Option<String> {
        use std::io::BufRead;
        let file = std::fs::File::open(path).ok()?;
        let mut reader = std::io::BufReader::new(file);
        let mut first_line = String::new();
        reader.read_line(&mut first_line).ok()?;
        let meta: serde_json::Value = serde_json::from_str(first_line.trim()).ok()?;
        if meta.get("type").and_then(|v| v.as_str()) != Some("session_meta") {
            return None;
        }
        let payload = meta.get("payload")?;
        if let Some(id) = payload.get("id").and_then(|v| v.as_str()) {
            if id != session_id {
                return None;
            }
        }
        payload
            .get("model_provider")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }

    fn find_single_rollout_provider(dir: &FsPath, session_id: &str) -> Option<String> {
        let entries = std::fs::read_dir(dir).ok()?;
        for ent in entries.flatten() {
            let p = ent.path();
            if p.is_dir() {
                if let Some(found) = find_single_rollout_provider(&p, session_id) {
                    return Some(found);
                }
                continue;
            }
            let name = ent.file_name();
            let name_s = name.to_string_lossy();
            if name_s.ends_with(".jsonl") && name_s.contains(session_id) {
                if let Some(found) = read_provider_from_rollout_first_line(&p, session_id) {
                    return Some(found);
                }
            }
        }
        None
    }

    for root in roots {
        let sessions_dir = root.join("sessions");
        if sessions_dir.is_dir() {
            if let Some(found) = find_single_rollout_provider(&sessions_dir, session_id) {
                return Some(found);
            }
        }
    }
    for root in roots {
        if let Ok(entries) = std::fs::read_dir(root) {
            for ent in entries.flatten() {
                let p = ent.path();
                let name = ent.file_name();
                let name_s = name.to_string_lossy();
                if p.is_file() && name_s.starts_with("state_") && name_s.ends_with(".sqlite") {
                    let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                        | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
                    if let Ok(conn) = rusqlite::Connection::open_with_flags(&p, flags) {
                        if let Ok(prov) = conn.query_row(
                            "SELECT model_provider FROM threads WHERE id = ?1 LIMIT 1",
                            rusqlite::params![session_id],
                            |r| r.get::<_, String>(0),
                        ) {
                            let trimmed = prov.trim();
                            if !trimmed.is_empty() {
                                return Some(trimmed.to_string());
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

/// I-296：只读探测宿主 `~/.codex/config.toml` 的 `[model_providers.<name>]`
/// 表是否定义了指定供应商（用户在原生环境自配时，第三方 API 会话恢复到
/// 宿主默认账号可照旧放行）。绝不写宿主文件；读不出 / 表头不存在 /
/// TOML 损坏一律按「未定义」返回 `false`。通过 `toml_edit::DocumentMut`
/// 严格解析，避免损坏 TOML 或多行字符串内形似表头行误判放行。
pub(super) fn codex_host_config_defines_provider(user_home: &FsPath, provider: &str) -> bool {
    let cfg_path = user_home.join(".codex").join("config.toml");
    let Ok(text) = std::fs::read_to_string(&cfg_path) else {
        return false;
    };
    let Ok(doc) = text.parse::<toml_edit::DocumentMut>() else {
        return false;
    };
    doc.get("model_providers")
        .and_then(|item| item.as_table_like())
        .and_then(|tbl| tbl.get(provider))
        .is_some_and(|item| item.is_table_like())
}

/// C607/C608 共用函数：Codex 跨供应商重启 / 换号 / 历史恢复兼容校验与旧 id 别名解析。
/// - 仅读宿主，绝不改写宿主 `sessions/` 或 `state_*.sqlite`；
/// - 内置保留名（`openai`/`ollama`/`lmstudio`）切第三方 API → 第 1 步零写盘返回 409；
/// - 第三方 API 会话换号到官方账号（`allow_api_to_official_guard = true`）→ 零写盘返回 409；
/// - 自定义供应商 → 第三方 API 卡：返回 `Ok(Some(old_provider))`，由调用方在写入本会话 `config.toml` 时用旧 id 定义新条目供应商表；
/// - 找不到会话文件或读不出供应商时：不猜测，记一行日志（不含 key）并返回 `Ok(None)` 按目标条目正常写入。
/// - I-296 例外：`host_default_exempt = true`（目标为宿主默认账号）且宿主
///   `config.toml` 的 `[model_providers.<old>]` 确有定义时，官方守卫放行
///   （返回 `Ok(None)`）；其余情形守卫照旧 409。
pub(super) fn resolve_codex_resume_provider_compat(
    agent: AgentKind,
    session_id: &str,
    instance_dir: &FsPath,
    user_home: &FsPath,
    target_is_api_card: bool,
    allow_api_to_official_guard: bool,
    host_default_exempt: bool,
) -> Result<Option<String>, ApiError> {
    if agent != AgentKind::Codex {
        return Ok(None);
    }
    let Some(old_provider) = read_codex_session_model_provider(session_id, instance_dir, user_home)
    else {
        eprintln!(
            "[agent-panel] codex 会话 {session_id} 未读出原 model_provider，按目标条目正常写入"
        );
        return Ok(None);
    };
    if target_is_api_card {
        let is_non_redefinable = CODEX_NON_REDEFINABLE_BUILTIN_PROVIDERS
            .iter()
            .any(|b| b.eq_ignore_ascii_case(&old_provider));
        if is_non_redefinable {
            let msg = if old_provider.eq_ignore_ascii_case("openai") {
                "这个 Codex 会话是用官方账号创建的，Codex 不支持把它接到第三方 API 上。请用该 API 新建会话。"
                    .to_string()
            } else {
                format!(
                    "这个 Codex 会话是用 Codex 内置的 {old_provider} 创建的，Codex 不支持把它接到第三方 API 上。请用该 API 新建会话。"
                )
            };
            return Err(ApiError::conflict(msg));
        }
        return Ok(Some(old_provider));
    }
    let is_builtin_recognized = CODEX_BUILTIN_RECOGNIZED_PROVIDERS
        .iter()
        .any(|b| b.eq_ignore_ascii_case(&old_provider));
    if allow_api_to_official_guard && !is_builtin_recognized {
        // I-296 例外：目标是宿主默认账号，且宿主 config.toml 确实定义了
        // 该会话的供应商名（用户原生环境自配）→ 照旧放行。只读解析，
        // 读不出/损坏按未定义处理，落到下方 409。
        if host_default_exempt && codex_host_config_defines_provider(user_home, &old_provider) {
            return Ok(None);
        }
        return Err(ApiError::conflict(
            "这个 Codex 会话是用第三方 API 创建的，Codex 不支持把它接到官方账号上。请用官方账号新建会话。",
        ));
    }
    Ok(None)
}

/// C616：第 3 步写快照失败后的还原收口——全部成功才删备份并报「配置已恢复」；
/// 任一项失败则保留备份目录并写明失败文件名与备份目录位置。
pub(super) fn handle_step3_snapshot_write_failure(
    instance_dir: &FsPath,
    backup: &SnapshotDirBackup,
    write_err: &str,
) -> ApiError {
    match restore_instance_config_files(instance_dir, backup) {
        Ok(()) => {
            cleanup_snapshot_backup(backup);
            ApiError::internal(format!(
                "写入新快照失败，已还原旧配置文件；原会话已停止，配置已恢复，可重新启动：{write_err}"
            ))
        }
        Err(failed_names) => ApiError::internal(format!(
            "写入新快照失败（{write_err}）；原会话已停止，配置未能完整恢复（失败文件：{}），备份目录保留在 {}",
            failed_names.join(", "),
            backup.backup_dir.display()
        )),
    }
}

/// C614 #1 / C616：第 4 步启新失败后的安全回滚：
/// 1) 调第 2 步同源的 `ensure_no_live_cli_in_instance_dir` 确认目录内已无活 CLI；
/// 2) 确认已停 → 还原旧配置与 `run-session.sh`；全部成功才删备份并报「原会话已停止，配置已恢复，可重新启动」；
///    有还原失败则保留备份目录，报错写明「原会话已停止，配置未能完整恢复」、失败文件名与备份目录位置；
/// 3) 确认不了已停 → 绝不还原磁盘快照、保留备份目录并在报错中写明位置。
pub(super) async fn rollback_snapshot_after_launch_failure(
    instance_dir: &FsPath,
    agent: AgentKind,
    backup: &SnapshotDirBackup,
    reason: &str,
) -> ApiError {
    match ensure_no_live_cli_in_instance_dir(
        &resolve_liveness_proc_root(),
        instance_dir,
        agent,
        std::time::Duration::from_secs(2),
    )
    .await
    {
        Ok(()) => match restore_instance_config_files(instance_dir, backup) {
            Ok(()) => {
                cleanup_snapshot_backup(backup);
                ApiError::internal(format!(
                    "{reason}；原会话已停止，配置已恢复，可重新启动"
                ))
            }
            Err(failed_names) => ApiError::internal(format!(
                "{reason}；原会话已停止，配置未能完整恢复（失败文件：{}），备份目录保留在 {}",
                failed_names.join(", "),
                backup.backup_dir.display()
            )),
        },
        Err(live_err) => ApiError::internal(format!(
            "{reason}；未能确认新进程已停止（{}），未自动还原配置，备份目录保留在 {}",
            live_err.message,
            backup.backup_dir.display()
        )),
    }
}

pub(super) async fn execute_profile_snapshot_switch(
    state: &AppState,
    plan: ProfileSnapshotSwitchPlan,
) -> Result<InstanceView, ApiError> {
    let ProfileSnapshotSwitchPlan {
        target,
        term,
        db_rec,
        agent,
        row,
        mut payload,
        session_id,
        cwd_path,
        instance_name,
        instance_dir,
        full_access,
        extra_resume_args,
        mail_inject,
        base_labels,
        launch_override,
    } = plan;

    // ---- 第 1 步：零写盘前置检查（失败时旧会话继续跑、目录零写入） ----
    let _ = decrypt_row_payload(state, &row)?;
    if state.db.get_profile(&row.summary.id)?.is_none() {
        return Err(ApiError::not_found(format!(
            "profile {} not found",
            row.summary.id
        )));
    }
    let session_id = crate::sessions::validate_session_id(&session_id)
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    if !cwd_path.exists() || !cwd_path.is_dir() {
        return Err(ApiError::bad_request(format!(
            "工作目录不存在或不是目录: {}",
            cwd_path.display()
        )));
    }
    let host_default_target =
        profile_host_default_target(agent, &payload, &state.config.user_home)
            .map_err(|e| ApiError::bad_request(e.to_string()))?;
    let is_host_default = matches!(host_default_target, Some((_, true)));
    // C607/C608：第 1 步零写盘阶段即完成 Codex 跨供应商兼容校验与旧 id 别名解析；
    // 命中 409 时原会话继续运行、实例目录与宿主 sessions/ 零写入。
    let target_is_api_card = row.summary.auth_kind == AuthKind::ApiKey
        || payload
            .base_url
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
    if let Some(alias_provider) = resolve_codex_resume_provider_compat(
        agent,
        &session_id,
        &instance_dir,
        &state.config.user_home,
        target_is_api_card,
        true,
        false,
    )? {
        payload
            .provider_options
            .insert("codexModelProvider".to_string(), alias_provider.clone());
        payload
            .provider_options
            .insert("providerId".to_string(), alias_provider);
    }
    if agent == AgentKind::Codex && !is_host_default {
        assert_instance_config_not_symlink(&instance_dir, "config.toml")?;
    }
    let runtime_settings = row
        .summary
        .runtime_settings
        .clone()
        .filter(|s| !s.is_empty());
    // C948：跨环境类换号（原生↔API 等）——模型按目标环境（丢弃原模型）、
    // 档位保留原会话的（钳制到目标模型支持范围，不支持时取最接近档并记日志）。
    let target_env_class = if is_host_default {
        LaunchEnvClass::HostDefault
    } else if target_is_api_card {
        LaunchEnvClass::Api
    } else {
        LaunchEnvClass::Isolated
    };
    let clamp_target_model: Option<String> = runtime_settings
        .as_ref()
        .and_then(|s| s.default_model.as_deref())
        .or(payload.model.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let bound_class = bound_launch_env_class(state, db_rec.as_ref());
    // D-112：官方鉴权环境互切（原生 HostDefault ↔ 官方副本 Isolated，或无 DB 绑定的原生活会话切官方副本）
    // 均属同厂商官方鉴权，一律全传原模型与原思考等级。
    let launch_override = if target_env_class != LaunchEnvClass::Api
        && bound_class != Some(LaunchEnvClass::Api)
    {
        launch_override
    } else {
        retarget_launch_override_for_env(
            bound_class,
            target_env_class,
            launch_override,
            agent,
            clamp_target_model.as_deref(),
            row.summary.cached_models.as_deref(),
        )
    };
    // I-310：调用方显式传入的新建时临时模型/等级 → 经 translator 重新带上，
    // 优先于卡片默认值；无 override（换号/目标已换）时为空、不带任何参数。
    let launch_args: Vec<String> = match &launch_override {
        Some((launch_model, launch_effort)) => {
            let engine_table =
                crate::engines::load_for_paths(&state.config.data_dir, &state.config.user_home)
                    .unwrap_or_else(|_| crate::engines::load_default());
            engine_table.translate_launch_model_effort(
                agent,
                launch_model.as_deref(),
                launch_effort.as_deref(),
                &extra_resume_args,
            )
            .0
        }
        None => Vec::new(),
    };
    // argv 能否生成：以最终 resume argv 同源参数试生成（临时 env 仅供
    // host-default 运行旗标纯函数消费，不落盘）。
    {
        let mut scratch_env: HashMap<String, String> = HashMap::new();
        let mut trial_args: Vec<String> = Vec::new();
        if is_host_default {
            if let Some(settings) = runtime_settings.as_ref() {
                // C945 去重：launch_args 已含模型/档位时，宿主默认旗标不得再生成一份
                // （--model 重复会让 codex 直接拒绝启动），把 launch 词元作既有覆盖传入。
                let existing_tokens: Vec<String> = launch_args
                    .iter()
                    .chain(extra_resume_args.iter())
                    .cloned()
                    .collect();
                trial_args = build_host_default_runtime_cli_flags(
                    state,
                    agent,
                    &row.summary.id,
                    row.summary.cached_models.as_deref(),
                    settings,
                    &existing_tokens,
                    &mut scratch_env,
                );
            }
        }
        trial_args.extend(launch_args.iter().cloned());
        trial_args.extend(extra_resume_args.iter().cloned());
        let _trial_argv = crate::sessions::wrap_pane_launch_argv_from_config(
            &state.config,
            agent,
            crate::sessions::build_resume_argv_from_config(
                &state.config,
                agent,
                &session_id,
                full_access,
                &trial_args,
            )
            .map_err(|e| ApiError::bad_request(e.to_string()))?,
        );
    }

    // 同 agent 切换串行锁：第 2–4 步全程持有（与既有换号锁语义一致）。
    let switch_lock = crate::quota::agent_switch_lock(agent);
    let _switch_guard = switch_lock.lock().await;

    // 同步旧隔离目录内已轮转的 OAuth 凭据回其 vault 卡（只读旧目录、写 DB）。
    if let Some(ref prev_rec) = db_rec {
        let prev_dir = PathBuf::from(&prev_rec.profile_dir);
        if prev_rec.profile_dir.trim().is_empty() == false && prev_dir.exists() {
            let _ = crate::quota::sync_live_oauth_back_to_profile(
                state,
                &prev_rec.profile_id,
                agent,
                &prev_dir,
                true,
            );
        }
    }

    // ---- 第 2 步：停旧进程（复用壳回壳 / 重建杀终端），确认目录无活 CLI ----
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
        reset_shell_pty_after_stop(term.pid).await;
        let _ = state.herdr.send_keys(&target, vec![String::from("ctrl+c")]).await;
        terminate_non_shell_dir_processes_excluding(&instance_dir, term.pid).await;
    } else {
        let _ = state.herdr.kill(&target).await;
        let _ = state.herdr.rm(&target).await;
        let instances_root = state.config.instances_dir();
        if instance_dir.starts_with(&instances_root)
            && instance_dir != instances_root
            && instance_dir.exists()
            && !instance_dir.is_symlink()
        {
            terminate_orphaned_dir_processes(&instance_dir).await;
        }
    }

    // C601 #3：第 2 步真二次确认——停旧后短轮询（最长 2s）再次扫描，确认该目录
    // 已无活 CLI 进程才进入第 3 步写盘；仍存活则直接报错、零写入（备份目录亦不创建）。
    ensure_no_live_cli_in_instance_dir(
        &resolve_liveness_proc_root(),
        &instance_dir,
        agent,
        std::time::Duration::from_secs(2),
    )
    .await?;

    // ---- 第 3 步：备份 → 写快照与脚本（失败还原旧文件） ----
    let backup = backup_instance_config_files(&instance_dir)?;
    let write_outcome: Result<(HashMap<String, String>, PathBuf), ApiError> = async {
        let provider = provider_for(agent);
        ensure_api_snapshot_skeleton(state, agent, &row, &payload, &instance_dir)?;
        let mut env_map = if is_host_default && agent == AgentKind::Antigravity {
            let mut env =
                crate::providers::antigravity::build_account_env(&state.config.user_home, true);
            for (k, v) in &payload.extra_env {
                let kt = k.trim();
                if !kt.is_empty() && kt != crate::providers::antigravity::AGY_ACCOUNT_HOME_ENV {
                    env.insert(kt.to_string(), v.clone());
                }
            }
            env
        } else {
            provider.prepare_isolated_dir_with_options(
                &instance_dir,
                &state.config.user_home,
                &payload,
                isolated_dir_options_for_profile(&row),
            )?
        };
        inject_pane_launch_env(&state.config, agent, &mut env_map);

        let mut resume_tokens: Vec<String> = Vec::new();
        if is_host_default {
            if let Some(settings) = runtime_settings.as_ref() {
                // C945 去重（同 trial）：launch 覆盖优先且只出现一次，宿主默认
                // 同名参数（--model / 档位）由 build_runtime_flag_args 的既有覆盖
                // 检测跳过；跨类换号时 launch_args 为空，纯目标宿主默认参数。
                let existing_tokens: Vec<String> = launch_args
                    .iter()
                    .chain(extra_resume_args.iter())
                    .cloned()
                    .collect();
                resume_tokens = build_host_default_runtime_cli_flags(
                    state,
                    agent,
                    &row.summary.id,
                    row.summary.cached_models.as_deref(),
                    settings,
                    &existing_tokens,
                    &mut env_map,
                );
            }
        } else {
            inject_instance_marker(&mut env_map, &instance_dir);
            if let Some(mut settings) = runtime_settings.clone() {
                if agent == AgentKind::Antigravity {
                    if let Some(ref m) = settings.default_model {
                        if !crate::api::profiles::is_agy_model_valid_in_cache(
                            Some(&state.config.data_dir),
                            &row.summary.id,
                            row.summary.cached_models.as_deref(),
                            m,
                        ) {
                            settings.default_model = None;
                            settings.default_thinking_level = None;
                        }
                    }
                }
                let ctx = crate::api::profiles::runtime_apply_context(agent, &payload);
                provider.apply_runtime_settings_to_isolated_dir(
                    &instance_dir,
                    &settings,
                    &ctx,
                )?;
            }
            if agent == AgentKind::Codex && target_is_api_card {
                let target_model = runtime_settings
                    .as_ref()
                    .and_then(|s| s.default_model.as_deref())
                    .or(payload.model.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(model) = target_model {
                    // I-310：新建时临时模型（launch_args）优先于卡片默认模型，
                    // 已带 -m/--model 时绝不再追加卡片默认 -m。
                    let has_model_token = resume_tokens
                        .iter()
                        .chain(launch_args.iter())
                        .any(|t| t == "-m" || t == "--model" || t.starts_with("--model="));
                    if !has_model_token {
                        resume_tokens.push("-m".to_string());
                        resume_tokens.push(model.to_string());
                    }
                }
            }
        }
        // I-310：临时模型/等级参数在卡片默认参数之后、邮局重启参数之前合入
        // （CLI 旗标优先于隔离目录内卡片默认配置），无 override 时为空。
        resume_tokens.extend(launch_args.iter().cloned());
        resume_tokens.extend(extra_resume_args.iter().cloned());
        let mut argv = crate::sessions::wrap_pane_launch_argv_from_config(
            &state.config,
            agent,
            crate::sessions::build_resume_argv_from_config(
                &state.config,
                agent,
                &session_id,
                full_access,
                &resume_tokens,
            )
            .map_err(|e| ApiError::bad_request(e.to_string()))?,
        );
        if let Some(inject) = mail_inject.as_ref() {
            apply_panel_mail_inject(&mut argv, &mut env_map, inject);
            if let Err(err) = materialize_panel_mail_files(&cwd_path, &inject.files) {
                eprintln!("[agent-panel] 邮局注入文件落盘失败（面板启动继续）: {err:#}");
            }
        }
        let script_path = write_launch_script(&instance_dir, &cwd_path, &env_map, &argv)?;
        Ok((env_map, script_path))
    }
    .await;

    let (env_map, script_path) = match write_outcome {
        Ok(out) => out,
        Err(err) => {
            return Err(handle_step3_snapshot_write_failure(
                &instance_dir,
                &backup,
                &err.message,
            ));
        }
    };
    let agy_home_value = agy_home_label_value(agent, &host_default_target, &env_map);

    // ---- 第 4 步：启新 → 成功后更新 DB 绑定与标签 → 删除临时备份 ----
    if can_reuse_shell {
        let cmd = format!(" bash {}", shell_quote(&script_path.display().to_string()));
        if let Err(err) = state
            .herdr
            .send_text(&target, &wrap_shell_reset_command(&cmd))
            .await
        {
            return Err(rollback_snapshot_after_launch_failure(
                &instance_dir,
                agent,
                &backup,
                &format!("发送重启启动命令失败（{err}）"),
            )
            .await);
        }
        if let Some(snippet) =
            probe_restarted_shell_for_immediate_exit(&state.herdr, &target).await
        {
            return Err(rollback_snapshot_after_launch_failure(
                &instance_dir,
                agent,
                &backup,
                &format!("重启会话后进程立即退出回退到 Shell：{snippet}"),
            )
            .await);
        }

        let mut panel_labels = BTreeMap::new();
        panel_labels.insert("agent_panel.managed".to_string(), "true".to_string());
        panel_labels.insert("agent_panel.agent".to_string(), agent.as_str().to_string());
        panel_labels.insert("agent_panel.profile_id".to_string(), row.summary.id.clone());
        panel_labels.insert(
            "agent_panel.profile_name".to_string(),
            row.summary.name.clone(),
        );
        panel_labels.insert("agent_panel.session_id".to_string(), session_id.clone());
        panel_labels.insert(
            "agent_panel.instance_dir".to_string(),
            if is_host_default {
                String::new()
            } else {
                instance_dir.display().to_string()
            },
        );
        sync_antigravity_preserved_home_label(agent, agy_home_value.as_deref(), &mut panel_labels);
        let label_res = state.herdr.set_labels(&target, panel_labels).await;

        let record_name = term
            .name
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| term.address.clone());
        let created_at = Utc::now().to_rfc3339();
        let record = StoredInstanceRecord {
            name: record_name,
            herdr_address: Some(term.address.clone()),
            agent,
            profile_id: row.summary.id.clone(),
            profile_name: row.summary.name.clone(),
            cwd: cwd_path.display().to_string(),
            profile_dir: if is_host_default {
                String::new()
            } else {
                instance_dir.display().to_string()
            },
            extra_args: Vec::new(),
            created_at,
        };
        let db_res = state.db.upsert_instance(&record);
        // I-310：启新成功且绑定落库后才回写两列——有显式 override 保留原值
        // （连续重启不丢），无 override（换号/目标已换）清空两列。第 3/4 步
        // 失败回滚路径在此之前返回，两列绝不被改动。
        let launch_res = if db_res.is_ok() {
            match &launch_override {
                Some((launch_model, launch_effort)) => state.db.set_instance_launch_override(
                    &record.name,
                    launch_model.as_deref(),
                    launch_effort.as_deref(),
                ),
                None => state.db.set_instance_launch_override(&record.name, None, None),
            }
        } else {
            Ok(true)
        };
        cleanup_snapshot_backup(&backup);

        // 启动成功后写标签或数据库失败：会话已使用新配置运行，绝不还原旧快照，返回明确错误，再次重启可自愈。
        if let Err(err) = db_res {
            return Err(ApiError::internal(format!(
                "会话已使用新配置启动，但更新数据库绑定失败（未还原旧快照，再次重启可自愈）：{err}"
            )));
        }
        if let Err(err) = launch_res {
            return Err(ApiError::internal(format!(
                "会话已使用新配置启动，但回写新建时临时模型/等级失败（未还原旧快照，再次重启可自愈）：{err}"
            )));
        }
        let updated_term = match label_res {
            Ok(t) => t,
            Err(err) => {
                let err_str = err.to_string();
                if err_str.contains("failed to parse terminal.label response") {
                    state.herdr.get_terminal(&target).await.unwrap_or(term)
                } else {
                    return Err(ApiError::internal(format!(
                        "会话已使用新配置启动，但更新终端标签失败（未还原旧快照，再次重启可自愈）：{err_str}"
                    )));
                }
            }
        };
        let mut view = build_instance_view(&updated_term, Some(&record), Some(&state.db));
        view.agent = Some(agent);
        view.profile_id = Some(record.profile_id.clone());
        view.profile_name = resolve_live_profile_name(
            Some(&state.db),
            Some(&record.profile_id),
            Some(record.profile_name.clone()),
        );
        view.profile_dir = Some(record.profile_dir.clone());
        view.managed_by_panel = true;
        view.session_id = Some(session_id);
        view.reused_shell = Some(true);
        return Ok(view);
    }

    let mut labels = base_labels;
    labels.insert("agent_panel.managed".to_string(), "true".to_string());
    labels.insert("agent_panel.agent".to_string(), agent.as_str().to_string());
    labels.insert("agent_panel.profile_id".to_string(), row.summary.id.clone());
    labels.insert(
        "agent_panel.profile_name".to_string(),
        row.summary.name.clone(),
    );
    labels.insert("agent_panel.session_id".to_string(), session_id.clone());
    labels.insert(
        "agent_panel.instance_dir".to_string(),
        if is_host_default {
            String::new()
        } else {
            instance_dir.display().to_string()
        },
    );
    sync_antigravity_preserved_home_label(agent, agy_home_value.as_deref(), &mut labels);

    let run_argv = build_shell_wrapper_argv(&script_path);
    let new_term = match state
        .herdr
        .run_terminal(RunTerminalParams {
            argv: run_argv,
            cwd: cwd_path.display().to_string(),
            name: Some(instance_name.clone()),
            env: env_to_btree(env_map),
            labels,
            outlive_parent: true,
            no_parent: true,
            no_notify: true,
        })
        .await
    {
        Ok(t) => t,
        Err(err) => {
            return Err(rollback_snapshot_after_launch_failure(
                &instance_dir,
                agent,
                &backup,
                &format!("重建终端启动失败（{err}）"),
            )
            .await);
        }
    };
    if let Some(snippet) =
        probe_restarted_shell_for_immediate_exit(&state.herdr, &new_term.address).await
    {
        let _ = state.herdr.kill(&new_term.address).await;
        let _ = state.herdr.rm(&new_term.address).await;
        return Err(rollback_snapshot_after_launch_failure(
            &instance_dir,
            agent,
            &backup,
            &format!("重建终端后进程立即退出回退到 Shell：{snippet}"),
        )
        .await);
    }

    // 清理旧 DB 绑定（同名记录由下方 upsert 原地覆盖，不在此删）。
    for key in [&target, term.name.as_deref().unwrap_or(""), term.address.as_str()] {
        if !key.is_empty() && key != instance_name.as_str() {
            let _ = state.db.delete_instance(key);
        }
    }
    let created_at = Utc::now().to_rfc3339();
    let record = StoredInstanceRecord {
        name: instance_name,
        herdr_address: Some(new_term.address.clone()),
        agent,
        profile_id: row.summary.id.clone(),
        profile_name: row.summary.name.clone(),
        cwd: cwd_path.display().to_string(),
        profile_dir: if is_host_default {
            String::new()
        } else {
            instance_dir.display().to_string()
        },
        extra_args: Vec::new(),
        created_at,
    };
    let db_res = state.db.upsert_instance(&record);
    // I-310：同复用壳路径——启新成功且绑定落库后才回写/清空两列，
    // 回滚路径（上方各 return）绝不触碰两列。
    let launch_res = if db_res.is_ok() {
        match &launch_override {
            Some((launch_model, launch_effort)) => state.db.set_instance_launch_override(
                &record.name,
                launch_model.as_deref(),
                launch_effort.as_deref(),
            ),
            None => state.db.set_instance_launch_override(&record.name, None, None),
        }
    } else {
        Ok(true)
    };
    cleanup_snapshot_backup(&backup);
    if let Err(err) = db_res {
        return Err(ApiError::internal(format!(
            "会话已使用新配置启动，但更新数据库绑定失败（未还原旧快照，再次重启可自愈）：{err}"
        )));
    }
    if let Err(err) = launch_res {
        return Err(ApiError::internal(format!(
            "会话已使用新配置启动，但回写新建时临时模型/等级失败（未还原旧快照，再次重启可自愈）：{err}"
        )));
    }

    let mut view = build_instance_view(&new_term, Some(&record), Some(&state.db));
    view.agent = Some(agent);
    view.profile_id = Some(record.profile_id.clone());
    view.profile_name = resolve_live_profile_name(
            Some(&state.db),
            Some(&record.profile_id),
            Some(record.profile_name.clone()),
        );
    view.profile_dir = Some(record.profile_dir.clone());
    view.managed_by_panel = true;
    view.session_id = Some(session_id);
    view.reused_shell = Some(false);
    Ok(view)
}

/// 阶段 137 S2：判定实例快照目录是否呈 API Key 形态（原绑定卡已删时区分
/// API 会话与 OAuth 会话：API 会话重启绝不退回原生，OAuth 会话保持原行为）。
pub(super) fn snapshot_dir_looks_like_api_key(agent: AgentKind, dir: &FsPath) -> bool {
    let script_path = dir.join("run-session.sh");
    if let Ok(script) = std::fs::read_to_string(&script_path) {
        for key in ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN", "OPENAI_API_KEY"] {
            if script
                .lines()
                .any(|line| line.starts_with(&format!("export {key}='")) && !line.ends_with("=''"))
            {
                return true;
            }
        }
    }
    match agent {
        AgentKind::Claude => std::fs::read_to_string(dir.join("settings.json"))
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .is_some_and(|val| {
                ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"].iter().any(|key| {
                    val.pointer(&format!("/env/{key}"))
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.trim().is_empty())
                })
            }),
        AgentKind::Codex => std::fs::read_to_string(dir.join("auth.json"))
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .is_some_and(|val| {
                ["OPENAI_API_KEY", "token"].iter().any(|key| {
                    val.get(key)
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.trim().is_empty())
                })
            }),
        _ => false,
    }
}
