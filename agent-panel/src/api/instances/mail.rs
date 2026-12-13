use super::*;


// ===== 092 S8：面板启动路径（panel）邮局通道注入 =====
//
// 唯一真源：`scripts/engines.mjs --mail-inject <engine> panel`。Rust 侧只负责
// 组装、合并与落盘，不硬编码任何通道参数（argv / env / files / stripFlags
// 全部来自脚本输出）。任何失败都只打警告并继续启动，绝不阻塞面板实例拉起。

pub(super) const PANEL_MAIL_INJECT_DISABLE_ENV: &str = "CODINGHUB_DISABLE_PANEL_MAIL_INJECT";
pub(super) const ENGINES_MJS_ENV: &str = "CODINGHUB_ENGINES_MJS";
pub(super) const PANEL_MAIL_INJECT_NODE_TIMEOUT_MS: u64 = 15_000;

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

pub(super) fn non_empty_env_path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key).and_then(|val| {
        let s = val.to_string_lossy();
        let trimmed = s.trim();
        (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
    })
}

/// 解析 `scripts/engines.mjs` 路径，查找顺序与 `engines.rs` / `codex-pane-launch.sh` 对齐：
/// 1. `CODINGHUB_ENGINES_MJS`
/// 2. 活动 `engines.json` 同目录 `engines.mjs`
/// 3. `CARGO_MANIFEST_DIR/../scripts/engines.mjs`（cargo test / cargo run）
/// 4. `current_exe()`（含 canonicalize）祖先目录 `scripts/engines.mjs` / `share/codinghub/scripts/engines.mjs`
/// 5. `<user_home>/.local/share/codinghub/scripts/engines.mjs`
pub(super) fn resolve_engines_mjs_path(config: &crate::config::AppConfig) -> Option<PathBuf> {
    if let Some(path) = non_empty_env_path(ENGINES_MJS_ENV) {
        if path.is_file() {
            return Some(path);
        }
    }

    if let Some(engines_json) =
        crate::engines::resolve_engines_json_path(&config.data_dir, &config.user_home)
    {
        if let Some(parent) = engines_json.parent() {
            let sibling = parent.join("engines.mjs");
            if sibling.is_file() {
                return Some(sibling);
            }
        }
    }

    if let Some(manifest_dir) = non_empty_env_path("CARGO_MANIFEST_DIR") {
        let cand = manifest_dir.join("../scripts/engines.mjs");
        if cand.is_file() {
            return Some(cand);
        }
    }

    if let Ok(exe) = std::env::current_exe() {
        let mut roots = vec![exe.clone()];
        if let Ok(canon) = std::fs::canonicalize(&exe) {
            if canon != exe {
                roots.push(canon);
            }
        }
        for root in roots {
            for anc in root.ancestors() {
                let direct = anc.join("scripts/engines.mjs");
                if direct.is_file() {
                    return Some(direct);
                }
                let shared = anc.join("share/codinghub/scripts/engines.mjs");
                if shared.is_file() {
                    return Some(shared);
                }
            }
        }
    }

    if !config.user_home.as_os_str().is_empty() {
        let cand = config
            .user_home
            .join(".local/share/codinghub/scripts/engines.mjs");
        if cand.is_file() {
            return Some(cand);
        }
    }

    None
}

pub(super) fn panel_mail_inject_disabled() -> bool {
    std::env::var(PANEL_MAIL_INJECT_DISABLE_ENV)
        .map(|v| {
            let t = v.trim();
            t == "1" || t.eq_ignore_ascii_case("true")
        })
        .unwrap_or(false)
}

