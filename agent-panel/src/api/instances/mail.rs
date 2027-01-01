use super::*;


// ===== 092 S8：面板启动路径（panel）邮局通道注入 =====
//
// 唯一真源：纯 Rust `codinghub_engines::resolve_panel_mail_inject`。Rust 侧只负责
// 组装、合并与落盘，不硬编码任何通道参数（argv / env / files / stripFlags
// 全部来自库输出）。任何失败都只打警告并继续启动，绝不阻塞面板实例拉起。

pub(super) const PANEL_MAIL_INJECT_DISABLE_ENV: &str = "CODINGHUB_DISABLE_PANEL_MAIL_INJECT";

#[derive(Debug, Clone, Deserialize, Default)]
pub(super) struct PanelMailInjectFile {
    pub(super) path: String,
    pub(super) content: String,
    #[serde(default)]
    pub(super) mode: Option<u32>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub(super) struct PanelMailInject {
    #[serde(default)]
    pub(super) argv: Vec<String>,
    #[serde(default)]
    pub(super) env: BTreeMap<String, String>,
    #[serde(default)]
    pub(super) files: Vec<PanelMailInjectFile>,
    // S8a CLI 输出键名为驼峰 `stripFlags`。
    #[serde(rename = "stripFlags", default)]
    pub(super) strip_flags: Vec<String>,
    // I-224：仅重启续接消费的引擎 argv（如 agy 的 `-i` 自动布防提示词）。
    // 旧脚本或其它引擎不返回该字段时零破坏回退空数组。
    #[serde(rename = "restartArgv", default)]
    pub(crate) restart_argv: Vec<String>,
}

pub(super) fn panel_mail_inject_disabled() -> bool {
    std::env::var(PANEL_MAIL_INJECT_DISABLE_ENV)
        .map(|v| {
            let t = v.trim();
            t == "1" || t.eq_ignore_ascii_case("true")
        })
        .unwrap_or(false)
}

/// `cfg(test)` 下仅允许带此前缀的席位名触发真实邮局注入解析，供 restart 端到端
/// 单测验证实际拼出的重启命令；其余既有测试跳过注入，避免污染 launch/resume
/// 的精确命令断言。生产态不启用该限制。
#[cfg(test)]
pub(super) const PANEL_MAIL_INJECT_TEST_SEAT_PREFIX: &str = "panel-mail-inject-restart-";

pub(super) fn panel_mail_inject_enabled_for_seat(seat_name: &str) -> bool {
    #[cfg(test)]
    {
        seat_name.starts_with(PANEL_MAIL_INJECT_TEST_SEAT_PREFIX)
    }
    #[cfg(not(test))]
    {
        let _ = seat_name;
        true
    }
}

/// `AgentKind::as_str()` 与引擎注册表 id 并非总是一致（如 Antigravity ↔ `agy`）。
/// 邮局注入以注册表 id 为准，保证 `codinghub-engines` 能命中对应 `[engine.mail]` 配置。
pub(super) fn panel_mail_inject_engine_id(config: &crate::config::AppConfig, agent: AgentKind) -> String {
    crate::engines::load_for_paths(&config.data_dir, &config.user_home)
        .ok()
        .and_then(|table| table.spec_for(agent).map(|spec| spec.id.clone()))
        .unwrap_or_else(|| agent.as_str().to_string())
}

impl From<codinghub_engines::MailInjectPlan> for PanelMailInject {
    fn from(plan: codinghub_engines::MailInjectPlan) -> Self {
        Self {
            argv: plan.argv,
            env: plan.env,
            files: plan
                .files
                .into_iter()
                .map(|f| PanelMailInjectFile {
                    path: f.path,
                    content: f.content,
                    mode: Some(f.mode),
                })
                .collect(),
            strip_flags: plan.strip_flags,
            restart_argv: plan.restart_argv,
        }
    }
}

/// 面板启动路径组装：Stage 184 起直调纯 Rust 共用库 `codinghub-engines`，零 Node 子进程。
/// `cfg(test)` 下仍仅对带 `PANEL_MAIL_INJECT_TEST_SEAT_PREFIX` 前缀的席位启用，
/// 避免污染既有 launch/resume 单元测试的精确命令断言。
pub(super) async fn resolve_panel_mail_inject(
    config: &crate::config::AppConfig,
    agent: AgentKind,
    seat_name: &str,
    cwd: &FsPath,
) -> Option<PanelMailInject> {
    if !panel_mail_inject_enabled_for_seat(seat_name) {
        return None;
    }
    if panel_mail_inject_disabled() {
        return None;
    }
    let engine_id = panel_mail_inject_engine_id(config, agent);
    match codinghub_engines::resolve_panel_mail_inject(
        &engine_id,
        seat_name,
        cwd,
        &config.data_dir,
        &config.user_home,
    ) {
        Ok(plan) => Some(PanelMailInject::from(plan)),
        Err(err) => {
            eprintln!("[agent-panel] 邮局通道注入组装失败，跳过（面板启动继续）: {err:#}");
            None
        }
    }
}

// ===== R1-1：重启会话保留当前模型/档位（codinghub-engines） =====
//
// 唯一真源：纯 Rust `codinghub_engines::resolve_panel_resume_runtime`。Rust 侧
// 采集旧进程的只读运行时上下文，并把 `extra_args` 追加进恢复命令。任何失败都只
// 记录警告并返回空结果，重启按原样续接，绝不阻断。

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(super) struct PanelResumeRuntime {
    #[serde(default)]
    pub(super) ok: bool,
    // 模型/档位仅用于诊断与测试断言；实际命令只消费 extra_args。
    #[allow(dead_code)]
    #[serde(default)]
    pub(super) model: Option<String>,
    #[allow(dead_code)]
    #[serde(default)]
    pub(super) effort: Option<String>,
    #[serde(default)]
    pub(super) extra_args: Vec<String>,
    // C220：omp 的 --model 会回写用户 config.yml 默认模型，脚本据此要求 Rust 侧快照防写回。
    #[serde(default)]
    pub(super) preserve_config_yml: bool,
    #[serde(default)]
    pub(super) omp_config_path: Option<String>,
    #[serde(default)]
    pub(super) reason: Option<String>,
}

impl PanelResumeRuntime {
    pub(super) fn empty(reason: impl Into<String>) -> Self {
        Self {
            reason: Some(reason.into()),
            ..Self::default()
        }
    }
}

/// `--resume-runtime` 的只读采集上下文。字段全部为拥有型，便于安全移入
/// `spawn_blocking`，不阻塞 tokio 关键链路。
#[derive(Debug, Clone, Default)]
pub(super) struct PanelResumeRuntimeProbe {
    pub(super) fg_pid: Option<u32>,
    pub(super) term_pid: Option<u32>,
    pub(super) fg_argv: Vec<String>,
    pub(super) screen_text: Option<String>,
    pub(super) config_dir: Option<PathBuf>,
    pub(super) home: Option<PathBuf>,
}

/// 生产态入口：Stage 185 起直调纯 Rust 共用库 `codinghub_engines::resolve_panel_resume_runtime`，
/// 零 Node 子进程。任何失败均返回空 `extra_args` + 非空 `reason`，由重启路径按原样续接。
pub(super) fn resolve_panel_resume_runtime(
    config: &crate::config::AppConfig,
    agent: AgentKind,
    seat_name: &str,
    session_id: &str,
    cwd: &FsPath,
    probe: &PanelResumeRuntimeProbe,
) -> PanelResumeRuntime {
    if !panel_mail_inject_enabled_for_seat(seat_name) {
        return PanelResumeRuntime::empty(
            "单元测试保护：未使用可触发真实解析的席位前缀，跳过续接模型/档位解析",
        );
    }
    if panel_mail_inject_disabled() {
        return PanelResumeRuntime::empty(format!(
            "面板注入已通过 {PANEL_MAIL_INJECT_DISABLE_ENV} 禁用"
        ));
    }
    let engine_id = panel_mail_inject_engine_id(config, agent);
    let engine_probe = codinghub_engines::ResumeRuntimeProbe {
        fg_pid: probe.fg_pid,
        term_pid: probe.term_pid,
        fg_argv: probe.fg_argv.clone(),
        fg_argv_text: None,
        screen_text: probe.screen_text.clone(),
        config_dir: probe.config_dir.clone(),
        home: probe.home.clone(),
        proc_root: None,
        env: None,
        session_id: Some(session_id.to_string()),
        cwd: Some(cwd.to_path_buf()),
        jsonl_path: None,
        explicit_model: None,
        explicit_effort: None,
        opencode_db_path: None,
        read_settings: true,
        engines_json_override: None,
        data_dir: Some(config.data_dir.clone()),
    };
    let result = codinghub_engines::resolve_panel_resume_runtime(
        &engine_id,
        session_id,
        cwd,
        &engine_probe,
    );
    if result.ok {
        PanelResumeRuntime {
            ok: true,
            model: result.model,
            effort: result.effort,
            extra_args: result.extra_args,
            preserve_config_yml: result.preserve_config_yml,
            omp_config_path: result.omp_config_path,
            reason: result.reason,
        }
    } else {
        let reason = result
            .reason
            .unwrap_or_else(|| "codinghub-engines 返回 ok != true".to_string());
        eprintln!(
            "[agent-panel] 续接模型/档位解析未命中，按原样续接（{engine_id}: {reason}）"
        );
        PanelResumeRuntime::empty(reason)
    }
}

/// C220：omp 启动时 `--model` 会回写用户 `config.yml` 默认模型。RAII 守卫在
/// 启动前快照原字节与 Unix 权限，探活完成后原子还原；`Drop` 兜底且幂等。
pub(super) struct OmpConfigGuard {
    pub(super) path: PathBuf,
    pub(super) existed: bool,
    pub(super) original: Vec<u8>,
    pub(super) mode: Option<u32>,
    pub(super) restored: bool,
}

pub(super) fn file_mode(path: &FsPath) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .ok()
            .map(|meta| meta.permissions().mode() & 0o777)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

impl OmpConfigGuard {
    /// 仅在 `preserve_config_yml == true` 且给出非空路径时启用。原文件读取失败
    /// （非 NotFound）时放弃守卫，避免把不可读文件误判为「原本不存在」而删除。
    pub(super) fn new(preserve_config_yml: bool, omp_config_path: Option<&str>) -> Option<Self> {
        if !preserve_config_yml {
            return None;
        }
        let raw_path = omp_config_path?.trim();
        if raw_path.is_empty() {
            return None;
        }
        let path = PathBuf::from(raw_path);
        match std::fs::read(&path) {
            Ok(original) => {
                let mode = file_mode(&path);
                Some(Self {
                    path,
                    existed: true,
                    original,
                    mode,
                    restored: false,
                })
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Some(Self {
                path,
                existed: false,
                original: Vec::new(),
                mode: None,
                restored: false,
            }),
            Err(err) => {
                eprintln!(
                    "[agent-panel] omp config.yml 快照失败，跳过防写回保护（{}）: {err}",
                    path.display()
                );
                None
            }
        }
    }

    /// 原子写回原字节与权限；原文件不存在而启动期间被新建时删除。幂等。
    pub(super) fn restore(&mut self) {
        if self.restored {
            return;
        }
        self.restored = true;
        if !self.existed {
            if self.path.exists() {
                match std::fs::remove_file(&self.path) {
                    Ok(()) => eprintln!(
                        "[agent-panel] omp config.yml 启动期间被新建，已删除: {}",
                        self.path.display()
                    ),
                    Err(err) => eprintln!(
                        "[agent-panel] omp config.yml 清理新建文件失败（{}）: {err}",
                        self.path.display()
                    ),
                }
            }
            return;
        }

        let current = std::fs::read(&self.path).ok();
        if current.as_deref() != Some(self.original.as_slice()) {
            if let Err(err) =
                crate::backup::atomic_write_file(&self.path, &self.original, false)
            {
                eprintln!(
                    "[agent-panel] omp config.yml 原子还原失败（{}）: {err:#}",
                    self.path.display()
                );
                return;
            }
            eprintln!(
                "[agent-panel] omp config.yml 已还原（{}）",
                self.path.display()
            );
        }
        #[cfg(unix)]
        if let Some(mode) = self.mode {
            use std::os::unix::fs::PermissionsExt;
            let current_mode = std::fs::metadata(&self.path)
                .ok()
                .map(|meta| meta.permissions().mode() & 0o777);
            if current_mode != Some(mode) {
                if let Err(err) = std::fs::set_permissions(
                    &self.path,
                    std::fs::Permissions::from_mode(mode),
                ) {
                    eprintln!(
                        "[agent-panel] omp config.yml 权限还原失败（{}）: {err}",
                        self.path.display()
                    );
                }
            }
        }
    }
}

impl Drop for OmpConfigGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

pub(super) fn panel_mail_flag_matches(token: &str, flag: &str) -> bool {
    token == flag
        || token
            .strip_prefix(flag)
            .is_some_and(|rest| rest.starts_with('='))
}

pub(super) fn strip_panel_mail_flags(tokens: &mut Vec<String>, flags: &[String]) {
    if flags.is_empty() {
        return;
    }
    tokens.retain(|token| !flags.iter().any(|flag| panel_mail_flag_matches(token, flag)));
}

pub(super) fn strip_panel_mail_remote_args(tokens: Vec<String>) -> Vec<String> {
    let mut out = Vec::with_capacity(tokens.len());
    let mut i = 0;
    while i < tokens.len() {
        let token = &tokens[i];
        if token == "--remote" {
            i += 2; // 连同端点值一并丢弃
            continue;
        }
        if token.starts_with("--remote=") {
            i += 1;
            continue;
        }
        out.push(token.clone());
        i += 1;
    }
    out
}

/// 扫描 argv：剥离 JSON 对象形态的 `--settings <json>` / `--settings=<json>`，
/// 返回其余 token、深度合并后的 settings 与首个 settings 在其余 token 中的插入位置。
/// 非 JSON settings 原样保留在其余 token 中（绝不静默丢弃）。
pub(super) fn scan_panel_mail_argv(argv: &[String]) -> (Vec<String>, Option<Value>, Option<usize>) {
    let mut rest = Vec::with_capacity(argv.len());
    let mut merged: Option<Value> = None;
    let mut settings_slot: Option<usize> = None;
    let mut i = 0;
    while i < argv.len() {
        if argv[i] == "--settings" && i + 1 < argv.len() {
            match serde_json::from_str::<Value>(&argv[i + 1]) {
                Ok(value) if value.is_object() => {
                    merged = Some(match merged.take() {
                        Some(prev) => merge_panel_mail_json_value(&prev, &value),
                        None => value,
                    });
                    settings_slot.get_or_insert(rest.len());
                }
                _ => {
                    rest.push(argv[i].clone());
                    rest.push(argv[i + 1].clone());
                }
            }
            i += 2;
            continue;
        }
        if let Some(raw) = argv[i].strip_prefix("--settings=") {
            match serde_json::from_str::<Value>(raw) {
                Ok(value) if value.is_object() => {
                    merged = Some(match merged.take() {
                        Some(prev) => merge_panel_mail_json_value(&prev, &value),
                        None => value,
                    });
                    settings_slot.get_or_insert(rest.len());
                }
                _ => rest.push(argv[i].clone()),
            }
            i += 1;
            continue;
        }
        rest.push(argv[i].clone());
        i += 1;
    }
    (rest, merged, settings_slot)
}

/// 与 codinghub-engines `merge_json_value` 语义对齐：对象递归合并、数组去重拼接、
/// 标量以后者覆盖（缺省保留前者）。
pub(super) fn merge_panel_mail_json_value(base: &Value, overlay: &Value) -> Value {
    match (base, overlay) {
        (Value::Object(base_map), Value::Object(overlay_map)) => {
            let mut out = base_map.clone();
            for (key, value) in overlay_map {
                let merged = match out.get(key) {
                    Some(existing) => merge_panel_mail_json_value(existing, value),
                    None => value.clone(),
                };
                out.insert(key.clone(), merged);
            }
            Value::Object(out)
        }
        (Value::Array(base_items), Value::Array(overlay_items)) => {
            let mut out = base_items.clone();
            for item in overlay_items {
                if !out.contains(item) {
                    out.push(item.clone());
                }
            }
            Value::Array(out)
        }
        _ => overlay.clone(),
    }
}

pub(super) fn merge_panel_mail_env(env_map: &mut HashMap<String, String>, inject: &PanelMailInject) {
    for (key, value) in &inject.env {
        if !is_valid_env_key(key) {
            continue;
        }
        // 调用方已显式注入的同名隔离变量（HOME / CLAUDE_CONFIG_DIR / CODEX_HOME …）绝不覆盖。
        env_map
            .entry(key.clone())
            .or_insert_with(|| value.clone());
    }
}

pub(super) fn apply_panel_mail_argv(argv: &mut Vec<String>, inject: &PanelMailInject) {
    let has_remote_or_pane = argv
        .iter()
        .any(|token| token == "--remote" || token.starts_with("--remote="))
        || is_codex_pane_launcher_argv(argv);

    let (mut base_tokens, base_settings, base_settings_slot) = scan_panel_mail_argv(argv);
    let (mut inject_tokens, inject_settings, _) = scan_panel_mail_argv(&inject.argv);

    strip_panel_mail_flags(&mut base_tokens, &inject.strip_flags);
    strip_panel_mail_flags(&mut inject_tokens, &inject.strip_flags);
    if has_remote_or_pane {
        inject_tokens = strip_panel_mail_remote_args(inject_tokens);
    }

    let merged_settings = match (base_settings, inject_settings) {
        (Some(base), Some(overlay)) => Some(merge_panel_mail_json_value(&base, &overlay)),
        (Some(base), None) => Some(base),
        (None, Some(overlay)) => Some(overlay),
        (None, None) => None,
    };

    let mut merged = base_tokens;
    if let Some(settings) = merged_settings {
        let slot = base_settings_slot
            .unwrap_or(merged.len())
            .min(merged.len());
        merged.insert(slot, settings.to_string());
        merged.insert(slot, "--settings".to_string());
    }
    merged.extend(inject_tokens);
    *argv = merged;
}

/// 纯函数：把通道注入合入 argv / env_map。先剥禁旗标，再深度合并 `--settings`，
/// 避免 pane 包装（codex-pane-launch.sh）重复 `--remote`，其余参数保序追加；
/// env 只补缺失键，绝不覆盖调用方已显式注入的隔离变量。
pub(super) fn apply_panel_mail_inject(
    argv: &mut Vec<String>,
    env_map: &mut HashMap<String, String>,
    inject: &PanelMailInject,
) {
    apply_panel_mail_argv(argv, inject);
    merge_panel_mail_env(env_map, inject);
}

/// `Vec<(String, String)>` 薄包装（宿主默认启动命令的 env 前缀）：保留既有条目顺序与值，
/// 仅按 BTreeMap 字典序追加缺失键。
pub(super) fn apply_panel_mail_inject_with_env_list(
    argv: &mut Vec<String>,
    env_list: &mut Vec<(String, String)>,
    inject: &PanelMailInject,
) {
    apply_panel_mail_argv(argv, inject);
    let existing: std::collections::HashSet<String> =
        env_list.iter().map(|(key, _)| key.clone()).collect();
    let mut additions: BTreeMap<String, String> = BTreeMap::new();
    for (key, value) in &inject.env {
        if !is_valid_env_key(key) || existing.contains(key) || additions.contains_key(key) {
            continue;
        }
        additions.insert(key.clone(), value.clone());
    }
    env_list.extend(additions);
}

/// 把注入 files 原子落盘到 `cwd` 子树：严格拒绝绝对路径与 `..`（防路径穿越），
/// 自动创建父目录并设置 POSIX 权限（`mode` 缺省 0644）。
pub(super) fn materialize_panel_mail_files(
    cwd: &FsPath,
    files: &[PanelMailInjectFile],
) -> Result<Vec<PathBuf>> {
    if files.is_empty() {
        return Ok(Vec::new());
    }
    let root = std::fs::canonicalize(cwd).map_err(|err| {
        anyhow::anyhow!("邮局注入文件根目录不可用 {}: {err}", cwd.display())
    })?;
    let mut written = Vec::with_capacity(files.len());
    for file in files {
        if file.path.trim().is_empty() {
            bail!("邮局注入文件 path 不能为空");
        }
        let rel_path = FsPath::new(&file.path);
        if rel_path.is_absolute() {
            bail!("邮局注入文件拒绝绝对路径: {}", file.path);
        }
        for component in rel_path.components() {
            match component {
                std::path::Component::Normal(_) | std::path::Component::CurDir => {}
                _ => bail!("邮局注入文件路径越界（禁止 .. / 绝对根）: {}", file.path),
            }
        }

        let target = root.join(rel_path);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
            let canonical_parent = std::fs::canonicalize(parent)?;
            if !canonical_parent.starts_with(&root) {
                bail!("邮局注入文件路径逃出工作目录: {}", file.path);
            }
        }

        let mode = file.mode.filter(|mode| *mode > 0).unwrap_or(0o644) & 0o777;
        crate::backup::atomic_write_file(&target, file.content.as_bytes(), true)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(mode))?;
        }
        written.push(target);
    }
    Ok(written)
}