/// 统一 node 子进程 JSON 调用：邮局注入与续接模型/档位解析共用同一套短超时、
/// 退出码与「最后一行非空 JSON」解析机制。stdout/stderr 在等待期间由两条
/// 专用线程并发排空（子进程写满管道不会死锁），超时显式 `kill()` + `wait()`
/// 回收，杜绝孤儿 node 进程。本函数本身是同步阻塞实现，异步调用方必须经
/// `tokio::task::spawn_blocking` 调用（见 `resolve_panel_mail_inject`）。
pub(super) fn run_node_json_command(script_path: &FsPath, args: &[OsString], label: &str) -> Result<Value> {
    run_node_json_command_with_timeout(script_path, args, label, PANEL_MAIL_INJECT_NODE_TIMEOUT_MS)
}

pub(super) fn run_node_json_command_with_timeout(
    script_path: &FsPath,
    args: &[OsString],
    label: &str,
    timeout_ms: u64,
) -> Result<Value> {
    use std::io::Read;
    let mut command = std::process::Command::new("node");
    command
        .arg(script_path)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = command.spawn().map_err(|err| {
        anyhow::anyhow!(
            "无法启动 node 执行{label}（{}）: {err}",
            script_path.display()
        )
    })?;

    let mut stdout_pipe = child.stdout.take();
    let stdout_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = stdout_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let mut stderr_pipe = child.stderr.take();
    let stderr_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = stderr_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_thread.join();
                    let _ = stderr_thread.join();
                    bail!(
                        "node {} {label} 超时（>{}ms）",
                        script_path.display(),
                        timeout_ms
                    );
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_thread.join();
                let _ = stderr_thread.join();
                return Err(err.into());
            }
        }
    };

    let stdout = stdout_thread.join().unwrap_or_default();
    let stderr = stderr_thread.join().unwrap_or_default();
    if !status.success() {
        bail!(
            "node {} {label} 退出码 {:?}: {}",
            script_path.display(),
            status.code(),
            String::from_utf8_lossy(&stderr).trim()
        );
    }
    let stdout_text = String::from_utf8_lossy(&stdout);
    let line = stdout_text
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("node {:?} 无输出", script_path.display()))?;
    Ok(serde_json::from_str(line.trim())?)
}

/// 显式可测入口：真跑 `node <engines.mjs> --mail-inject <engine> panel`，
/// 解析并返回组装结果（短超时；任何非 0 退出 / 非法 JSON / `ok != true` 均报错）。
pub(super) fn resolve_panel_mail_inject_from_script(
    script_path: &FsPath,
    engine_id: &str,
    seat_name: &str,
    cwd: &FsPath,
) -> Result<PanelMailInject> {
    let args: Vec<OsString> = vec![
        OsString::from("--mail-inject"),
        OsString::from(engine_id),
        OsString::from("panel"),
        OsString::from("--seat"),
        OsString::from(seat_name),
        OsString::from("--cwd"),
        cwd.as_os_str().to_os_string(),
    ];
    let value = run_node_json_command(
        script_path,
        &args,
        &format!("--mail-inject {engine_id} panel"),
    )?;
    if value.get("ok").and_then(Value::as_bool) != Some(true) {
        bail!("node {:?} --mail-inject 输出 ok != true", script_path.display());
    }
    let inject: PanelMailInject = serde_json::from_value(value)?;
    Ok(inject)
}

/// `cfg(test)` 下仅允许带此前缀的席位名触发真实脚本解析，供 restart 端到端
/// 单测验证实际拼出的重启命令；其余既有测试仍跳过外部 node 子进程，避免污染
/// launch/resume 的精确命令断言。生产态不启用该限制。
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
/// 邮局注入以注册表 id 为准，保证 `engines.mjs` 能命中对应 `[engine.mail]` 配置。
pub(super) fn panel_mail_inject_engine_id(config: &crate::config::AppConfig, agent: AgentKind) -> String {
    crate::engines::load_for_paths(&config.data_dir, &config.user_home)
        .ok()
        .and_then(|table| table.spec_for(agent).map(|spec| spec.id.clone()))
        .unwrap_or_else(|| agent.as_str().to_string())
}