pub(super) async fn apply_panel_mail_inject_to_launch(
    config: &crate::config::AppConfig,
    agent: AgentKind,
    seat_name: &str,
    cwd: &FsPath,
    argv: &mut Vec<String>,
    env_map: &mut HashMap<String, String>,
) -> Option<PanelMailInject> {
    let inject = resolve_panel_mail_inject(config, agent, seat_name, cwd).await?;
    apply_panel_mail_inject(argv, env_map, &inject);
    if let Err(err) = materialize_panel_mail_files(cwd, &inject.files) {
        eprintln!("[agent-panel] 邮局注入文件落盘失败（面板启动继续）: {err:#}");
    }
    Some(inject)
}

pub(super) async fn apply_panel_mail_inject_to_launch_env_list(
    config: &crate::config::AppConfig,
    agent: AgentKind,
    seat_name: &str,
    cwd: &FsPath,
    argv: &mut Vec<String>,
    env_list: &mut Vec<(String, String)>,
) {
    let Some(inject) = resolve_panel_mail_inject(config, agent, seat_name, cwd).await else {
        return;
    };
    apply_panel_mail_inject_with_env_list(argv, env_list, &inject);
    if let Err(err) = materialize_panel_mail_files(cwd, &inject.files) {
        eprintln!("[agent-panel] 邮局注入文件落盘失败（面板启动继续）: {err:#}");
    }
}

/// Unified post-ready settle duration (matches `codinghub-lifecycle/src/revive.rs` 4.5s)
/// so `agy`'s model catalog finishes loading before sending the watch-arming prompt.
pub(super) const AGY_POST_READY_SETTLE_MS: u64 = 4_500;

/// Extract the post-ready watch-arming prompt for `Antigravity` instead of
/// appending it to `agy`'s CLI argv (which rejects positional prompts since C1724).
pub(super) fn extract_agy_post_ready_prompt(
    agent: AgentKind,
    mail_inject: Option<&PanelMailInject>,
) -> Option<String> {
    if agent != AgentKind::Antigravity {
        return None;
    }
    mail_inject?
        .restart_argv
        .iter()
        .map(|s| s.trim())
        .find(|s| !s.is_empty() && !s.starts_with('-'))
        .map(str::to_string)
}

pub(super) fn has_agy_model_override(args: &[String]) -> bool {
    args.iter().any(|a| {
        let t = a.trim();
        matches!(t, "--model" | "-m") || t.starts_with("--model=") || t.starts_with("-m=")
            || ((t.starts_with('{') || t.starts_with("--settings=")) && t.contains("\"model\""))
    })
}

pub(super) fn agy_settings_args_from_model_effort_with_cache(
    model: Option<&str>,
    effort: Option<&str>,
    cached_models: Option<&[crate::models::RuntimeModelOption]>,
) -> Vec<String> {
    let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) else { return Vec::new(); };
    let lower = m.to_ascii_lowercase();
    let eff = effort.map(str::trim).filter(|s| !s.is_empty() && !matches!(s.to_ascii_lowercase().as_str(), "auto" | "default"));
    let from_cache = |k: &str| cached_models.and_then(|opts| opts.iter().find(|o| o.id.eq_ignore_ascii_case(k) || o.name.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(k))).and_then(|o| o.name.as_deref()).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()));
    let label = if lower.contains("orchestrator") {
        match lower.as_str() {
            "gemini-pro-orchestrator-neon" => "Orchestrator (Neon)".into(),
            "gemini-pro-orchestrator" => "Orchestrator (Carbon)".into(),
            "gemini-pro-orchestrator-argon" => "Orchestrator (Argon)".into(),
            _ => from_cache(m).unwrap_or_else(|| m.into()),
        }
    } else if let Some(hit) = eff.and_then(|e| from_cache(&format!("{m}-{}", e.to_ascii_lowercase()))).or_else(|| from_cache(m)).filter(|h| h.ends_with(')') || (eff.is_none() && !["-low", "-medium", "-high", "-xhigh", "-max"].iter().any(|s| lower.ends_with(s)))) {
        hit
    } else {
        let (raw_base, split_eff) = ["low", "medium", "high", "xhigh", "max"].iter().find_map(|s| lower.strip_suffix(&format!("-{s}")).map(|_| (&m[..m.len() - s.len() - 1], *s))).unwrap_or((m, ""));
        let base = match raw_base.to_ascii_lowercase().as_str() {
            "gemini-4-neon" => "Gemini Neon", "gemini-4-carbon" => "Gemini Carbon", "gemini-4-argon" => "Gemini Argon",
            "gemini-4-hydrogen" => "Gemini Hydrogen", "gemini-helium" => "Gemini Helium",
            "claude-opus-5-5" => "Claude Opus 5.5", "claude-sonnet-5-5" => "Claude Sonnet 5.5", _ => raw_base,
        };
        let e = eff.unwrap_or(split_eff);
        if !base.ends_with(')') && !e.is_empty() {
            let t = match e.to_ascii_lowercase().as_str() { "low" => "Low", "medium" => "Medium", "high" => "High", "xhigh" => "XHigh", "max" => "Max", _ => e };
            format!("{base} ({t})")
        } else { base.into() }
    };
    vec!["--settings".into(), serde_json::json!({ "model": label }).to_string()]
}