/// 面板启动路径组装：生产态调用唯一真源脚本；`cfg(test)` 下默认跳过外部 node 子进程，
/// 避免污染既有 launch/resume 单元测试的精确命令断言（显式测试走
/// `resolve_panel_mail_inject_from_script` 或带测试前缀的席位名）。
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
    let script_path = resolve_engines_mjs_path(config)?;
    let engine_id = panel_mail_inject_engine_id(config, agent);
    let seat_name = seat_name.to_string();
    let cwd = cwd.to_path_buf();
    // B5-08: the node subprocess run (spawn + drain + timeout kill) is
    // blocking work — keep it off the tokio workers via spawn_blocking.
    let joined = tokio::task::spawn_blocking(move || {
        resolve_panel_mail_inject_from_script(&script_path, &engine_id, &seat_name, &cwd)
    })
    .await;
    match joined {
        Ok(Ok(inject)) => Some(inject),
        Ok(Err(err)) => {
            eprintln!("[agent-panel] 邮局通道注入组装失败，跳过（面板启动继续）: {err:#}");
            None
        }
        Err(err) => {
            eprintln!("[agent-panel] 邮局通道注入组装任务失败，跳过（面板启动继续）: {err:#}");
            None
        }
    }
}

// ===== R1-1：重启会话保留当前模型/档位（engines.mjs --resume-runtime） =====
//
// 唯一真源仍是 `node scripts/engines.mjs --resume-runtime <engine> ...`：Rust 侧
// 只负责采集旧进程的只读运行时上下文、解析脚本 JSON，并把 `extraArgs` 追加进
// 恢复命令。任何失败都只记录警告并返回空结果，重启按原样续接，绝不阻断。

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

/// `--screen-file` 临时快照（RAII 自动删除）。本文件所在 crate 的生产依赖里
/// 没有 `tempfile`（仅在 dev-dependencies），故在单文件范围内实现等价生命周期：
/// `create_new` 独占创建 + Unix 0600，Drop 时删除。
pub(super) struct ScreenSnapshotTempFile {
    pub(super) path: PathBuf,
}