pub(super) fn split_agy_switch_override(
    agent: AgentKind,
    override_opt: Option<(Option<String>, Option<String>)>,
    extra_args: &mut Vec<String>,
    cached: Option<&[crate::models::RuntimeModelOption]>,
) -> (Option<(Option<String>, Option<String>)>, Option<(Option<String>, Option<String>)>) {
    if agent != AgentKind::Antigravity { return (None, override_opt); }
    if let Some((ref m, ref e)) = override_opt {
        extra_args.extend(agy_settings_args_from_model_effort_with_cache(m.as_deref(), e.as_deref(), cached));
    }
    (override_opt, None)
}

pub(super) fn resolve_agy_effective_model_effort(
    screen_text: Option<&str>, home: Option<&FsPath>, user_home: &FsPath, session_id: &str,
    rt_model: Option<&str>, rt_effort: Option<&str>, db_model: Option<&str>, db_effort: Option<&str>,
) -> (Option<String>, Option<String>) {
    let clean = |s: Option<&str>| s.map(str::trim).filter(|x| !x.is_empty()).map(str::to_string);
    let (rt_m, rt_e, db_m, db_e) = (clean(rt_model), clean(rt_effort), clean(db_model), clean(db_effort));
    let has_screen = screen_text.is_some_and(|t| codinghub_engines::extract_screen_model_effort("agy", t).model.is_some());
    let has_transcript = !session_id.trim().is_empty() && [home, Some(user_home)].into_iter().flatten().any(|h| {
        let p = h.join(".gemini/antigravity-cli/brain").join(session_id).join(".system_generated/logs/transcript.jsonl");
        std::fs::read_to_string(p).is_ok_and(|c| c.lines().any(|l| l.contains("\"PLANNER_RESPONSE\"") && l.contains("\"model\":")))
    });
    if (has_screen || has_transcript) && rt_m.is_some() {
        let base_key = |s: &str| {
            let b = s.split('(').next().unwrap_or(s).trim();
            let b = ["low", "medium", "high", "xhigh", "max"].iter().find_map(|x| b.strip_suffix(&format!("-{x}"))).unwrap_or(b);
            codinghub_engines::normalize_model_compare_key(b)
        };
        let eff = if rt_e.is_some() || rt_m.as_deref().is_some_and(|m| m.to_ascii_lowercase().contains("orchestrator")) {
            rt_e
        } else if let Some(ref dm) = db_m {
            if base_key(rt_m.as_deref().unwrap_or("")) == base_key(dm) {
                db_e.or_else(|| ["low", "medium", "high", "xhigh", "max"].iter().find(|x| dm.to_ascii_lowercase().ends_with(&format!("-{x}"))).map(|x| (*x).to_string()))
            } else { None }
        } else { None };
        return (rt_m, eff);
    }
    if db_m.is_some() { (db_m, db_e) } else { (rt_m, rt_e) }
}