impl ScreenSnapshotTempFile {
    pub(super) fn write(text: &str) -> std::io::Result<Self> {
        let path = std::env::temp_dir().join(format!(
            "agent-panel-resume-screen-{}-{}.txt",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&path)?;
        std::io::Write::write_all(&mut file, text.as_bytes())?;
        file.sync_all()?;
        Ok(Self { path })
    }

    pub(super) fn path(&self) -> &FsPath {
        &self.path
    }
}

impl Drop for ScreenSnapshotTempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// 显式可测入口：真跑 `node <engines.mjs> --resume-runtime <engine> ...`，
/// 解析并返回脚本给出的续接模型/档位；脚本超时、退出非 0 或 JSON 非法时报错，
/// 由 `resolve_panel_resume_runtime` 统一降级为空结果。
pub(super) fn resolve_panel_resume_runtime_from_script(
    script_path: &FsPath,
    engine_id: &str,
    session_id: &str,
    cwd: &FsPath,
    probe: &PanelResumeRuntimeProbe,
) -> Result<PanelResumeRuntime> {
    let mut args: Vec<OsString> = vec![
        OsString::from("--resume-runtime"),
        OsString::from(engine_id),
        OsString::from("--session-id"),
        OsString::from(session_id),
        OsString::from("--cwd"),
        cwd.as_os_str().to_os_string(),
    ];
    if let Some(pid) = probe.fg_pid {
        args.push(OsString::from("--fg-pid"));
        args.push(OsString::from(pid.to_string()));
    }
    if let Some(pid) = probe.term_pid {
        args.push(OsString::from("--term-pid"));
        args.push(OsString::from(pid.to_string()));
    }
    if !probe.fg_argv.is_empty() {
        args.push(OsString::from("--fg-argv-json"));
        args.push(OsString::from(serde_json::to_string(&probe.fg_argv)?));
    }
    // 屏幕文本可能含换行/引号且很长：落临时文件传路径，函数返回时自动删除。
    let _screen_file = if let Some(text) = probe
        .screen_text
        .as_deref()
        .filter(|text| !text.trim().is_empty())
    {
        let file = ScreenSnapshotTempFile::write(text)
            .map_err(|err| anyhow::anyhow!("无法写入续接模型/档位屏幕快照临时文件: {err}"))?;
        args.push(OsString::from("--screen-file"));
        args.push(file.path().as_os_str().to_os_string());
        Some(file)
    } else {
        None
    };
    if let Some(dir) = probe
        .config_dir
        .as_deref()
        .filter(|path| !path.as_os_str().is_empty())
    {
        args.push(OsString::from("--config-dir"));
        args.push(dir.as_os_str().to_os_string());
    }
    if let Some(home) = probe
        .home
        .as_deref()
        .filter(|path| !path.as_os_str().is_empty())
    {
        args.push(OsString::from("--home"));
        args.push(home.as_os_str().to_os_string());
    }

    let value = run_node_json_command(
        script_path,
        &args,
        &format!("--resume-runtime {engine_id}"),
    )?;
    let mut runtime: PanelResumeRuntime = serde_json::from_value(value)?;
    if runtime.extra_args.is_empty()
        && !runtime
            .reason
            .as_deref()
            .map(str::trim)
            .is_some_and(|reason| !reason.is_empty())
    {
        runtime.reason = Some(if runtime.model.is_some() {
            "脚本已解析模型但未生成可追加的 CLI 参数".to_string()
        } else {
            "脚本未解析出当前模型/档位".to_string()
        });
    }
    Ok(runtime)
}

/// 生产态入口：复用与邮局注入相同的引擎脚本查找、引擎注册表 id 与 `cfg(test)`
/// 席位保护。任何失败均返回空 `extra_args` + 非空 `reason`，由重启路径按原样续接。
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
            "单元测试保护：未使用可触发真实 node 的席位前缀，跳过续接模型/档位解析",
        );
    }
    if panel_mail_inject_disabled() {
        return PanelResumeRuntime::empty(format!(
            "面板注入已通过 {PANEL_MAIL_INJECT_DISABLE_ENV} 禁用"
        ));
    }
    let Some(script_path) = resolve_engines_mjs_path(config) else {
        return PanelResumeRuntime::empty("未找到 scripts/engines.mjs，无法解析续接模型/档位");
    };
    let engine_id = panel_mail_inject_engine_id(config, agent);
    match resolve_panel_resume_runtime_from_script(
        &script_path,
        &engine_id,
        session_id,
        cwd,
        probe,
    ) {
        Ok(runtime) if runtime.ok => runtime,
        Ok(runtime) => {
            let reason = runtime
                .reason
                .unwrap_or_else(|| "脚本返回 ok != true".to_string());
            eprintln!(
                "[agent-panel] 续接模型/档位解析未命中，按原样续接（{engine_id}: {reason}）"
            );
            PanelResumeRuntime::empty(reason)
        }
        Err(err) => {
            eprintln!(
                "[agent-panel] 续接模型/档位解析失败，按原样续接（{engine_id}）: {err:#}"
            );
            PanelResumeRuntime::empty(format!("{err:#}"))
        }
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

/// 与 engines.mjs `mergeMailJsonValue` 语义对齐：对象递归合并、数组去重拼接、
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
) {
    let Some(inject) = resolve_panel_mail_inject(config, agent, seat_name, cwd).await else {
        return;
    };
    apply_panel_mail_inject(argv, env_map, &inject);
    if let Err(err) = materialize_panel_mail_files(cwd, &inject.files) {
        eprintln!("[agent-panel] 邮局注入文件落盘失败（面板启动继续）: {err:#}");
    }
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
