use super::profiles::{apply_runtime_settings_overlay_to_api_view, decrypt_row_payload};
use super::{ApiError, AppState};
use crate::herdr::{
    encode_frame, env_to_btree, read_frame, sanitize_instance_name, HerdrClient, HerdrError,
    HerdrTerminal, RunTerminalParams, KIND_CLOSE, KIND_CREDIT, KIND_DATA, KIND_FOCUS, KIND_RESIZE,
};
use crate::models::{
    AgentKind, AuthKind, DiscoveredSession, InstanceView, RestartInstanceRequest,
    ResumeSessionRequest, StoredInstanceRecord, SubcliPoolEntry, SwitchInstanceProfileRequest,
    SystemEnginesResponse,
};
use crate::providers::provider_for;
use anyhow::{bail, Result};
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Path, Query, State,
    },
    http::StatusCode,
    response::Response,
    Json,
};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path as FsPath, PathBuf};
use std::str::FromStr;
use tokio::io::AsyncWriteExt;

// D-015 / I-045：实例托管标记——启动时把实例目录注入进程环境，
// `env_bytes_match_profile_dir` 据此把换号后 HOME 指向账号目录的进程
// 仍可靠识别为该实例的托管进程。
pub(crate) const INSTANCE_DIR_MARKER_ENV: &str = "AGENT_PANEL_INSTANCE_DIR";

fn inject_instance_marker(env_map: &mut HashMap<String, String>, instance_dir: &FsPath) {
    env_map.insert(
        INSTANCE_DIR_MARKER_ENV.to_string(),
        instance_dir.display().to_string(),
    );
}

fn inject_pane_launch_env(
    config: &crate::config::AppConfig,
    agent: AgentKind,
    env_map: &mut HashMap<String, String>,
) {
    for (key, value) in crate::sessions::codex_pane_env_from_config(config, agent) {
        env_map.insert(key, value);
    }
}

/// Stage-094 (S4a): card tags decide the isolated-dir layout. A card carrying
/// exactly `test-full-copy` gets the materialized full-copy test layout; every
/// other card keeps the legacy shallow-symlink path byte-identical.
fn isolated_dir_options_for_profile(
    row: &crate::db::ProfileRow,
) -> crate::providers::IsolatedDirOptions {
    crate::providers::IsolatedDirOptions {
        full_copy: row
            .summary
            .tags
            .iter()
            .any(|t| t == crate::providers::TEST_FULL_COPY_TAG),
    }
}

// ===== 092 S8：面板启动路径（panel）邮局通道注入 =====
//
// 唯一真源：`scripts/engines.mjs --mail-inject <engine> panel`。Rust 侧只负责
// 组装、合并与落盘，不硬编码任何通道参数（argv / env / files / stripFlags
// 全部来自脚本输出）。任何失败都只打警告并继续启动，绝不阻塞面板实例拉起。

const PANEL_MAIL_INJECT_DISABLE_ENV: &str = "CODINGHUB_DISABLE_PANEL_MAIL_INJECT";
const ENGINES_MJS_ENV: &str = "CODINGHUB_ENGINES_MJS";
const PANEL_MAIL_INJECT_NODE_TIMEOUT_MS: u64 = 15_000;

#[derive(Debug, Clone, Deserialize, Default)]
struct PanelMailInjectFile {
    path: String,
    content: String,
    #[serde(default)]
    mode: Option<u32>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct PanelMailInject {
    #[serde(default)]
    argv: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    files: Vec<PanelMailInjectFile>,
    // S8a CLI 输出键名为驼峰 `stripFlags`。
    #[serde(rename = "stripFlags", default)]
    strip_flags: Vec<String>,
    // I-224：仅重启续接消费的引擎 argv（如 agy 的 `-i` 自动布防提示词）。
    // 旧脚本或其它引擎不返回该字段时零破坏回退空数组。
    #[serde(rename = "restartArgv", default)]
    pub(crate) restart_argv: Vec<String>,
}

fn non_empty_env_path(key: &str) -> Option<PathBuf> {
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
fn resolve_engines_mjs_path(config: &crate::config::AppConfig) -> Option<PathBuf> {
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

fn panel_mail_inject_disabled() -> bool {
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
fn run_node_json_command(script_path: &FsPath, args: &[OsString], label: &str) -> Result<Value> {
    run_node_json_command_with_timeout(script_path, args, label, PANEL_MAIL_INJECT_NODE_TIMEOUT_MS)
}

fn run_node_json_command_with_timeout(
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
fn resolve_panel_mail_inject_from_script(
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
const PANEL_MAIL_INJECT_TEST_SEAT_PREFIX: &str = "panel-mail-inject-restart-";

fn panel_mail_inject_enabled_for_seat(seat_name: &str) -> bool {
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
fn panel_mail_inject_engine_id(config: &crate::config::AppConfig, agent: AgentKind) -> String {
    crate::engines::load_for_paths(&config.data_dir, &config.user_home)
        .ok()
        .and_then(|table| table.spec_for(agent).map(|spec| spec.id.clone()))
        .unwrap_or_else(|| agent.as_str().to_string())
}

/// 面板启动路径组装：生产态调用唯一真源脚本；`cfg(test)` 下默认跳过外部 node 子进程，
/// 避免污染既有 launch/resume 单元测试的精确命令断言（显式测试走
/// `resolve_panel_mail_inject_from_script` 或带测试前缀的席位名）。
async fn resolve_panel_mail_inject(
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
struct PanelResumeRuntime {
    #[serde(default)]
    ok: bool,
    // 模型/档位仅用于诊断与测试断言；实际命令只消费 extra_args。
    #[allow(dead_code)]
    #[serde(default)]
    model: Option<String>,
    #[allow(dead_code)]
    #[serde(default)]
    effort: Option<String>,
    #[serde(default)]
    extra_args: Vec<String>,
    // C220：omp 的 --model 会回写用户 config.yml 默认模型，脚本据此要求 Rust 侧快照防写回。
    #[serde(default)]
    preserve_config_yml: bool,
    #[serde(default)]
    omp_config_path: Option<String>,
    #[serde(default)]
    reason: Option<String>,
}

impl PanelResumeRuntime {
    fn empty(reason: impl Into<String>) -> Self {
        Self {
            reason: Some(reason.into()),
            ..Self::default()
        }
    }
}

/// `--resume-runtime` 的只读采集上下文。字段全部为拥有型，便于安全移入
/// `spawn_blocking`，不阻塞 tokio 关键链路。
#[derive(Debug, Clone, Default)]
struct PanelResumeRuntimeProbe {
    fg_pid: Option<u32>,
    term_pid: Option<u32>,
    fg_argv: Vec<String>,
    screen_text: Option<String>,
    config_dir: Option<PathBuf>,
    home: Option<PathBuf>,
}

/// `--screen-file` 临时快照（RAII 自动删除）。本文件所在 crate 的生产依赖里
/// 没有 `tempfile`（仅在 dev-dependencies），故在单文件范围内实现等价生命周期：
/// `create_new` 独占创建 + Unix 0600，Drop 时删除。
struct ScreenSnapshotTempFile {
    path: PathBuf,
}

impl ScreenSnapshotTempFile {
    fn write(text: &str) -> std::io::Result<Self> {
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

    fn path(&self) -> &FsPath {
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
fn resolve_panel_resume_runtime_from_script(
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
fn resolve_panel_resume_runtime(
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
struct OmpConfigGuard {
    path: PathBuf,
    existed: bool,
    original: Vec<u8>,
    mode: Option<u32>,
    restored: bool,
}

fn file_mode(path: &FsPath) -> Option<u32> {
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
    fn new(preserve_config_yml: bool, omp_config_path: Option<&str>) -> Option<Self> {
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
    fn restore(&mut self) {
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

fn panel_mail_flag_matches(token: &str, flag: &str) -> bool {
    token == flag
        || token
            .strip_prefix(flag)
            .is_some_and(|rest| rest.starts_with('='))
}

fn strip_panel_mail_flags(tokens: &mut Vec<String>, flags: &[String]) {
    if flags.is_empty() {
        return;
    }
    tokens.retain(|token| !flags.iter().any(|flag| panel_mail_flag_matches(token, flag)));
}

fn strip_panel_mail_remote_args(tokens: Vec<String>) -> Vec<String> {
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
fn scan_panel_mail_argv(argv: &[String]) -> (Vec<String>, Option<Value>, Option<usize>) {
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
fn merge_panel_mail_json_value(base: &Value, overlay: &Value) -> Value {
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

fn merge_panel_mail_env(env_map: &mut HashMap<String, String>, inject: &PanelMailInject) {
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

fn apply_panel_mail_argv(argv: &mut Vec<String>, inject: &PanelMailInject) {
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
fn apply_panel_mail_inject(
    argv: &mut Vec<String>,
    env_map: &mut HashMap<String, String>,
    inject: &PanelMailInject,
) {
    apply_panel_mail_argv(argv, inject);
    merge_panel_mail_env(env_map, inject);
}

/// `Vec<(String, String)>` 薄包装（宿主默认启动命令的 env 前缀）：保留既有条目顺序与值，
/// 仅按 BTreeMap 字典序追加缺失键。
fn apply_panel_mail_inject_with_env_list(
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
fn materialize_panel_mail_files(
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

async fn apply_panel_mail_inject_to_launch(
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

async fn apply_panel_mail_inject_to_launch_env_list(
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AgyRestartHomeMode {
    Isolated,
    Host,
}

/// B5-06: the host `DBUS_SESSION_BUS_ADDRESS` value is the concrete
/// `unix:path=<XDG_RUNTIME_DIR>/bus`, injected only when the runtime dir is
/// non-empty. An explicit `XDG_RUNTIME_DIR` entry in `pane_env` wins (an
/// empty entry suppresses injection); otherwise the process environment is
/// consulted.
fn host_dbus_session_bus_value(pane_env: &[(String, String)]) -> Option<String> {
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
fn shell_double_quote(value: &str) -> String {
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
fn apply_antigravity_restart_home_env(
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

fn sync_antigravity_preserved_home_label(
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
fn build_restart_shell_command_for_preserved_home(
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
fn build_restart_shell_command(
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

fn build_restart_shell_command_with_agy_home(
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
fn agy_home_label_value(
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

fn profile_host_default_target(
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

fn build_host_default_runtime_cli_flags(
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

fn format_fast_exit_error(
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

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListInstancesQuery {
    pub only_managed: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListSessionsQuery {
    pub agent: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub struct ScreenQuery {
    pub lines: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub struct SendTextBody {
    pub text: String,
}

#[derive(Debug, Deserialize)]
pub struct SendKeysBody {
    pub keys: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteInstanceQuery {
    #[serde(alias = "cleanup_dir")]
    pub cleanup_dir: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteSessionTarget {
    pub agent: AgentKind,
    pub session_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteSessionsRequest {
    pub items: Vec<DeleteSessionTarget>,
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteSessionItemResult {
    pub agent: AgentKind,
    pub session_id: String,
    pub deleted: bool,
    pub removed_count: usize,
    pub skipped_running: bool,
    pub error: Option<String>,
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteSessionsResponse {
    pub deleted_count: usize,
    pub failed_count: usize,
    pub skipped_running_count: usize,
    pub results: Vec<DeleteSessionItemResult>,
}

#[derive(Debug, Deserialize)]
pub struct WsTerminalQuery {
    pub cols: Option<u16>,
    pub rows: Option<u16>,
}

pub async fn ws_terminal(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
    Path(target): Path<String>,
    Query(query): Query<WsTerminalQuery>,
) -> Response {
    let cols = query.cols.unwrap_or(100).clamp(20, 400);
    let rows = query.rows.unwrap_or(30).clamp(8, 150);
    ws.on_upgrade(move |socket| handle_ws_terminal(socket, state, target, cols, rows))
}

async fn handle_ws_terminal(
    mut socket: WebSocket,
    state: AppState,
    target: String,
    cols: u16,
    rows: u16,
) {
    let mut attach = match state.herdr.attach_framed(&target, cols, rows, 2000).await {
        Ok(stream) => stream,
        Err(e) => {
            let _ = socket
                .send(Message::Text(
                    json!({ "type": "error", "message": e.to_string() })
                        .to_string()
                        .into(),
                ))
                .await;
            let _ = socket.send(Message::Close(None)).await;
            return;
        }
    };

    // B5-05: snapshot the terminal labels for the WS lock gate. Client
    // KIND_DATA frames are dropped (never forwarded to the PTY) while the
    // terminal is rotating/rotating_blocked or PTY-locked; the snapshot is
    // refreshed at most once per second while the socket stays connected.
    let mut lock_labels: BTreeMap<String, String> = state
        .herdr
        .get_terminal(&target)
        .await
        .map(|t| t.labels)
        .unwrap_or_default();
    let mut lock_checked_at = std::time::Instant::now();

    let channel = attach.channel;
    if socket
        .send(Message::Text(
            json!({ "type": "connected", "channel": channel, "target": target })
                .to_string()
                .into(),
        ))
        .await
        .is_err()
    {
        let _ = attach
            .writer
            .write_all(&encode_frame(channel, KIND_CLOSE, &[]))
            .await;
        let _ = attach.writer.flush().await;
        return;
    }

    for (ch, kind, payload) in attach.early_frames {
        if ch != channel {
            continue;
        }
        match kind {
            KIND_DATA => {
                let len = payload.len() as u32;
                if socket.send(Message::Binary(payload.into())).await.is_err() {
                    let _ = attach
                        .writer
                        .write_all(&encode_frame(channel, KIND_CLOSE, &[]))
                        .await;
                    let _ = attach.writer.flush().await;
                    return;
                }
                if attach
                    .writer
                    .write_all(&encode_frame(channel, KIND_CREDIT, &len.to_le_bytes()))
                    .await
                    .is_err()
                    || attach.writer.flush().await.is_err()
                {
                    return;
                }
            }
            KIND_CLOSE => {
                let reason = parse_close_reason(&payload);
                let _ = socket
                    .send(Message::Text(
                        json!({ "type": "closed", "reason": reason })
                            .to_string()
                            .into(),
                    ))
                    .await;
                let _ = socket.send(Message::Close(None)).await;
                return;
            }
            _ => {}
        }
    }

    loop {
        tokio::select! {
            frame_res = read_frame(&mut attach.reader) => {
                match frame_res {
                    Ok(Some((ch, kind, payload))) if ch == channel => {
                        match kind {
                            KIND_DATA => {
                                let len = payload.len() as u32;
                                if socket.send(Message::Binary(payload.into())).await.is_err() {
                                    break;
                                }
                                if attach
                                    .writer
                                    .write_all(&encode_frame(channel, KIND_CREDIT, &len.to_le_bytes()))
                                    .await
                                    .is_err()
                                    || attach.writer.flush().await.is_err()
                                {
                                    break;
                                }
                            }
                            KIND_CLOSE => {
                                let reason = parse_close_reason(&payload);
                                let _ = socket
                                    .send(Message::Text(
                                        json!({ "type": "closed", "reason": reason })
                                            .to_string()
                                            .into(),
                                    ))
                                    .await;
                                break;
                            }
                            _ => {}
                        }
                    }
                    Ok(Some(_)) => {}
                    Ok(None) | Err(_) => break,
                }
            }
            ws_msg = socket.recv() => {
                match ws_msg {
                    Some(Ok(Message::Binary(data))) => {
                        if lock_checked_at.elapsed() >= std::time::Duration::from_secs(1) {
                            if let Ok(term) = state.herdr.get_terminal(&target).await {
                                lock_labels = term.labels;
                            }
                            lock_checked_at = std::time::Instant::now();
                        }
                        if ws_client_data_blocked(&lock_labels) {
                            // Locked: drop the frame, never forward to PTY.
                            continue;
                        }
                        if attach
                            .writer
                            .write_all(&encode_frame(channel, KIND_DATA, &data))
                            .await
                            .is_err()
                            || attach.writer.flush().await.is_err()
                        {
                            break;
                        }
                    }
                    Some(Ok(Message::Text(text))) => {
                        let frame_to_send = parse_ws_text_command(&text);
                        if let Some((kind, payload)) = frame_to_send {
                            if kind == KIND_DATA {
                                if lock_checked_at.elapsed() >= std::time::Duration::from_secs(1) {
                                    if let Ok(term) = state.herdr.get_terminal(&target).await {
                                        lock_labels = term.labels;
                                    }
                                    lock_checked_at = std::time::Instant::now();
                                }
                                if ws_client_data_blocked(&lock_labels) {
                                    continue;
                                }
                            }
                            if attach
                                .writer
                                .write_all(&encode_frame(channel, kind, &payload))
                                .await
                                .is_err()
                                || attach.writer.flush().await.is_err()
                            {
                                break;
                            }
                        }
                    }
                    Some(Ok(Message::Ping(p))) => {
                        if socket.send(Message::Pong(p)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                }
            }
        }
    }

    let _ = attach
        .writer
        .write_all(&encode_frame(channel, KIND_CLOSE, &[]))
        .await;
    let _ = attach.writer.flush().await;
}

fn parse_close_reason(payload: &[u8]) -> Value {
    serde_json::from_slice::<Value>(payload)
        .ok()
        .and_then(|v| v.get("reason").cloned())
        .unwrap_or(Value::Null)
}

fn parse_ws_text_command(text: &str) -> Option<(u8, Vec<u8>)> {
    if let Ok(val) = serde_json::from_str::<Value>(text) {
        if let Some(kind) = val.get("type").and_then(Value::as_str) {
            match kind {
                "input" => {
                    let data = val.get("data").and_then(Value::as_str).unwrap_or("");
                    return (!data.is_empty()).then(|| (KIND_DATA, data.as_bytes().to_vec()));
                }
                "resize" => {
                    if let (Some(c), Some(r)) = (
                        val.get("cols").and_then(Value::as_u64),
                        val.get("rows").and_then(Value::as_u64),
                    ) {
                        let cols = (c.clamp(20, 400)) as u16;
                        let rows = (r.clamp(8, 150)) as u16;
                        let mut buf = [0u8; 4];
                        buf[0..2].copy_from_slice(&cols.to_le_bytes());
                        buf[2..4].copy_from_slice(&rows.to_le_bytes());
                        return Some((KIND_RESIZE, buf.to_vec()));
                    }
                    return None;
                }
                "focus" => {
                    let focused = val.get("focused").and_then(Value::as_bool).unwrap_or(true);
                    return Some((KIND_FOCUS, vec![if focused { 1 } else { 0 }]));
                }
                _ => {}
            }
        }
    }
    Some((KIND_DATA, text.as_bytes().to_vec()))
}

/// 从 herdr 终端标签提取会话新生（rotate）对外状态：仅认可 `codinghub.lifecycle`
/// 的 `rotating` 与 `rotating_blocked` 两个值，其余取值一律视为无状态（正常态）。
pub(crate) fn extract_codinghub_lifecycle(labels: &BTreeMap<String, String>) -> Option<String> {
    let raw = labels
        .get("codinghub.lifecycle")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())?;
    (raw == "rotating" || raw == "rotating_blocked").then(|| raw.to_string())
}

/// 会话新生（rotate）并发防撞硬门禁：`rotating` 一律拒止；`rotating_blocked`
/// 仅在 `allow_blocked_restart == true`（「重启会话」拉活老进程）时放行，
/// 其余操作一律返回 HTTP 409 Conflict（清晰中文说明）。
fn guard_lifecycle(
    labels: &BTreeMap<String, String>,
    allow_blocked_restart: bool,
) -> Result<(), ApiError> {
    let Some(lifecycle) = extract_codinghub_lifecycle(labels) else {
        return Ok(());
    };
    if lifecycle == "rotating_blocked" && allow_blocked_restart {
        // rotating_blocked 放行「重启会话」：仅负责拉活老进程，不擅自篡改新生状态，
        // 交由 human 决策下一步
        return Ok(());
    }
    let msg = if lifecycle == "rotating" {
        "目标终端正处于会话新生（rotating）过程中，为防并发冲突已拒止换号/恢复/删除/重启等操作；请等待新会话接棒完成或由 human 解除后再试"
    } else {
        "目标终端处于会话新生阻塞（rotating_blocked）状态，已拒止换号/恢复/删除等操作；仅「重启会话」允许放行拉活老进程，请由 human/leader 介入解除后再试"
    };
    Err(ApiError::conflict(msg))
}

/// Default PTY-lock TTL in milliseconds, mirroring `scripts/pty-lock.mjs`
/// (`PTY_LOCK_DEFAULT_TTL_MS`, 10 minutes) for labels that carry no explicit
/// `codinghub.pty_lock_ttl`.
const PTY_LOCK_DEFAULT_TTL_MS: i64 = 10 * 60_000;

fn parse_epoch_ms(raw: i64) -> i64 {
    // Values >= 10^11 are millisecond epochs; smaller ones are second epochs.
    if raw >= 100_000_000_000 {
        raw
    } else {
        raw.saturating_mul(1000)
    }
}

fn parse_lock_deadline_ms(raw: &str, now_ms: i64) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(iv) = trimmed.parse::<i64>() {
        return Some(parse_epoch_ms(iv));
    }
    if let Ok(fv) = trimmed.parse::<f64>() {
        if fv.is_finite() && fv > 0.0 {
            return Some(parse_epoch_ms(fv as i64));
        }
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.timestamp_millis());
    }
    let _ = now_ms;
    None
}

/// Whether the terminal's PTY lock is currently active, mirroring
/// `parsePtyLockFromLabels` in `scripts/pty-lock.mjs`: a non-empty
/// `codinghub.pty_lock` reason locks the terminal; when
/// `codinghub.pty_lock_at` (ms epoch) is present the lock expires
/// `codinghub.pty_lock_ttl` ms (default 10 min) after it. Deadline-shaped
/// values (epoch seconds/ms, RFC3339, or a JSON object with an `until`/
/// `expires_at`/... field) are also honoured as absolute deadlines.
/// A non-empty reason with no parseable timestamp stays locked.
fn pty_lock_active_at(labels: &BTreeMap<String, String>, now_ms: i64) -> bool {
    let Some(raw) = labels
        .get("codinghub.pty_lock")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    // Project format first: locked-at + TTL sibling labels.
    if let Some(at_raw) = labels.get("codinghub.pty_lock_at") {
        if let Ok(at) = at_raw.trim().parse::<i64>() {
            let at_ms = parse_epoch_ms(at);
            let ttl_ms = labels
                .get("codinghub.pty_lock_ttl")
                .and_then(|v| v.trim().parse::<i64>().ok())
                .filter(|v| *v > 0)
                .map_or(PTY_LOCK_DEFAULT_TTL_MS, |v| {
                    // TTL labels written by lock.mjs are milliseconds; a
                    // small bare number is treated as seconds for safety.
                    if v < 10_000 {
                        v.saturating_mul(1000)
                    } else {
                        v
                    }
                });
            return now_ms.saturating_sub(at_ms) <= ttl_ms;
        }
    }
    // Deadline-shaped lock values.
    if let Some(deadline) = parse_lock_deadline_ms(raw, now_ms) {
        return deadline > now_ms;
    }
    if let Ok(val) = serde_json::from_str::<Value>(raw) {
        for key in ["until", "expires_at", "expiresAt", "expire_at", "deadline"] {
            if let Some(field) = val.get(key) {
                let as_text = match field {
                    Value::String(s) => Some(s.clone()),
                    Value::Number(n) => Some(n.to_string()),
                    _ => None,
                };
                if let Some(text) = as_text {
                    if let Some(deadline) = parse_lock_deadline_ms(&text, now_ms) {
                        return deadline > now_ms;
                    }
                }
            }
        }
        // JSON lock payload without a recognizable deadline: treat any
        // `locked: false` marker as unlocked, otherwise stay locked.
        if val.get("locked").and_then(Value::as_bool) == Some(false) {
            return false;
        }
    }
    true
}

fn pty_lock_active(labels: &BTreeMap<String, String>) -> bool {
    pty_lock_active_at(labels, Utc::now().timestamp_millis())
}

/// Unified lock gate for terminal operations (B5-05): a `codinghub.lifecycle`
/// of `rotating`/`rotating_blocked` yields 409 with
/// `reason: "rotating" | "rotating_blocked"`; an unexpired
/// `codinghub.pty_lock` yields 423 with `reason: "pty_lock"` — both through
/// `ApiError::terminal_locked` (`code: "terminal_locked"`).
fn guard_terminal_labels_unlocked(labels: &BTreeMap<String, String>) -> Result<(), ApiError> {
    if let Some(lifecycle) = extract_codinghub_lifecycle(labels) {
        return Err(ApiError::terminal_locked(
            StatusCode::CONFLICT,
            format!(
                "目标终端正处于会话新生（{lifecycle}）状态，已拒止发送/终止等操作；请等待新生完成或使用 kill?force=true 强制终止"
            ),
            lifecycle,
        ));
    }
    if pty_lock_active(labels) {
        return Err(ApiError::terminal_locked(
            StatusCode::LOCKED,
            "目标终端处于 PTY 锁定（pty_lock）状态，已拒止操作；请等待锁过期或使用 kill?force=true 强制终止",
            "pty_lock",
        ));
    }
    Ok(())
}

fn guard_terminal_unlocked(term: &HerdrTerminal) -> Result<(), ApiError> {
    guard_terminal_labels_unlocked(&term.labels)
}

/// WS input gate (B5-05): client `KIND_DATA` frames are dropped while the
/// terminal is locked — they must never reach the PTY during rotation or a
/// PTY lock. Resize/focus frames are unaffected.
fn ws_client_data_blocked(labels: &BTreeMap<String, String>) -> bool {
    guard_terminal_labels_unlocked(labels).is_err()
}

/// Kill gate (B5-05): `force == true` is the admin escape hatch that bypasses
/// the lock gate entirely; otherwise the unified terminal-lock guard applies.
fn guard_kill_terminal(term: &HerdrTerminal, force: bool) -> Result<(), ApiError> {
    if force {
        Ok(())
    } else {
        guard_terminal_unlocked(term)
    }
}

/// Fetch-then-guard used by the send/interrupt handlers: when the terminal
/// lookup itself fails, the underlying herdr operation is allowed to surface
/// the real error instead of being masked by the lock gate.
async fn guard_terminal_unlocked_by_target(
    state: &AppState,
    target: &str,
) -> Result<(), ApiError> {
    match state.herdr.get_terminal(target).await {
        Ok(term) => guard_terminal_unlocked(&term),
        Err(_) => Ok(()),
    }
}

/// I-076：单卡隔离换号/选鉴权恢复不可用硬禁表（与前端
/// `web/src/constants/agents.ts` 的 ISOLATED_SWITCH_DENY_AGENTS 同源）：多厂商
/// 并存防呆，这些平台前端一律隐藏入口，后端在此 400 兜底拦截。
pub(crate) const ISOLATED_SWITCH_DENY_AGENTS: &[AgentKind] =
    &[AgentKind::Pi, AgentKind::Omp, AgentKind::Opencode];

/// I-076：允许单卡隔离换号/选鉴权恢复的平台白名单（AGENT_ORDER 中除 Deny 表外
/// 支持多账号隔离目录换号的平台，与前端 ALLOW 表同源；zcode 已按阶段 049 收口，
/// 不在任何可见列表/白名单中）。
pub(crate) const ISOLATED_SWITCH_ALLOW_AGENTS: &[AgentKind] = &[
    AgentKind::Antigravity,
    AgentKind::Claude,
    AgentKind::Codex,
    AgentKind::Gemini,
    AgentKind::Copilot,
    AgentKind::Grok,
    AgentKind::Kimi,
    AgentKind::Devin,
    AgentKind::Muse,
];

/// I-076：Deny 绝对优先于 Allow 的双表守卫——命中 Deny 表即使同时命中 Allow
/// 表也一律硬禁；两表皆不命中（如 zcode）同样硬禁。
pub(crate) fn supports_isolated_profile_switch(agent: AgentKind) -> bool {
    !ISOLATED_SWITCH_DENY_AGENTS.contains(&agent) && ISOLATED_SWITCH_ALLOW_AGENTS.contains(&agent)
}

/// 「重启会话」重建终端时应继承的标签：原样保留 herdr.*/ovis.*/codinghub.* 等全部
/// 非隔离绑定标签（含 `codinghub.lifecycle=rotating_blocked`，不擅自抹掉），
/// 仅剥离面板托管与隔离目录绑定键。
fn restart_inherited_labels(term_labels: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut labels = term_labels.clone();
    labels.remove("agent_panel.managed");
    labels.remove("agent_panel.profile_id");
    labels.remove("agent_panel.profile_name");
    labels.remove("agent_panel.instance_dir");
    labels
}

pub async fn system_engines(
    State(state): State<AppState>,
) -> Result<Json<SystemEnginesResponse>, ApiError> {
    let table =
        crate::engines::load_for_paths(&state.config.data_dir, &state.config.user_home)?;
    Ok(Json(SystemEnginesResponse {
        engines: table.launch_meta_map(),
    }))
}

/// D2：subcli 子代理池只读接口。无 server / 无精确 `subcli` session 时返回空数组。
pub async fn list_subclis(
    State(state): State<AppState>,
) -> Result<Json<Vec<SubcliPoolEntry>>, ApiError> {
    Ok(Json(
        crate::subcli_pool::list_subcli_pool(&state.config.user_home).await,
    ))
}

pub async fn list_instances(
    State(state): State<AppState>,
    Query(query): Query<ListInstancesQuery>,
) -> Result<Json<Vec<InstanceView>>, ApiError> {
    let terminals = state.herdr.list_terminals(true).await?;
    let terminals = enrich_live_terminals(&state.herdr, terminals).await;
    let stored = state.db.list_instances()?;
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
        let db_rec = term
            .name
            .as_ref()
            .and_then(|n| by_name.get(n))
            .or_else(|| by_addr.get(&term.address));

        let view = build_instance_view(&term, db_rec);
        if only_managed && !view.managed_by_panel {
            continue;
        }
        views.push(view);
    }

    Ok(Json(views))
}

/// C188：launch 请求的本地反序列化结构。仅 `profileId` 改为可省略/null-tolerant；
/// 其余字段沿用实例启动请求的既有字段约定。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchInstanceInput {
    pub agent: AgentKind,
    #[serde(default, deserialize_with = "deserialize_optional_profile_id")]
    pub profile_id: String,
    pub name: String,
    pub cwd: String,
    #[serde(default = "default_full_access")]
    pub full_access: bool,
    pub extra_args: Option<Vec<String>>,
    pub initial_prompt: Option<String>,
}

fn default_full_access() -> bool {
    true
}

fn deserialize_optional_profile_id<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

/// C188：OMP 空 profileId 宿主直启。不查 profiles 表、不建隔离目录、不写
/// `~/.omp/`；与多开共用宿主默认剥环境变量链路，返回同一 `InstanceView`。
async fn launch_omp_host_instance(
    state: AppState,
    req: LaunchInstanceInput,
    instance_name: String,
    cwd_path: PathBuf,
) -> Result<(StatusCode, Json<InstanceView>), ApiError> {
    const HOST_PROFILE_NAME: &str = "OMP (Host)";

    let user_extra_args = req.extra_args.unwrap_or_default();
    let mut argv = crate::sessions::wrap_pane_launch_argv_from_config(
        &state.config,
        AgentKind::Omp,
        crate::sessions::build_launch_argv_from_config(
            &state.config,
            AgentKind::Omp,
            req.full_access,
            &user_extra_args,
        )?,
    );
    // 092 S8 panel 路径：邮局通道注入（argv / env / files）统一由 engines.mjs 组装。
    let mut host_env: Vec<(String, String)> = Vec::new();
    apply_panel_mail_inject_to_launch_env_list(
        &state.config,
        AgentKind::Omp,
        &instance_name,
        &cwd_path,
        &mut argv,
        &mut host_env,
    ).await;
    let cmd = build_host_default_shell_cmd_with_env(
        &state.config.user_home,
        &cwd_path,
        &host_env,
        &argv,
    );
    let cd_prefix = format!("cd {} && ", shell_quote(&cwd_path.display().to_string()));
    let exec_cmd = if let Some(rest) = cmd.strip_prefix(&cd_prefix) {
        format!("{cd_prefix}exec {rest}")
    } else {
        cmd
    };

    let mut labels = BTreeMap::new();
    labels.insert("agent_panel.managed".to_string(), "true".to_string());
    labels.insert("agent_panel.agent".to_string(), "omp".to_string());
    labels.insert(
        "agent_panel.profile_name".to_string(),
        HOST_PROFILE_NAME.to_string(),
    );

    let term = state
        .herdr
        .run_terminal(RunTerminalParams {
            argv: vec![
                "/bin/bash".to_string(),
                "-lc".to_string(),
                exec_cmd,
            ],
            cwd: cwd_path.display().to_string(),
            name: Some(instance_name.clone()),
            env: BTreeMap::new(),
            labels,
            outlive_parent: true,
            no_parent: true,
            no_notify: true,
        })
        .await?;

    // 复用既有 fast-exit 检查；宿主直启没有隔离目录需要回收。
    let fast_exit_details = if term.state.eq_ignore_ascii_case("finished") {
        state
            .herdr
            .get_terminal_details(&term.address)
            .await
            .ok()
            .or_else(|| {
                Some(crate::herdr::HerdrTerminalDetails {
                    terminal: term.clone(),
                    exit_code: None,
                    signal: None,
                    reason: None,
                })
            })
    } else {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        match state.herdr.get_terminal_details(&term.address).await {
            Ok(details) if details.terminal.state.eq_ignore_ascii_case("finished") => {
                Some(details)
            }
            _ => None,
        }
    };
    if let Some(details) = fast_exit_details {
        let screen_text = state
            .herdr
            .read_screen(&term.address, 40)
            .await
            .ok()
            .map(|r| r.text);
        let _ = state.herdr.rm(&term.address).await;
        let _ = state.db.delete_instance(&instance_name);
        return Err(ApiError::bad_request(format_fast_exit_error(
            req.agent,
            &details,
            screen_text.as_deref(),
        )));
    }

    if let Some(prompt) = req
        .initial_prompt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let _ = state.herdr.send_text(&term.address, prompt).await;
    }

    let record = StoredInstanceRecord {
        name: instance_name,
        herdr_address: Some(term.address.clone()),
        agent: AgentKind::Omp,
        profile_id: String::new(),
        profile_name: HOST_PROFILE_NAME.to_string(),
        cwd: cwd_path.display().to_string(),
        profile_dir: String::new(),
        extra_args: user_extra_args,
        created_at: Utc::now().to_rfc3339(),
    };
    state.db.upsert_instance(&record)?;

    let view = build_instance_view(&term, Some(&record));
    Ok((StatusCode::CREATED, Json(view)))
}

pub async fn launch_instance(
    State(state): State<AppState>,
    Json(req): Json<LaunchInstanceInput>,
) -> Result<(StatusCode, Json<InstanceView>), ApiError> {
    let instance_name =
        sanitize_instance_name(&req.name).map_err(|e| ApiError::bad_request(e.to_string()))?;

    let cwd_trimmed = req.cwd.trim();
    if cwd_trimmed.is_empty() {
        return Err(ApiError::bad_request("工作目录 cwd 不能为空"));
    }
    let cwd_path = PathBuf::from(cwd_trimmed);
    if !cwd_path.exists() || !cwd_path.is_dir() {
        return Err(ApiError::bad_request(format!(
            "工作目录不存在或不是目录: {}",
            cwd_path.display()
        )));
    }

    // C188：profileId 为空时，仅 OMP 允许直启宿主 `~/.omp/agent/`；其余引擎
    // 保持原有“必须绑定 profile”行为（400）。非空分支下方逻辑 100% 不变。
    if req.profile_id.trim().is_empty() {
        if req.agent != AgentKind::Omp {
            return Err(ApiError::bad_request("profileId 不能为空"));
        }
        return launch_omp_host_instance(state, req, instance_name, cwd_path).await;
    }

    let row = state
        .db
        .get_profile(&req.profile_id)?
        .ok_or_else(|| ApiError::not_found(format!("profile {} not found", req.profile_id)))?;

    if row.summary.agent != req.agent {
        return Err(ApiError::bad_request(format!(
            "Profile '{}' 属于 {}，与请求的 agent {} 不匹配",
            row.summary.name, row.summary.agent, req.agent
        )));
    }

    let mut payload = decrypt_row_payload(&state, &row)?;
    let provider = provider_for(req.agent);
    if let Ok(true) =
        crate::quota::ensure_fresh_oauth_payload(&state, &row, &mut payload, false).await
    {
        let check = crate::api::profiles::check_payload_with_panel_home(
            req.agent,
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
    let host_default_target =
        profile_host_default_target(req.agent, &payload, &state.config.user_home)
            .map_err(|e| ApiError::bad_request(e.to_string()))?;
    let is_host_default = matches!(host_default_target, Some((_, true)));

    let instance_dir = state.config.instances_dir().join(&instance_name);
    let dir_existed_before = instance_dir.exists();
    // S2 单源：ApiKey 卡先在内存 payload 副本上做运行配置视图投影——运行配置里
    // 清掉的参数（主模型 / 子代理槽位 / Codex 思考档位 / Compact 窗口）不会从旧
    // encrypted_payload 复活进隔离目录。
    let runtime_settings = row
        .summary
        .runtime_settings
        .clone()
        .filter(|s| !s.is_empty());
    if let Some(settings) = runtime_settings.as_ref() {
        if row.summary.auth_kind == AuthKind::ApiKey {
            apply_runtime_settings_overlay_to_api_view(
                req.agent,
                settings,
                &mut payload.model,
                &mut payload.provider_options,
            );
        }
    }

    let user_extra_args = req.extra_args.unwrap_or_default();
    let mut env_map = if is_host_default && req.agent == AgentKind::Antigravity {
        // I-137: host-default agy launch does not create an unused isolated dir.
        let mut env = crate::providers::antigravity::build_account_env(&state.config.user_home, true);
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

    let mut launch_extra_args = Vec::new();
    if is_host_default {
        // I-137: never create an unused isolated dir or overwrite host ~/.codex / ~/.claude
        // config files; apply runtime settings cleanly via CLI flags / process env.
        if let Some(settings) = runtime_settings.as_ref() {
            launch_extra_args = build_host_default_runtime_cli_flags(
                &state,
                req.agent,
                &row.summary.id,
                row.summary.cached_models.as_deref(),
                settings,
                &user_extra_args,
                &mut env_map,
            );
        }
    } else {
        inject_instance_marker(&mut env_map, &instance_dir);
        // Layer this profile's own non-secret runtime settings on top of the
        // freshly prepared isolated dir (pure-config channel: never touches
        // credential files).
        if let Some(mut settings) = runtime_settings {
            if req.agent == AgentKind::Antigravity {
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
            let ctx = crate::api::profiles::runtime_apply_context(req.agent, &payload);
            provider.apply_runtime_settings_to_isolated_dir(&instance_dir, &settings, &ctx)?;
        }
    }
    launch_extra_args.extend(user_extra_args.iter().cloned());
    inject_pane_launch_env(&state.config, req.agent, &mut env_map);

    let mut argv = crate::sessions::wrap_pane_launch_argv_from_config(
        &state.config,
        req.agent,
        crate::sessions::build_launch_argv_from_config(
            &state.config,
            req.agent,
            req.full_access,
            &launch_extra_args,
        )?,
    );
    // 092 S8 panel 路径：宿主默认与隔离实例两种形态都合入邮局注入
    // （argv 直传 run_terminal；env_map 作为 RunTerminalParams.env；files 落到 cwd）。
    apply_panel_mail_inject_to_launch(
        &state.config,
        req.agent,
        &instance_name,
        &cwd_path,
        &mut argv,
        &mut env_map,
    ).await;

    let mut labels = BTreeMap::new();
    labels.insert("agent_panel.managed".to_string(), "true".to_string());
    labels.insert(
        "agent_panel.agent".to_string(),
        req.agent.as_str().to_string(),
    );
    labels.insert("agent_panel.profile_id".to_string(), row.summary.id.clone());
    labels.insert(
        "agent_panel.profile_name".to_string(),
        row.summary.name.clone(),
    );
    if !is_host_default {
        labels.insert(
            "agent_panel.instance_dir".to_string(),
            instance_dir.display().to_string(),
        );
    }
    // B5-06: agy launches always persist their account home label so a later
    // restart can restore the exact same account.
    let agy_home_value = agy_home_label_value(req.agent, &host_default_target, &env_map);
    sync_antigravity_preserved_home_label(req.agent, agy_home_value.as_deref(), &mut labels);

    let term = match state
        .herdr
        .run_terminal(RunTerminalParams {
            argv,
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
            if !is_host_default && !dir_existed_before && !is_dir_in_use_by_live_process(&instance_dir) {
                let _ = std::fs::remove_dir_all(&instance_dir);
            }
            return Err(err.into());
        }
    };

    // I-137: briefly check post-launch status to catch immediate crashes / bad CLI flags
    // while gracefully tolerating mocked or unavailable `terminal.get` in unit tests.
    let fast_exit_details = if term.state.eq_ignore_ascii_case("finished") {
        state
            .herdr
            .get_terminal_details(&term.address)
            .await
            .ok()
            .or_else(|| {
                Some(crate::herdr::HerdrTerminalDetails {
                    terminal: term.clone(),
                    exit_code: None,
                    signal: None,
                    reason: None,
                })
            })
    } else {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        match state.herdr.get_terminal_details(&term.address).await {
            Ok(details) if details.terminal.state.eq_ignore_ascii_case("finished") => {
                Some(details)
            }
            _ => None,
        }
    };
    if let Some(details) = fast_exit_details {
        let screen_text = state
            .herdr
            .read_screen(&term.address, 40)
            .await
            .ok()
            .map(|r| r.text);
        let _ = state.herdr.rm(&term.address).await;
        let _ = state.db.delete_instance(&instance_name);
        if !is_host_default && !dir_existed_before && !is_dir_in_use_by_live_process(&instance_dir) {
            let _ = std::fs::remove_dir_all(&instance_dir);
        }
        return Err(ApiError::bad_request(format_fast_exit_error(
            req.agent,
            &details,
            screen_text.as_deref(),
        )));
    }

    if let Some(prompt) = req
        .initial_prompt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let _ = state.herdr.send_text(&term.address, prompt).await;
    }

    let created_at = Utc::now().to_rfc3339();
    let record = StoredInstanceRecord {
        name: instance_name,
        herdr_address: Some(term.address.clone()),
        agent: req.agent,
        profile_id: row.summary.id,
        profile_name: row.summary.name,
        cwd: cwd_path.display().to_string(),
        profile_dir: if is_host_default {
            String::new()
        } else {
            instance_dir.display().to_string()
        },
        extra_args: user_extra_args,
        created_at,
    };
    state.db.upsert_instance(&record)?;

    let view = build_instance_view(&term, Some(&record));
    Ok((StatusCode::CREATED, Json(view)))
}

fn build_zero_copy_account_roots(state: &AppState) -> Vec<crate::sessions::ZeroCopyAccountRoot> {
    let mut roots = Vec::new();
    let summaries = match state.db.list_profiles(None) {
        Ok(list) => list,
        Err(_) => return roots,
    };
    let user_home = &state.config.user_home;
    for summary in summaries {
        if summary.auth_kind != AuthKind::OAuth
            || !crate::account_dirs::ZERO_COPY_AGENTS.contains(&summary.agent)
        {
            continue;
        }
        let resolved_from_payload = state
            .db
            .get_profile(&summary.id)
            .ok()
            .flatten()
            .and_then(|row| decrypt_row_payload(state, &row).ok())
            .and_then(|payload| {
                crate::account_dirs::resolve_account_dir(summary.agent, &payload, user_home)
            })
            .and_then(|res| res.ok());

        if let Some((account_dir, is_host_default)) = resolved_from_payload {
            roots.push(crate::sessions::ZeroCopyAccountRoot {
                agent: summary.agent,
                account_dir,
                is_host_default,
                profile_name: summary.name,
                profile_id: Some(summary.id.clone()),
            });
        } else if crate::api::system::is_builtin_host_profile_id(&summary.id) {
            let host_dir = if summary.agent == AgentKind::Antigravity {
                user_home.clone()
            } else if let Some(manifest) = crate::account_dirs::builtin_manifest(summary.agent) {
                user_home.join(&manifest.host_dir_rel)
            } else {
                continue;
            };
            roots.push(crate::sessions::ZeroCopyAccountRoot {
                agent: summary.agent,
                account_dir: host_dir,
                is_host_default: true,
                profile_name: summary.name,
                profile_id: Some(summary.id.clone()),
            });
        }
    }
    roots
}

pub async fn list_sessions(
    State(state): State<AppState>,
    Query(query): Query<ListSessionsQuery>,
) -> Result<Json<Vec<DiscoveredSession>>, ApiError> {
    let filter_agent = match query
        .agent
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => Some(
            AgentKind::from_str(raw)
                .map_err(|e| ApiError::bad_request(format!("无效的 agent 参数: {e}")))?,
        ),
        None => None,
    };
    let limit = query.limit.unwrap_or(40).clamp(1, 200);

    let user_home = state.config.user_home.clone();
    let account_roots = build_zero_copy_account_roots(&state);
    let account_roots_match = account_roots.clone();
    let mut sessions = tokio::task::spawn_blocking(move || {
        crate::sessions::discover_sessions_with_accounts(
            &user_home,
            &account_roots,
            filter_agent,
            limit,
        )
    })
    .await
    .map_err(|e| ApiError::internal(format!("会话扫描任务失败: {e}")))?;

    let terminals = state.herdr.list_terminals(true).await.unwrap_or_default();
    if !sessions.is_empty() && !terminals.is_empty() {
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

        let live_terms: Vec<(HerdrTerminal, Option<AgentKind>, String, Option<String>)> = terminals
            .into_iter()
            .filter(|t| t.state.eq_ignore_ascii_case("live") && !is_idle_shell_terminal(t))
            .map(|t| {
                let db_rec = t
                    .name
                    .as_ref()
                    .and_then(|n| by_name.get(n))
                    .or_else(|| by_addr.get(&t.address));
                let ag = resolve_terminal_agent(&t, db_rec);
                let binding_valid = is_terminal_binding_valid(&t, db_rec, ag);
                let effective_db = if binding_valid { db_rec } else { None };
                let inst_profile_name = if binding_valid {
                    effective_db
                        .map(|r| r.profile_name.clone())
                        .or_else(|| t.labels.get("agent_panel.profile_name").cloned())
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                } else {
                    None
                };
                let display_name = t
                    .name
                    .clone()
                    .or_else(|| effective_db.map(|r| r.name.clone()))
                    .unwrap_or_else(|| t.address.clone());
                (t, ag, display_name, inst_profile_name)
            })
            .collect();

        struct RunningSessionMatch {
            display_name: String,
            address: String,
            lifecycle: Option<String>,
            profile_state: crate::sessions::ProfileMergeState,
        }

        fn record_running_match<K: Eq + std::hash::Hash>(
            map: &mut HashMap<K, RunningSessionMatch>,
            key: K,
            display_name: String,
            address: String,
            lifecycle: Option<String>,
            inst_profile_name: Option<String>,
        ) {
            let incoming = crate::sessions::ProfileMergeState::from_profile_name(
                inst_profile_name.as_deref(),
            );
            match map.get_mut(&key) {
                None => {
                    map.insert(
                        key,
                        RunningSessionMatch {
                            display_name,
                            address,
                            lifecycle,
                            profile_state: incoming,
                        },
                    );
                }
                Some(entry) => {
                    entry.profile_state.merge_state(&incoming);
                }
            }
        }

        let user_home_match = state.config.user_home.clone();
        let (running_by_agent_sid, running_by_sid) = tokio::task::spawn_blocking(move || {
            let mut by_agent_sid: HashMap<(AgentKind, String), RunningSessionMatch> =
                HashMap::new();
            let mut by_sid: HashMap<String, RunningSessionMatch> = HashMap::new();
            // Session ids bound via labels on *other* live terminals: the
            // cwd fallback in per-terminal lookup must exclude them (B6-06).
            let label_sids: Vec<(String, String)> = live_terms
                .iter()
                .filter_map(|(term, _, _, _)| {
                    term.labels
                        .get("agent_panel.session_id")
                        .and_then(|s| crate::sessions::validate_session_id(s).ok())
                        .map(|sid| (term.address.clone(), sid))
                })
                .collect();
            for (term, ag_opt, display_name, inst_profile_name) in live_terms {
                let lifecycle = extract_codinghub_lifecycle(&term.labels);
                if let Some(ag) = ag_opt {
                    // I-181: hc/revive/rotate launches (or zero-copy isolated HOME) carry
                    // no panel DB/label profile; resolve the owning account from the live
                    // process tree instead of leaving the host-default guess.
                    let inst_profile_name = match inst_profile_name {
                        Some(name) => Some(name),
                        None => crate::sessions::resolve_running_profile_from_proc(
                            FsPath::new("/proc"),
                            &user_home_match,
                            ag,
                            &term,
                            &account_roots_match,
                        ),
                    };
                    let occupied: HashSet<String> = label_sids
                        .iter()
                        .filter(|(addr, _)| addr != &term.address)
                        .map(|(_, sid)| sid.clone())
                        .collect();
                    let sid_opt = resolve_terminal_session_id(&term, ag).or_else(|| {
                        crate::sessions::lookup_session_id_for_terminal_excluding(
                            &user_home_match,
                            ag,
                            &term,
                            &occupied,
                        )
                    });
                    if let Some(sid) = sid_opt {
                        record_running_match(
                            &mut by_agent_sid,
                            (ag, sid),
                            display_name,
                            term.address,
                            lifecycle,
                            inst_profile_name,
                        );
                    }
                } else if !is_shell_binary(&term.argv) {
                    if let Some(sid) = term
                        .labels
                        .get("agent_panel.session_id")
                        .and_then(|s| crate::sessions::validate_session_id(s).ok())
                    {
                        record_running_match(
                            &mut by_sid,
                            sid,
                            display_name,
                            term.address,
                            lifecycle,
                            inst_profile_name,
                        );
                    }
                }
            }
            (by_agent_sid, by_sid)
        })
        .await
        .map_err(|e| ApiError::internal(format!("匹配运行中会话失败: {e}")))?;

        for s in &mut sessions {
            let agent_match = running_by_agent_sid.get(&(s.agent, s.session_id.clone()));
            let sid_match = running_by_sid.get(&s.session_id);
            if let Some(primary) = agent_match.or(sid_match) {
                s.running_instance_name = Some(primary.display_name.clone());
                s.running_instance_address = Some(primary.address.clone());
                s.lifecycle = primary.lifecycle.clone();

                let mut combined_profile = primary.profile_state.clone();
                if let (Some(_), Some(fallback)) = (agent_match, sid_match) {
                    combined_profile.merge_state(&fallback.profile_state);
                }
                match combined_profile {
                    crate::sessions::ProfileMergeState::Unknown => {}
                    crate::sessions::ProfileMergeState::Single(pname) => {
                        s.profile_name = Some(pname);
                    }
                    crate::sessions::ProfileMergeState::Conflicted => {
                        s.profile_name = None;
                    }
                }
            }
        }
    }

    Ok(Json(sessions))
}

pub async fn delete_sessions(
    State(state): State<AppState>,
    Json(req): Json<DeleteSessionsRequest>,
) -> Result<Json<DeleteSessionsResponse>, ApiError> {
    if req.items.is_empty() {
        return Err(ApiError::bad_request("请选择至少一条要删除的历史会话"));
    }
    if req.items.len() > 100 {
        return Err(ApiError::bad_request("单次最多批量删除 100 条历史会话"));
    }

    let mut deduped: Vec<(AgentKind, String)> = Vec::with_capacity(req.items.len());
    for item in req.items {
        if !crate::sessions::supports_session_resume(item.agent) {
            return Err(ApiError::bad_request(format!(
                "平台 {} 暂不支持历史会话删除",
                item.agent
            )));
        }
        let sid = crate::sessions::validate_session_id(&item.session_id)
            .map_err(|e| ApiError::bad_request(e.to_string()))?;
        let key = (item.agent, sid);
        if !deduped.contains(&key) {
            deduped.push(key);
        }
    }

    // Build live running session map to guard against deleting active conversations
    let mut running_by_agent_sid: HashMap<
        (AgentKind, String),
        (String, String, BTreeMap<String, String>),
    > = HashMap::new();
    // B5-10 fail-closed: when the live-terminal listing cannot be obtained
    // we cannot prove a target session is not running, so refuse with 503
    // instead of deleting blind.
    let terminals = state
        .herdr
        .list_terminals(true)
        .await
        .map_err(|e| {
            ApiError::service_unavailable(format!(
                "无法查询活跃终端列表，已拒绝删除（Fail-Closed）: {e}"
            ))
        })?;
    if !terminals.is_empty() {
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
        let user_home_match = state.config.user_home.clone();
        running_by_agent_sid = tokio::task::spawn_blocking(move || {
            let mut map: HashMap<(AgentKind, String), (String, String, BTreeMap<String, String>)> =
                HashMap::new();
            // Label-bound session ids of other terminals, excluded from the
            // cwd fallback of each per-terminal lookup (B6-06).
            let label_sids: Vec<(String, String)> = terminals
                .iter()
                .filter_map(|term| {
                    term.labels
                        .get("agent_panel.session_id")
                        .and_then(|s| crate::sessions::validate_session_id(s).ok())
                        .map(|sid| (term.address.clone(), sid))
                })
                .collect();
            for term in terminals {
                if !term.state.eq_ignore_ascii_case("live") {
                    continue;
                }
                let db_rec = term
                    .name
                    .as_ref()
                    .and_then(|n| by_name.get(n))
                    .or_else(|| by_addr.get(&term.address));
                let label_sid = term
                    .labels
                    .get("agent_panel.session_id")
                    .and_then(|s| crate::sessions::validate_session_id(s).ok());
                let idle = is_idle_shell_terminal(&term);
                if idle && label_sid.is_none() {
                    continue;
                }
                // B5-10 fallback protection: a live terminal carrying an
                // explicit `agent_panel.session_id` label protects that
                // session even when agent resolution via argv/status fails.
                let ag_opt = resolve_terminal_agent(&term, db_rec).or_else(|| {
                    term.labels
                        .get("agent_panel.agent")
                        .and_then(|s| AgentKind::from_str(s).ok())
                        .or_else(|| db_rec.map(|r| r.agent))
                });
                let Some(ag) = ag_opt else {
                    continue;
                };
                let occupied: HashSet<String> = label_sids
                    .iter()
                    .filter(|(addr, _)| addr != &term.address)
                    .map(|(_, sid)| sid.clone())
                    .collect();
                let sid_opt = if idle {
                    label_sid.clone()
                } else {
                    resolve_terminal_session_id(&term, ag).or_else(|| {
                        crate::sessions::lookup_session_id_for_terminal_excluding(
                            &user_home_match,
                            ag,
                            &term,
                            &occupied,
                        )
                    })
                };
                if let Some(sid) = sid_opt {
                    let display_name = term
                        .name
                        .clone()
                        .or_else(|| db_rec.map(|r| r.name.clone()))
                        .unwrap_or_else(|| term.address.clone());
                    map.entry((ag, sid)).or_insert((
                        display_name,
                        term.address,
                        term.labels.clone(),
                    ));
                }
            }
            map
        })
        .await
        .map_err(|e| ApiError::internal(format!("检查运行中会话失败: {e}")))?;
    }

    // 会话新生防撞硬门禁：命中正在 rotating / rotating_blocked 的会话一律 409 拒删
    for (agent, sid) in &deduped {
        if let Some((name, addr, labels)) = running_by_agent_sid.get(&(*agent, sid.clone())) {
            if let Err(err) = guard_lifecycle(labels, false) {
                return Err(ApiError::conflict(format!(
                    "会话「{sid}」正在终端「{name} ({addr})」中：{}",
                    err.message
                )));
            }
        }
    }

    // For single-item delete, fail fast with 409 Conflict if the target is live
    if deduped.len() == 1 {
        let (agent, sid) = &deduped[0];
        if let Some((name, addr, _)) = running_by_agent_sid.get(&(*agent, sid.clone())) {
            return Err(ApiError::conflict(format!(
                "会话「{sid}」当前正在终端「{name} ({addr})」中运行，请先终止对应终端后再彻底删除"
            )));
        }
    }

    let user_home = state.config.user_home.clone();
    // B6-03: sweep zero-copy secondary roots and isolated instance dirs in
    // addition to the host roots when deleting on disk.
    let account_roots = build_zero_copy_account_roots(&state);
    let mut instance_dirs: Vec<PathBuf> = state
        .db
        .list_instances()
        .unwrap_or_default()
        .iter()
        .map(|rec| rec.profile_dir.trim())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .collect();
    if let Ok(entries) = std::fs::read_dir(state.config.instances_dir()) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                instance_dirs.push(path);
            }
        }
    }
    let results = tokio::task::spawn_blocking(move || {
        let mut out = Vec::with_capacity(deduped.len());
        for (agent, sid) in deduped {
            if let Some((name, addr, _)) = running_by_agent_sid.get(&(agent, sid.clone())) {
                out.push(DeleteSessionItemResult {
                    agent,
                    session_id: sid,
                    deleted: false,
                    removed_count: 0,
                    skipped_running: true,
                    error: Some(format!("正在终端 {name} ({addr}) 中运行，已跳过保护")),
                });
                continue;
            }
            match crate::sessions::delete_session_on_disk_with_roots(
                &user_home,
                agent,
                &sid,
                &account_roots,
                &instance_dirs,
            ) {
                Ok(removed_count) => out.push(DeleteSessionItemResult {
                    agent,
                    session_id: sid,
                    deleted: true,
                    removed_count,
                    skipped_running: false,
                    error: None,
                }),
                Err(err) => out.push(DeleteSessionItemResult {
                    agent,
                    session_id: sid,
                    deleted: false,
                    removed_count: 0,
                    skipped_running: false,
                    error: Some(err.to_string()),
                }),
            }
        }
        out
    })
    .await
    .map_err(|e| ApiError::internal(format!("执行会话删除任务失败: {e}")))?;

    let deleted_count = results.iter().filter(|r| r.deleted).count();
    let skipped_running_count = results.iter().filter(|r| r.skipped_running).count();
    let failed_count = results
        .iter()
        .filter(|r| !r.deleted && !r.skipped_running)
        .count();

    Ok(Json(DeleteSessionsResponse {
        deleted_count,
        failed_count,
        skipped_running_count,
        results,
    }))
}

pub async fn resume_session(
    State(state): State<AppState>,
    Json(req): Json<ResumeSessionRequest>,
) -> Result<(StatusCode, Json<InstanceView>), ApiError> {
    if !crate::sessions::supports_session_resume_from_config(&state.config, req.agent) {
        return Err(ApiError::bad_request(format!(
            "平台 {} 暂不支持原生会话恢复",
            req.agent
        )));
    }
    let session_id = crate::sessions::validate_session_id(&req.session_id)
        .map_err(|e| ApiError::bad_request(e.to_string()))?;

    let cwd_trimmed = req.cwd.trim();
    if cwd_trimmed.is_empty() {
        return Err(ApiError::bad_request("工作目录 cwd 不能为空"));
    }
    let cwd_path = PathBuf::from(cwd_trimmed);
    if !cwd_path.exists() || !cwd_path.is_dir() {
        return Err(ApiError::bad_request(format!(
            "工作目录不存在或不是目录: {}",
            cwd_path.display()
        )));
    }

    let profile_id_opt = req
        .profile_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let Some((running_name, running_addr, running_labels)) =
        find_other_live_terminal_running_session(&state, req.agent, &session_id, None).await
    {
        // 会话新生防撞硬门禁：目标会话正在新生中（rotating/rotating_blocked）一律拒止恢复
        guard_lifecycle(&running_labels, false)?;
        return Err(ApiError::conflict(format!(
            "会话「{session_id}」当前已在终端「{running_name} ({running_addr})」中运行，请直接在该终端上点击「原壳换号」或「重启会话」，避免双终端同时打开同一会话"
        )));
    }

    let raw_name = req
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            let short_id: String = session_id.chars().take(8).collect();
            format!("{}-r-{}", req.agent.as_str(), short_id)
        });
    let instance_name =
        sanitize_instance_name(&raw_name).map_err(|e| ApiError::bad_request(e.to_string()))?;

    let user_extra_args = req.extra_args.unwrap_or_default();

    // Host-default mode: omit profileId to launch directly with host's current default auth
    // (no isolated directory created), inheriting herdr.space from any live terminal in same cwd.
    let Some(profile_id) = profile_id_opt else {
        let mut resume_argv = crate::sessions::wrap_pane_launch_argv_from_config(
            &state.config,
            req.agent,
            crate::sessions::build_resume_argv_from_config(
                &state.config,
                req.agent,
                &session_id,
                req.full_access,
                &user_extra_args,
            )
            .map_err(|e| ApiError::bad_request(e.to_string()))?,
        );
        let custom_name = req
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(sanitize_instance_name)
            .transpose()
            .map_err(|e| ApiError::bad_request(e.to_string()))?;

        let mut pane_env = crate::sessions::codex_pane_env_from_config(&state.config, req.agent);
        // I-188：无 profile 的宿主默认恢复走 shell 命令路径，Antigravity 显式剥 ssh 变量。
        append_antigravity_host_default_ssh_strip(req.agent, &mut pane_env);
        // 092 S8 panel 路径：宿主默认恢复同样接入邮局通道注入。
        apply_panel_mail_inject_to_launch_env_list(
            &state.config,
            req.agent,
            &instance_name,
            &cwd_path,
            &mut resume_argv,
            &mut pane_env,
        ).await;
        let cmd = build_host_default_shell_cmd_for_agent(
            &state.config.user_home,
            req.agent,
            &cwd_path,
            &pane_env,
            &resume_argv,
        );

        let mut labels = BTreeMap::new();
        labels.insert(
            "agent_panel.agent".to_string(),
            req.agent.as_str().to_string(),
        );
        labels.insert("agent_panel.session_id".to_string(), session_id.clone());
        // B5-06: host-default agy resumes pin `codinghub.agy_home` to the
        // host home for later restarts.
        sync_antigravity_preserved_home_label(
            req.agent,
            Some(&state.config.user_home),
            &mut labels,
        );
        let user_home = &state.config.user_home;
        if let Some(space) = find_herdr_space_for_cwd(&state.herdr, &cwd_path, user_home).await {
            labels.insert("herdr.space".to_string(), space);
        }

        // Launch a clean interactive /bin/bash shell (identical to Ovis native terminals)
        // so foreground PID tracking, job control, and future in-place restarts work seamlessly.
        let term = state
            .herdr
            .run_terminal(RunTerminalParams {
                argv: vec!["/bin/bash".to_string()],
                cwd: cwd_path.display().to_string(),
                name: custom_name,
                env: BTreeMap::new(),
                labels,
                outlive_parent: true,
                no_parent: true,
                no_notify: true,
            })
            .await?;

        // I-077：空壳就绪等待取代裸 sleep(150ms)，注入前套 PTY 复位前缀
        wait_for_fresh_bash_ready(&state.herdr, &term.address).await;
        if let Err(err) = state
            .herdr
            .send_text(&term.address, &wrap_shell_reset_command(&cmd))
            .await
        {
            // I-077：发送失败清理刚建空壳（kill + rm），不留孤儿 bash 终端
            let _ = state.herdr.kill(&term.address).await;
            let _ = state.herdr.rm(&term.address).await;
            return Err(ApiError::internal(format!(
                "向新建空壳终端 {} 注入宿主默认启动命令失败，已清理该终端: {err}",
                term.address
            )));
        }

        if let Some(prompt) = req
            .initial_prompt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            // I-077：等 Agent 前台进程启动后再投递（至少 1500ms 缓冲，绝不 0ms 写进 bash）
            wait_for_agent_before_initial_prompt(&state.herdr, &term.address).await;
            let _ = state.herdr.send_text(&term.address, prompt).await;
        }

        let mut view = build_instance_view(&term, None);
        view.agent = Some(req.agent);
        view.session_id = Some(session_id);
        view.managed_by_panel = false;
        view.reused_shell = Some(false);
        return Ok((StatusCode::CREATED, Json(view)));
    };

    // I-076：选鉴权恢复（带 profileId）双表硬禁（Deny 绝对优先于 Allow）——
    // 命中不可用表一律 400，仅保留宿主默认鉴权「恢复会话」
    if !supports_isolated_profile_switch(req.agent) {
        return Err(ApiError::bad_request(format!(
            "平台 {} 已被单卡隔离换号/选鉴权恢复防呆双表硬禁（不可用平台）：请去掉 profileId 改用宿主默认鉴权「恢复会话」",
            req.agent
        )));
    }

    let row = state
        .db
        .get_profile(profile_id)?
        .ok_or_else(|| ApiError::not_found(format!("profile {profile_id} not found")))?;

    if row.summary.agent != req.agent {
        return Err(ApiError::bad_request(format!(
            "Profile '{}' 属于 {}，与请求的 agent {} 不匹配",
            row.summary.name, row.summary.agent, req.agent
        )));
    }

    let mut payload = decrypt_row_payload(&state, &row)?;
    let provider = provider_for(req.agent);
    if let Ok(true) =
        crate::quota::ensure_fresh_oauth_payload(&state, &row, &mut payload, false).await
    {
        let check = crate::api::profiles::check_payload_with_panel_home(
            req.agent,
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

    let host_default_target =
        profile_host_default_target(req.agent, &payload, &state.config.user_home)
            .map_err(|e| ApiError::bad_request(e.to_string()))?;
    let is_host_default = matches!(host_default_target, Some((_, true)));

    let instance_dir = state.config.instances_dir().join(&instance_name);
    let dir_existed_before = instance_dir.exists();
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
                req.agent,
                settings,
                &mut payload.model,
                &mut payload.provider_options,
            );
        }
    }
    let mut env_map = if is_host_default && req.agent == AgentKind::Antigravity {
        // I-137: host-default agy resume does not create an unused isolated dir.
        let mut env = crate::providers::antigravity::build_account_env(&state.config.user_home, true);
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

    inject_pane_launch_env(&state.config, req.agent, &mut env_map);

    let argv = if is_host_default {
        // I-137: never create an unused isolated dir, run-session.sh, or overwrite host
        // ~/.codex / ~/.claude config files; apply runtime settings cleanly via CLI flags / env.
        let mut launch_extra_args = Vec::new();
        if let Some(settings) = runtime_settings.as_ref() {
            launch_extra_args = build_host_default_runtime_cli_flags(
                &state,
                req.agent,
                &row.summary.id,
                row.summary.cached_models.as_deref(),
                settings,
                &user_extra_args,
                &mut env_map,
            );
        }
        launch_extra_args.extend(user_extra_args.iter().cloned());
        let mut resume_argv = crate::sessions::wrap_pane_launch_argv_from_config(
            &state.config,
            req.agent,
            crate::sessions::build_resume_argv_from_config(
                &state.config,
                req.agent,
                &session_id,
                req.full_access,
                &launch_extra_args,
            )
            .map_err(|e| ApiError::bad_request(e.to_string()))?,
        );
        // 092 S8 panel 路径：选鉴权（宿主默认）恢复同样接入邮局通道注入。
        apply_panel_mail_inject_to_launch(
            &state.config,
            req.agent,
            &instance_name,
            &cwd_path,
            &mut resume_argv,
            &mut env_map,
        ).await;
        resume_argv
    } else {
        inject_instance_marker(&mut env_map, &instance_dir);
        // Layer this profile's own non-secret runtime settings on top of the
        // freshly prepared isolated dir (pure-config channel: never touches
        // credential files).
        if let Some(mut settings) = runtime_settings {
            if req.agent == AgentKind::Antigravity {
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
            let ctx = crate::api::profiles::runtime_apply_context(req.agent, &payload);
            provider.apply_runtime_settings_to_isolated_dir(&instance_dir, &settings, &ctx)?;
        }
        let mut resume_argv = crate::sessions::wrap_pane_launch_argv_from_config(
            &state.config,
            req.agent,
            crate::sessions::build_resume_argv_from_config(
                &state.config,
                req.agent,
                &session_id,
                req.full_access,
                &user_extra_args,
            )
            .map_err(|e| ApiError::bad_request(e.to_string()))?,
        );
        // 092 S8 panel 路径：隔离恢复把注入合入 run-session.sh 的 export / exec 前置数据。
        apply_panel_mail_inject_to_launch(
            &state.config,
            req.agent,
            &instance_name,
            &cwd_path,
            &mut resume_argv,
            &mut env_map,
        ).await;
        let script_path = write_launch_script(&instance_dir, &cwd_path, &env_map, &resume_argv)?;
        build_shell_wrapper_argv(&script_path)
    };

    let mut labels = BTreeMap::new();
    labels.insert("agent_panel.managed".to_string(), "true".to_string());
    labels.insert(
        "agent_panel.agent".to_string(),
        req.agent.as_str().to_string(),
    );
    labels.insert("agent_panel.profile_id".to_string(), row.summary.id.clone());
    labels.insert(
        "agent_panel.profile_name".to_string(),
        row.summary.name.clone(),
    );
    labels.insert("agent_panel.session_id".to_string(), session_id.clone());
    if !is_host_default {
        labels.insert(
            "agent_panel.instance_dir".to_string(),
            instance_dir.display().to_string(),
        );
    }
    let agy_home_value = agy_home_label_value(req.agent, &host_default_target, &env_map);
    sync_antigravity_preserved_home_label(req.agent, agy_home_value.as_deref(), &mut labels);
    let user_home = &state.config.user_home;
    if let Some(space) = find_herdr_space_for_cwd(&state.herdr, &cwd_path, user_home).await {
        labels.insert("herdr.space".to_string(), space);
    }

    let term = match state
        .herdr
        .run_terminal(RunTerminalParams {
            argv,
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
            if !is_host_default && !dir_existed_before && !is_dir_in_use_by_live_process(&instance_dir) {
                let _ = std::fs::remove_dir_all(&instance_dir);
            }
            return Err(err.into());
        }
    };

    // I-137: briefly check post-launch status to catch immediate crashes / bad CLI flags
    // while gracefully tolerating mocked or unavailable `terminal.get` in unit tests.
    let fast_exit_details = if term.state.eq_ignore_ascii_case("finished") {
        state
            .herdr
            .get_terminal_details(&term.address)
            .await
            .ok()
            .or_else(|| {
                Some(crate::herdr::HerdrTerminalDetails {
                    terminal: term.clone(),
                    exit_code: None,
                    signal: None,
                    reason: None,
                })
            })
    } else {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        match state.herdr.get_terminal_details(&term.address).await {
            Ok(details) if details.terminal.state.eq_ignore_ascii_case("finished") => {
                Some(details)
            }
            _ => None,
        }
    };
    if let Some(details) = fast_exit_details {
        let screen_text = state
            .herdr
            .read_screen(&term.address, 40)
            .await
            .ok()
            .map(|r| r.text);
        let _ = state.herdr.rm(&term.address).await;
        let _ = state.db.delete_instance(&instance_name);
        if !is_host_default && !dir_existed_before && !is_dir_in_use_by_live_process(&instance_dir) {
            let _ = std::fs::remove_dir_all(&instance_dir);
        }
        return Err(ApiError::bad_request(format_fast_exit_error(
            req.agent,
            &details,
            screen_text.as_deref(),
        )));
    }

    if let Some(prompt) = req
        .initial_prompt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let _ = state.herdr.send_text(&term.address, prompt).await;
    }

    let created_at = Utc::now().to_rfc3339();
    let record = StoredInstanceRecord {
        name: instance_name,
        herdr_address: Some(term.address.clone()),
        agent: req.agent,
        profile_id: row.summary.id,
        profile_name: row.summary.name,
        cwd: cwd_path.display().to_string(),
        profile_dir: if is_host_default {
            String::new()
        } else {
            instance_dir.display().to_string()
        },
        extra_args: user_extra_args,
        created_at,
    };
    state.db.upsert_instance(&record)?;

    let view = build_instance_view(&term, Some(&record));
    Ok((StatusCode::CREATED, Json(view)))
}

pub async fn switch_instance_profile(
    State(state): State<AppState>,
    Path(target): Path<String>,
    Json(req): Json<SwitchInstanceProfileRequest>,
) -> Result<(StatusCode, Json<InstanceView>), ApiError> {
    let term = state.herdr.get_terminal(&target).await?;
    // 会话新生防撞硬门禁：目标终端正在新生中（rotating/rotating_blocked）一律拒止原壳换号
    guard_lifecycle(&term.labels, false)?;
    let db_rec = state.db.get_instance(&target)?.or_else(|| {
        term.name
            .as_deref()
            .and_then(|n| state.db.get_instance(n).ok().flatten())
    });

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

    let switch_lock = crate::quota::agent_switch_lock(agent);
    let _switch_guard = switch_lock.lock().await;

    // Sync any rotated OAuth credentials from the outgoing isolated dir back into its vault profile
    if let Some(ref prev_rec) = db_rec {
        let prev_dir = PathBuf::from(&prev_rec.profile_dir);
        if prev_dir.exists() {
            let _ = crate::quota::sync_live_oauth_back_to_profile(
                &state,
                &prev_rec.profile_id,
                agent,
                &prev_dir,
                true,
            );
        }
    }

    let mut payload = decrypt_row_payload(&state, &row)?;
    let provider = provider_for(agent);
    if let Ok(true) =
        crate::quota::ensure_fresh_oauth_payload_unlocked(&state, &row, &mut payload, false).await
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

    // B5-06: mirror launch/resume — a host-default target profile switches
    // with the host account env and runtime settings riding CLI flags (no
    // isolated-dir settings apply, no instance marker), while isolated
    // profiles keep the isolated-dir apply path. Both still materialize the
    // launch script so in-shell reuse and terminal rebuild share one shape.
    let host_default_target =
        profile_host_default_target(agent, &payload, &state.config.user_home)
            .map_err(|e| ApiError::bad_request(e.to_string()))?;
    let is_host_default = matches!(host_default_target, Some((_, true)));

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
    let mut env_map = if is_host_default && agent == AgentKind::Antigravity {
        let mut env = crate::providers::antigravity::build_account_env(&state.config.user_home, true);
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
    let agy_home_value = agy_home_label_value(agent, &host_default_target, &env_map);

    let script_path: PathBuf = if is_host_default {
        let mut launch_extra_args = Vec::new();
        if let Some(settings) = runtime_settings.as_ref() {
            launch_extra_args = build_host_default_runtime_cli_flags(
                &state,
                agent,
                &row.summary.id,
                row.summary.cached_models.as_deref(),
                settings,
                &[],
                &mut env_map,
            );
        }
        let mut argv = crate::sessions::wrap_pane_launch_argv_from_config(
            &state.config,
            agent,
            crate::sessions::build_resume_argv_from_config(
                &state.config,
                agent,
                &session_id,
                req.full_access,
                &launch_extra_args,
            )
            .map_err(|e| ApiError::bad_request(e.to_string()))?,
        );
        apply_panel_mail_inject_to_launch(
            &state.config,
            agent,
            &instance_name,
            &cwd_path,
            &mut argv,
            &mut env_map,
        )
        .await;
        write_launch_script(&instance_dir, &cwd_path, &env_map, &argv)?
    } else {
        inject_instance_marker(&mut env_map, &instance_dir);
        // Layer this profile's own non-secret runtime settings on top of the
        // freshly prepared isolated dir (pure-config channel: never touches
        // credential files).
        if let Some(mut settings) = runtime_settings {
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
            provider.apply_runtime_settings_to_isolated_dir(&instance_dir, &settings, &ctx)?;
        }
        let mut argv = crate::sessions::wrap_pane_launch_argv_from_config(
            &state.config,
            agent,
            crate::sessions::build_resume_argv_from_config(
                &state.config,
                agent,
                &session_id,
                req.full_access,
                &[],
            )
            .map_err(|e| ApiError::bad_request(e.to_string()))?,
        );
        apply_panel_mail_inject_to_launch(
            &state.config,
            agent,
            &instance_name,
            &cwd_path,
            &mut argv,
            &mut env_map,
        )
        .await;
        write_launch_script(&instance_dir, &cwd_path, &env_map, &argv)?
    };

    let can_reuse_shell = term.state.eq_ignore_ascii_case("live") && is_shell_binary(&term.argv);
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
        let cmd = format!(" bash {}", shell_quote(&script_path.display().to_string()));
        state
            .herdr
            .send_text(&target, &wrap_shell_reset_command(&cmd))
            .await?;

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
        sync_antigravity_preserved_home_label(
            agent,
            agy_home_value.as_deref(),
            &mut panel_labels,
        );
        let labeled_term = state.herdr.set_labels(&target, panel_labels).await.ok();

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
            profile_id: row.summary.id,
            profile_name: row.summary.name,
            cwd: cwd_path.display().to_string(),
            profile_dir: if is_host_default {
                String::new()
            } else {
                instance_dir.display().to_string()
            },
            extra_args: Vec::new(),
            created_at,
        };
        state.db.upsert_instance(&record)?;

        let updated_term = match labeled_term {
            Some(t) => t,
            None => state.herdr.get_terminal(&target).await.unwrap_or(term),
        };
        let mut view = build_instance_view(&updated_term, Some(&record));
        view.agent = Some(agent);
        view.profile_id = Some(record.profile_id.clone());
        view.profile_name = Some(record.profile_name.clone());
        view.profile_dir = Some(record.profile_dir.clone());
        view.managed_by_panel = true;
        view.session_id = Some(session_id);
        view.reused_shell = Some(true);
        return Ok((StatusCode::OK, Json(view)));
    }

    let mut labels = term.labels.clone();
    labels.insert("agent_panel.managed".to_string(), "true".to_string());
    labels.insert("agent_panel.agent".to_string(), agent.as_str().to_string());
    labels.insert("agent_panel.profile_id".to_string(), row.summary.id.clone());
    labels.insert(
        "agent_panel.profile_name".to_string(),
        row.summary.name.clone(),
    );
    labels.insert("agent_panel.session_id".to_string(), session_id);
    labels.insert(
        "agent_panel.instance_dir".to_string(),
        if is_host_default {
            String::new()
        } else {
            instance_dir.display().to_string()
        },
    );
    sync_antigravity_preserved_home_label(agent, agy_home_value.as_deref(), &mut labels);

    let _ = state.herdr.kill(&target).await;
    let _ = state.herdr.rm(&target).await;

    let run_argv = build_shell_wrapper_argv(&script_path);
    let new_term = state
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
        .await?;

    let created_at = Utc::now().to_rfc3339();
    let record = StoredInstanceRecord {
        name: instance_name,
        herdr_address: Some(new_term.address.clone()),
        agent,
        profile_id: row.summary.id,
        profile_name: row.summary.name,
        cwd: cwd_path.display().to_string(),
        profile_dir: if is_host_default {
            String::new()
        } else {
            instance_dir.display().to_string()
        },
        extra_args: Vec::new(),
        created_at,
    };
    state.db.upsert_instance(&record)?;

    let mut view = build_instance_view(&new_term, Some(&record));
    view.reused_shell = Some(false);
    Ok((StatusCode::OK, Json(view)))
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
    let db_rec = state.db.get_instance(&target)?.or_else(|| {
        term.name
            .as_deref()
            .and_then(|n| state.db.get_instance(n).ok().flatten())
    });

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
                    ApiError::bad_request(
                        "未能自动识别该终端的原生会话 ID，请前往「历史会话恢复」找到对应会话后点击「重启会话」",
                    )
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

    let can_reuse_shell = term.state.eq_ignore_ascii_case("live") && is_shell_binary(&term.argv);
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
        let mut view = build_instance_view(&updated_term, None);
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

    let new_term = state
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
        .await?;

    // I-077：空壳就绪等待取代裸 sleep(150ms)，注入前套 PTY 复位前缀
    wait_for_fresh_bash_ready(&state.herdr, &new_term.address).await;
    if let Err(err) = state
        .herdr
        .send_text(&new_term.address, &wrap_shell_reset_command(&cmd))
        .await
    {
        // I-077：发送失败清理刚建空壳（kill + rm），不留孤儿 bash 终端
        let _ = state.herdr.kill(&new_term.address).await;
        let _ = state.herdr.rm(&new_term.address).await;
        return Err(ApiError::internal(format!(
            "向重建空壳终端 {} 注入宿主默认启动命令失败，已清理该终端: {err}",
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
        let _ = state.herdr.kill(&new_term.address).await;
        let _ = state.herdr.rm(&new_term.address).await;
        return Err(ApiError::internal(format!(
            "重建终端后进程立即退出回退到 Shell：{snippet}"
        )));
    }

    let mut view = build_instance_view(&new_term, None);
    view.agent = Some(agent);
    view.profile_id = None;
    view.profile_name = None;
    view.profile_dir = None;
    view.managed_by_panel = false;
    view.session_id = Some(session_id);
    view.reused_shell = Some(false);
    Ok((StatusCode::OK, Json(view)))
}

pub async fn read_screen(
    State(state): State<AppState>,
    Path(target): Path<String>,
    Query(query): Query<ScreenQuery>,
) -> Result<Json<Value>, ApiError> {
    let lines = query.lines.unwrap_or(200).min(5000);
    let read_res = state.herdr.read_screen(&target, lines).await?;
    let term_res = state.herdr.get_terminal(&target).await.ok();
    let status = term_res
        .as_ref()
        .and_then(|t| t.status_word().or_else(|| Some(t.state.clone())))
        .unwrap_or_else(|| "unknown".to_string());

    Ok(Json(json!({
        "target": target,
        "text": read_res.text,
        "status": status,
        "complete": read_res.complete,
        "how": read_res.how,
        "why": read_res.why,
    })))
}

pub async fn send_text(
    State(state): State<AppState>,
    Path(target): Path<String>,
    Json(body): Json<SendTextBody>,
) -> Result<Json<Value>, ApiError> {
    if body.text.is_empty() {
        return Err(ApiError::bad_request("发送文本不能为空"));
    }
    guard_terminal_unlocked_by_target(&state, &target).await?;
    let res = state.herdr.send_text(&target, &body.text).await?;
    Ok(Json(json!({
        "ok": true,
        "status": res.get("status").cloned().unwrap_or(Value::Null),
        "turn": res.get("turn").cloned().unwrap_or(Value::Null),
    })))
}

pub async fn send_keys(
    State(state): State<AppState>,
    Path(target): Path<String>,
    Json(body): Json<SendKeysBody>,
) -> Result<Json<Value>, ApiError> {
    if body.keys.is_empty() {
        return Err(ApiError::bad_request("keys 不能为空"));
    }
    guard_terminal_unlocked_by_target(&state, &target).await?;
    state.herdr.send_keys(&target, body.keys).await?;
    Ok(Json(json!({ "ok": true })))
}

pub async fn interrupt(
    State(state): State<AppState>,
    Path(target): Path<String>,
) -> Result<Json<Value>, ApiError> {
    guard_terminal_unlocked_by_target(&state, &target).await?;
    let res = state.herdr.interrupt(&target).await?;
    Ok(Json(json!({
        "ok": true,
        "outcome": res.get("outcome").cloned().unwrap_or(Value::Null),
    })))
}

/// `POST /api/v1/instances/{target}/kill` query: `?force=true` bypasses the
/// terminal lock gate (B5-05) for emergency termination of a rotating or
/// PTY-locked terminal. Defaults to `false`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KillQuery {
    #[serde(default)]
    pub force: Option<bool>,
}

pub async fn kill(
    State(state): State<AppState>,
    Path(target): Path<String>,
    Query(query): Query<KillQuery>,
) -> Result<Json<Value>, ApiError> {
    let term_before = state.herdr.get_terminal(&target).await.ok();
    // B5-05 lock gate: without `?force=true`, a rotating/rotating_blocked or
    // PTY-locked terminal refuses termination with 409/423 +
    // `code: "terminal_locked"`. `force=true` is the admin escape hatch.
    if let Some(term) = term_before.as_ref() {
        guard_kill_terminal(term, query.force == Some(true))?;
    }
    let db_rec = state.db.get_instance(&target).ok().flatten().or_else(|| {
        term_before
            .as_ref()
            .and_then(|t| t.name.as_deref())
            .and_then(|n| state.db.get_instance(n).ok().flatten())
    });

    state.herdr.kill(&target).await?;

    // Some agents (e.g. `agy`) ignore SIGHUP/SIGTERM and get reparented to systemd/init after
    // `herdr.kill` closes the PTY. Reap any escaped child processes bound to this instance's
    // isolated profile_dir (only if no other DB record shares the same dir).
    let instances_root = state.config.instances_dir();
    let candidate_dir = db_rec
        .as_ref()
        .map(|rec| rec.profile_dir.trim())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            term_before
                .as_ref()
                .and_then(|t| t.labels.get("agent_panel.instance_dir"))
                .map(PathBuf::from)
        });
    if let Some(dir) = candidate_dir {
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
                .any(|rec| {
                    let same_target = rec.name == target
                        || rec.herdr_address.as_deref() == Some(target.as_str())
                        || term_before.as_ref().is_some_and(|t| {
                            rec.herdr_address.as_deref() == Some(t.address.as_str())
                                || t.name.as_deref() == Some(rec.name.as_str())
                        });
                    !same_target && PathBuf::from(&rec.profile_dir) == dir
                });
            if !other_ref {
                terminate_orphaned_dir_processes(&dir).await;
            }
        }
    }

    Ok(Json(json!({ "ok": true })))
}

pub async fn delete_instance(
    State(state): State<AppState>,
    Path(target): Path<String>,
    Query(query): Query<DeleteInstanceQuery>,
) -> Result<Json<Value>, ApiError> {
    match state.herdr.rm(&target).await {
        Ok(_) => {}
        Err(err) => {
            if let Some(HerdrError::Rpc { kind, message }) = err.downcast_ref::<HerdrError>() {
                if kind == "live" || message.to_ascii_lowercase().contains("still running") {
                    return Err(ApiError::conflict(format!(
                        "实例「{target}」仍在运行中，无法直接清理移除；请先点击「终止」停止进程后再清理移除"
                    )));
                }
                if kind != "not_found" {
                    return Err(ApiError::from(err));
                }
            } else {
                return Err(ApiError::from(err));
            }
        }
    }

    let removed_rec = state.db.delete_instance(&target)?;
    let mut cleaned_dir = false;
    if query.cleanup_dir.unwrap_or(true) {
        let instances_root = state.config.instances_dir();
        let candidate = match removed_rec.as_ref() {
            Some(rec) => {
                let trimmed = rec.profile_dir.trim();
                (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
            }
            None => sanitize_instance_name(&target)
                .ok()
                .map(|safe| instances_root.join(safe)),
        };
        if let Some(dir) = candidate {
            if dir.starts_with(&instances_root)
                && dir != instances_root
                && dir.exists()
                && !dir.is_symlink()
            {
                let referenced_by_other_db = state
                    .db
                    .list_instances()
                    .unwrap_or_default()
                    .iter()
                    .any(|rec| PathBuf::from(&rec.profile_dir) == dir);
                if !referenced_by_other_db && is_dir_in_use_by_live_process(&dir) {
                    // The herdr terminal is already dead/removed and no other DB record references
                    // this isolated dir; reap any escaped orphan processes (e.g. reparented `agy`).
                    terminate_orphaned_dir_processes(&dir).await;
                }
                let in_use_by_live_proc = is_dir_in_use_by_live_process(&dir);
                if referenced_by_other_db || in_use_by_live_proc {
                    tracing::warn!(
                        "skip removing isolated instance dir {} because it is still referenced (other_db={}, live_proc={})",
                        dir.display(),
                        referenced_by_other_db,
                        in_use_by_live_proc
                    );
                } else {
                    match std::fs::remove_dir_all(&dir) {
                        Ok(_) => cleaned_dir = true,
                        Err(err) => {
                            tracing::warn!(
                                "failed to remove isolated instance dir {}: {err}",
                                dir.display()
                            );
                        }
                    }
                }
            }
        }
    }

    Ok(Json(json!({
        "deleted": true,
        "target": target,
        "cleanedDir": cleaned_dir
    })))
}

pub(crate) fn is_codex_pane_launcher_token(tok: &str) -> bool {
    let base = FsPath::new(tok)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(tok);
    base.starts_with("codex-pane-launch") || base.starts_with("codex-pane-laun")
}

pub(crate) fn is_codex_pane_launcher_argv(argv: &[String]) -> bool {
    argv.first()
        .is_some_and(|a| is_codex_pane_launcher_token(a))
        || (is_shell_binary(argv)
            && argv
                .get(1)
                .is_some_and(|a| is_codex_pane_launcher_token(a)))
}

pub(crate) fn is_shell_command_wrapper(argv: &[String]) -> bool {
    is_shell_binary(argv)
        && argv.iter().skip(1).any(|a| {
            a == "-c" || a.contains("run-session.sh") || is_codex_pane_launcher_token(a)
        })
}

pub(crate) fn is_idle_shell_terminal(term: &HerdrTerminal) -> bool {
    if !term.state.eq_ignore_ascii_case("live") || !is_shell_binary(&term.argv) {
        return false;
    }
    let fg_argv = term.foreground_argv();
    if is_shell_command_wrapper(&fg_argv) {
        return false;
    }
    let fg_pid = term.foreground_pid();
    if let (Some(fp), Some(tp)) = (fg_pid, term.pid) {
        if fp == tp {
            return !is_shell_command_wrapper(&term.argv);
        }
    }
    if term.foreground.is_some() {
        return is_shell_binary(&fg_argv) || fg_argv.is_empty();
    }
    if is_shell_command_wrapper(&term.argv) {
        return false;
    }
    term.status_app().is_none() && term.agent.is_none()
}

/// I-087：重启会话后的短探活——~2.5s 窗、每 350ms 采样 `get_terminal`。
/// 前台非空闲 shell 持续存活到窗末（或 `status` 出现 idle/working/done）⇒
/// `None`（启动成功）；出现过启动（或超过 1.2s 宽限）后仍连续回到空闲 shell
/// ⇒ 读终端尾部 25 行提取报错摘要返回 `Some`，绝不静默放行秒退。
async fn probe_restarted_shell_for_immediate_exit(
    herdr: &HerdrClient,
    target: &str,
) -> Option<String> {
    let started = std::time::Instant::now();
    let window = std::time::Duration::from_millis(2500);
    let interval = std::time::Duration::from_millis(350);
    let idle_grace = std::time::Duration::from_millis(1200);
    let mut saw_agent_foreground = false;
    let mut consecutive_idle = 0usize;
    while started.elapsed() < window {
        match herdr.get_terminal(target).await {
            Ok(probe) => {
                let status_word = probe
                    .status_word()
                    .map(|s| s.to_ascii_lowercase())
                    .unwrap_or_default();
                let back_at_idle_shell =
                    is_idle_shell_terminal(&probe) && probe.status.is_none();
                if back_at_idle_shell {
                    consecutive_idle += 1;
                    if (saw_agent_foreground || started.elapsed() >= idle_grace)
                        && consecutive_idle >= 2
                    {
                        let screen = herdr
                            .read_screen(target, 25)
                            .await
                            .map(|res| res.text)
                            .unwrap_or_default();
                        return Some(extract_shell_failure_snippet(&screen));
                    }
                } else {
                    consecutive_idle = 0;
                    saw_agent_foreground = true;
                    if matches!(status_word.as_str(), "idle" | "working" | "done") {
                        return None;
                    }
                }
            }
            Err(_) => {
                // 采样失败不判定成败：保持窗口语义（全窗失败 ⇒ 与现状一致放行）
                consecutive_idle = 0;
            }
        }
        tokio::time::sleep(interval).await;
    }
    None
}

/// I-087：从终端屏幕文本提取进程秒退的简明报错摘要——剥 ANSI 控制符后，
/// 取最后 5 行非空且非纯 bash 提示符的行，`|` 拼为单行。
fn extract_shell_failure_snippet(screen_text: &str) -> String {
    let plain = strip_ansi_escape_sequences(screen_text);
    let mut kept: Vec<&str> = Vec::new();
    for line in plain.lines().rev() {
        if kept.len() >= 5 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() || is_bare_shell_prompt(trimmed) {
            continue;
        }
        kept.push(trimmed);
    }
    kept.reverse();
    kept.join(" | ")
}

/// 剥除 ANSI 转义序列：CSI（`ESC [ ... 终字节 @-~`）、OSC（`ESC ] ... BEL/ST`）
/// 及两字符短转义（如 `ESC ( B`）。
fn strip_ansi_escape_sequences(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match chars.peek() {
            Some('[') => {
                chars.next();
                while let Some(n) = chars.next() {
                    if ('@'..='~').contains(&n) {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                while let Some(n) = chars.next() {
                    if n == '\x07' {
                        break;
                    }
                    if n == '\x1b' {
                        if chars.peek() == Some(&'\\') {
                            chars.next();
                        }
                        break;
                    }
                }
            }
            _ => {
                chars.next();
            }
        }
    }
    out
}

/// 纯 bash 提示符判定：`user@host:~/path$`、`root@srv:/#`、`$`、`#`、
/// `(venv) user@host$` 等只有提示符没有输入内容的行。
fn is_bare_shell_prompt(line: &str) -> bool {
    let trimmed = line.trim();
    let Some(last) = trimmed.chars().last() else {
        return true;
    };
    if last != '$' && last != '#' {
        return false;
    }
    let stem = trimmed[..trimmed.len() - 1].trim_end();
    if stem.is_empty() {
        return true;
    }
    stem.chars()
        .all(|c| c.is_alphanumeric() || " @.:/~_-=[]()".contains(c))
        && stem.chars().filter(|c| !c.is_whitespace()).count() <= 64
}

fn resolve_terminal_agent(
    term: &HerdrTerminal,
    db_rec: Option<&StoredInstanceRecord>,
) -> Option<AgentKind> {
    if is_idle_shell_terminal(term) {
        return None;
    }
    infer_agent_from_argv(&term.foreground_argv())
        .or_else(|| infer_agent_from_argv(&term.argv))
        .or_else(|| term.status_app().and_then(|s| AgentKind::from_str(s).ok()))
        .or_else(|| {
            term.agent
                .as_deref()
                .and_then(|s| AgentKind::from_str(s).ok())
        })
        .or_else(|| db_rec.map(|r| r.agent))
        .or_else(|| {
            term.labels
                .get("agent_panel.agent")
                .and_then(|s| AgentKind::from_str(s).ok())
        })
}

fn resolve_terminal_session_id(term: &HerdrTerminal, agent: AgentKind) -> Option<String> {
    if is_idle_shell_terminal(term) {
        return None;
    }
    crate::sessions::extract_session_id_from_argv(agent, &term.foreground_argv())
        .or_else(|| crate::sessions::extract_session_id_from_argv(agent, &term.argv))
        .or_else(|| {
            let label_agent_matches = term
                .labels
                .get("agent_panel.agent")
                .and_then(|s| AgentKind::from_str(s).ok())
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

fn home_path_from_proc_environ_bytes(raw_environ: &[u8]) -> Option<PathBuf> {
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
fn read_home_from_proc_environ(proc_root: &FsPath, pid: u32) -> Option<PathBuf> {
    let raw = std::fs::read(proc_root.join(pid.to_string()).join("environ")).ok()?;
    home_path_from_proc_environ_bytes(&raw)
}

fn proc_environ_value_from_bytes(raw: &[u8], key: &str) -> Option<String> {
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

fn read_proc_environ_value(proc_root: &FsPath, pid: u32, key: &str) -> Option<String> {
    let raw = std::fs::read(proc_root.join(pid.to_string()).join("environ")).ok()?;
    proc_environ_value_from_bytes(&raw, key)
}

/// Host account dirs per zero-copy agent (normalized comparison roots).
fn zero_copy_host_dirs(user_home: &FsPath, agent: AgentKind) -> Vec<PathBuf> {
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
fn zero_copy_restart_env(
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
fn zero_copy_account_env_key(agent: AgentKind) -> Option<&'static str> {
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
fn restart_account_dir_from_proc(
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
fn resolve_restart_preserved_account_env(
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

fn verify_profile_dir_matches_live_process(term: &HerdrTerminal, profile_dir: &str) -> bool {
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

fn find_live_pids_using_dir(dir: &FsPath) -> Vec<u32> {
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

async fn terminate_orphaned_dir_processes(dir: &FsPath) {
    #[cfg(target_os = "linux")]
    {
        let pids = find_live_pids_using_dir(dir);
        if pids.is_empty() {
            return;
        }
        tracing::info!(
            "reaping {} orphaned process(es) bound to isolated dir {}: {:?}",
            pids.len(),
            dir.display(),
            pids
        );
        for &pid in &pids {
            let _ = tokio::process::Command::new("kill")
                .args(["-TERM", &pid.to_string()])
                .output()
                .await;
        }
        for _ in 0..10 {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            if find_live_pids_using_dir(dir).is_empty() {
                return;
            }
        }
        for pid in find_live_pids_using_dir(dir) {
            let _ = tokio::process::Command::new("kill")
                .args(["-KILL", &pid.to_string()])
                .output()
                .await;
        }
        for _ in 0..5 {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            if find_live_pids_using_dir(dir).is_empty() {
                return;
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = dir;
    }
}

async fn find_other_live_terminal_running_session(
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
            let db_rec = term
                .name
                .as_ref()
                .and_then(|n| by_name.get(n))
                .or_else(|| by_addr.get(&term.address));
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

fn is_terminal_binding_valid(
    term: &HerdrTerminal,
    db_rec: Option<&StoredInstanceRecord>,
    agent: Option<AgentKind>,
) -> bool {
    !is_idle_shell_terminal(term)
        && db_rec.map_or(true, |rec| {
            agent.map_or(true, |ag| ag == rec.agent)
                && verify_profile_dir_matches_live_process(term, &rec.profile_dir)
        })
        && term
            .labels
            .get("agent_panel.agent")
            .and_then(|s| AgentKind::from_str(s).ok())
            .map_or(true, |lbl_ag| agent.map_or(true, |ag| ag == lbl_ag))
}

fn build_instance_view(
    term: &HerdrTerminal,
    db_rec: Option<&StoredInstanceRecord>,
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
        effective_db
            .map(|r| r.profile_name.clone())
            .or_else(|| labels.get("agent_panel.profile_name").cloned())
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

fn infer_agent_from_argv(argv: &[String]) -> Option<AgentKind> {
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

pub(crate) fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn is_valid_env_key(key: &str) -> bool {
    let mut chars = key.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

pub(crate) fn write_launch_script(
    instance_dir: &FsPath,
    cwd: &FsPath,
    env_map: &HashMap<String, String>,
    argv: &[String],
) -> Result<PathBuf> {
    if argv.is_empty() {
        bail!("launch command argv cannot be empty");
    }
    std::fs::create_dir_all(instance_dir)?;

    let mut lines = Vec::with_capacity(env_map.len() + 4);
    lines.push("#!/usr/bin/env bash".to_string());
    // B5-06: the launch-script `unset` header and the host-default shell
    // command's `env -u` list share the single STRIP_ENV_KEYS table so the
    // two can never drift apart.
    lines.push(format!("unset {}", STRIP_ENV_KEYS.join(" ")));

    let mut keys: Vec<&String> = env_map.keys().filter(|k| is_valid_env_key(k)).collect();
    keys.sort();

    for key in keys {
        let value = &env_map[key];
        if value.is_empty() {
            lines.push(format!("unset {key}"));
        } else {
            lines.push(format!("export {key}={}", shell_quote(value)));
        }
    }

    lines.push(format!(
        "cd {} || exit 1",
        shell_quote(&cwd.display().to_string())
    ));
    let cmd_line = argv
        .iter()
        .map(|arg| shell_quote(arg))
        .collect::<Vec<_>>()
        .join(" ");
    lines.push(format!("exec {cmd_line}"));

    let mut script = lines.join("\n");
    script.push('\n');

    let script_path = instance_dir.join("run-session.sh");
    crate::backup::atomic_write_file(&script_path, script.as_bytes(), true)?;
    Ok(script_path)
}

fn build_shell_wrapper_argv(script_path: &FsPath) -> Vec<String> {
    vec![
        "/bin/bash".to_string(),
        "-c".to_string(),
        format!(
            "bash {}; exec /bin/bash",
            shell_quote(&script_path.display().to_string())
        ),
    ]
}

#[allow(dead_code)]
pub(crate) fn build_host_default_shell_cmd(
    user_home: &FsPath,
    cwd: &FsPath,
    argv: &[String],
) -> String {
    build_host_default_shell_cmd_with_env(user_home, cwd, &[], argv)
}

/// Single source of truth for env keys stripped from inherited environments:
/// used by `write_launch_script` (`unset …`) and by the host-default shell
/// command builders (`env -u …`). Covers every agent's account-dir vars,
/// API keys, shim bypasses and the agy file-token/disable-update switches.
const STRIP_ENV_KEYS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_MODEL",
    "OPENAI_API_KEY",
    "XAI_API_KEY",
    "GEMINI_API_KEY",
    "GEMINI_API_BASE_URL",
    "GOOGLE_GEMINI_BASE_URL",
    "CLAUDE_CONFIG_DIR",
    "CODEX_HOME",
    "GROK_HOME",
    "GEMINI_CLI_HOME",
    "ANTIGRAVITY_CONFIG_DIR",
    "ZCODE_DATA_BASE_DIR",
    "ZCODE_HOME",
    "ZCODE_CREDENTIALS_FILE",
    "ZCODE_CREDENTIAL_SECRET_FILE",
    "ZCODE_PERSONAL_PROVIDER_CONFIG_FILE",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "DBUS_SESSION_BUS_ADDRESS",
    // I-077：补剥漏掉的隔离环境变量（Pi/OMP/Kimi/Agy/面板托管标记/第三方卡）
    "PI_CODING_AGENT_DIR",
    "OMP_AGENT_DIR",
    "OMP_CODING_AGENT_DIR",
    "KIMI_CODE_HOME",
    "AGENT_PANEL_INSTANCE_DIR",
    "AGY_SHIM_BYPASS",
    // D-017：四平台薄 shim 逃生阀，宿主默认壳必须同步剥除
    "CLAUDE_SHIM_BYPASS",
    "CODEX_SHIM_BYPASS",
    "KIMI_SHIM_BYPASS",
    "GROK_SHIM_BYPASS",
    "AGY_CLI_FORCE_FILE_TOKEN_STORAGE",
    // I-188：宿主默认 agy 不得继承隔离态禁更新开关
    "AGY_CLI_DISABLE_AUTO_UPDATE",
    "KIMI_API_KEY",
    "DEEPSEEK_API_KEY",
    "OPENAI_BASE_URL",
];

pub(crate) fn build_host_default_shell_cmd_with_env(
    user_home: &FsPath,
    cwd: &FsPath,
    extra_env: &[(String, String)],
    argv: &[String],
) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(
        STRIP_ENV_KEYS.len() * 2 + extra_env.len() * 2 + argv.len() + 2,
    );
    parts.push("env".to_string());
    for key in STRIP_ENV_KEYS {
        parts.push("-u".to_string());
        parts.push((*key).to_string());
    }
    // GNU env 只在首个 NAME=VALUE 之前识别 `-u`；空值 extra_env 必须与
    // STRIP_ENV_KEYS 一起前置，否则会被当成要执行的命令（127）。
    let mut assignments: Vec<(&str, &str)> = Vec::new();
    for (key, value) in extra_env {
        if !is_valid_env_key(key) {
            continue;
        }
        if value.is_empty() {
            parts.push("-u".to_string());
            parts.push(key.clone());
        } else {
            assignments.push((key.as_str(), value.as_str()));
        }
    }
    parts.push(format!(
        "HOME={}",
        shell_quote(&user_home.display().to_string())
    ));
    for (key, value) in assignments {
        parts.push(format!("{key}={}", shell_quote(value)));
    }
    for arg in argv {
        parts.push(shell_quote(arg));
    }
    format!(
        "cd {} && {}",
        shell_quote(&cwd.display().to_string()),
        parts.join(" ")
    )
}

fn build_host_default_shell_cmd_with_env_inner(
    user_home: &FsPath,
    home_override: Option<&FsPath>,
    skip_strip_keys: &[&str],
    raw_env_keys: &[&str],
    cwd: &FsPath,
    extra_env: &[(String, String)],
    argv: &[String],
) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(
        STRIP_ENV_KEYS.len() * 2 + extra_env.len() * 2 + argv.len() + 2,
    );
    parts.push("env".to_string());
    for key in STRIP_ENV_KEYS {
        if skip_strip_keys.contains(key) {
            continue;
        }
        parts.push("-u".to_string());
        parts.push((*key).to_string());
    }
    // GNU env 只在首个 NAME=VALUE 之前识别 `-u`；空值 extra_env 必须与
    // STRIP_ENV_KEYS 一起前置，否则会被当成要执行的命令（127）。
    let mut assignments: Vec<(&str, &str)> = Vec::new();
    for (key, value) in extra_env {
        if !is_valid_env_key(key) {
            continue;
        }
        // 重启保号分支由 home_override 统一输出唯一 HOME，忽略 extra_env 中的 HOME。
        if home_override.is_some() && key == "HOME" {
            continue;
        }
        if value.is_empty() {
            parts.push("-u".to_string());
            parts.push(key.clone());
        } else {
            assignments.push((key.as_str(), value.as_str()));
        }
    }
    parts.push(format!(
        "HOME={}",
        shell_quote(&home_override.unwrap_or(user_home).display().to_string())
    ));
    for (key, value) in assignments {
        if key == "DBUS_SESSION_BUS_ADDRESS" {
            // B5-06: always double-quote the bus address so empty/spacey
            // values can never produce an illegal shell statement.
            parts.push(format!("{key}={}", shell_double_quote(value)));
        } else if raw_env_keys.contains(&key) {
            parts.push(format!("{key}={value}"));
        } else {
            parts.push(format!("{key}={}", shell_quote(value)));
        }
    }
    for arg in argv {
        parts.push(shell_quote(arg));
    }
    format!(
        "cd {} && {}",
        shell_quote(&cwd.display().to_string()),
        parts.join(" ")
    )
}

/// I-234：宿主默认重启/恢复命令统一入口（不改 `build_host_default_shell_cmd_with_env`
/// 本体，保持其静态锚点零变化）。仅当 `agent == AgentKind::Antigravity` 且宿主机存在
/// `antigravity-oauth-token` 时跳过剥除并显式注入 `AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1`；
/// 其余情形与 `build_host_default_shell_cmd_with_env` 逐字一致。
fn build_host_default_shell_cmd_for_agent(
    user_home: &FsPath,
    agent: AgentKind,
    cwd: &FsPath,
    extra_env: &[(String, String)],
    argv: &[String],
) -> String {
    if agent == AgentKind::Antigravity
        && crate::providers::antigravity::has_host_file_token(user_home)
    {
        let mut effective_env: Vec<(String, String)> = extra_env
            .iter()
            .filter(|(k, _)| k != "AGY_CLI_FORCE_FILE_TOKEN_STORAGE")
            .cloned()
            .collect();
        effective_env.push((
            "AGY_CLI_FORCE_FILE_TOKEN_STORAGE".to_string(),
            "1".to_string(),
        ));
        return build_host_default_shell_cmd_with_env_inner(
            user_home,
            None,
            &["AGY_CLI_FORCE_FILE_TOKEN_STORAGE"],
            &["AGY_CLI_FORCE_FILE_TOKEN_STORAGE"],
            cwd,
            &effective_env,
            argv,
        );
    }
    build_host_default_shell_cmd_with_env(user_home, cwd, extra_env, argv)
}

/// I-188：无 profile 的宿主默认恢复/重启走 shell 命令路径时，对 Antigravity
/// 显式剥离 ssh 会话变量（空值 extra_env 由 build_host_default_shell_cmd_with_env
/// 统一前置为 `env -u`）。
///
/// 核对结论：herdr `RunTerminalParams.env` 是 BTreeMap 叠加语义（key=value，无 unset
/// 表达），`env_to_btree` 只做容器转换；因此 `launch_instance` 与带 profile 的宿主
/// 默认 resume 直接 `run_terminal` 时无法剥离父进程 SSH_*。为不改变 argv 的 agent
/// 识别，SSH 剥离只落在本 shell 命令路径（restart / 无 profile resume）。
fn append_antigravity_host_default_ssh_strip(agent: AgentKind, env: &mut Vec<(String, String)>) {
    if agent != AgentKind::Antigravity {
        return;
    }
    for key in ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"] {
        if !env.iter().any(|(existing, _)| existing == key) {
            env.push((key.to_string(), String::new()));
        }
    }
}

async fn find_herdr_space_for_cwd(
    herdr: &HerdrClient,
    cwd: &FsPath,
    user_home: &FsPath,
) -> Option<String> {
    let target_norm = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    if let Ok(terminals) = herdr.list_terminals(true).await {
        for t in terminals {
            if !t.state.eq_ignore_ascii_case("live") {
                continue;
            }
            let Some(space) = t
                .labels
                .get("herdr.space")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            if t.cwd.trim().is_empty() {
                continue;
            }
            let t_path = PathBuf::from(t.cwd.trim());
            let t_norm = std::fs::canonicalize(&t_path).unwrap_or(t_path);
            if t_norm == target_norm {
                return Some(space.to_string());
            }
        }
    }
    // I-077 回落：无活终端命中时读总台在管项目记录表（~/.config/codinghub/projects.json，
    // 缺席时回落 legacy ~/.config/multi-cli/projects.json，与 sessions::read_active_project_dirs
    // 同一解析顺序），cwd 命中已登记项目路径则返回其目录名作为 herdr.space，保留项目分栏。
    let project_dirs = crate::sessions::read_active_project_dirs(user_home);
    for proj in project_dirs {
        if target_norm == proj || target_norm.starts_with(&proj) {
            if let Some(name) = proj.file_name() {
                return Some(name.to_string_lossy().to_string());
            }
        }
    }
    None
}

async fn enrich_live_terminals(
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

#[cfg(target_os = "linux")]
fn find_descendant_pids_in_proc(proc_root: &FsPath, root_pid: u32) -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir(proc_root) else {
        return Vec::new();
    };
    let self_pid = std::process::id();
    let mut children_by_ppid: HashMap<u32, Vec<u32>> = HashMap::new();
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
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        // Format: "<pid> (<comm>) <state> <ppid> ..."
        let Some(rparen) = stat.rfind(')') else {
            continue;
        };
        let rest = stat[rparen + 1..].trim_start();
        let mut fields = rest.split_whitespace();
        let _state = fields.next();
        if let Some(ppid_str) = fields.next() {
            if let Ok(ppid) = ppid_str.parse::<u32>() {
                children_by_ppid.entry(ppid).or_default().push(pid);
            }
        }
    }

    let mut result = Vec::new();
    let mut stack = vec![root_pid];
    while let Some(curr) = stack.pop() {
        if let Some(kids) = children_by_ppid.get(&curr) {
            for &kid in kids {
                if !result.contains(&kid) {
                    result.push(kid);
                    stack.push(kid);
                }
            }
        }
    }
    // Deepest descendants first so leaf agent processes get signaled before wrappers
    result.reverse();
    result
}

#[cfg(target_os = "linux")]
fn collect_agent_pids_to_stop_in_proc(proc_root: &FsPath, term: &HerdrTerminal) -> Vec<u32> {
    let self_pid = std::process::id();
    let mut pids = Vec::new();
    let fg_argv = term.foreground_argv();

    if let Some(fg_pid) = term.foreground_pid() {
        if fg_pid > 1 && fg_pid != self_pid {
            if is_codex_pane_launcher_argv(&fg_argv) {
                for kid in find_descendant_pids_in_proc(proc_root, fg_pid) {
                    if !pids.contains(&kid) {
                        pids.push(kid);
                    }
                }
                if pids.is_empty() && term.pid != Some(fg_pid) {
                    pids.push(fg_pid);
                }
            } else if !is_shell_binary(&fg_argv) {
                pids.push(fg_pid);
            } else if is_shell_command_wrapper(&fg_argv) || term.pid == Some(fg_pid) {
                // Non-interactive `bash -c "bash '.../run-session.sh'; exec /bin/bash"` keeps
                // the child agent (e.g. `agy`) in the same pgrp as the wrapper bash, so
                // herdr reports foreground.pid == wrapper bash pid. Signal the descendant
                // child processes (NOT the wrapper shell itself) so `bash -c` advances to
                // `exec /bin/bash` cleanly without killing the terminal shell!
                for kid in find_descendant_pids_in_proc(proc_root, fg_pid) {
                    if !pids.contains(&kid) {
                        pids.push(kid);
                    }
                }
            }
        }
    }
    if pids.is_empty() {
        if let Some(shell_pid) = term.pid {
            if shell_pid > 1 && shell_pid != self_pid {
                for kid in find_descendant_pids_in_proc(proc_root, shell_pid) {
                    if !pids.contains(&kid) {
                        pids.push(kid);
                    }
                }
            }
        }
    }
    pids
}

#[cfg(target_os = "linux")]
fn collect_agent_pids_to_stop(term: &HerdrTerminal) -> Vec<u32> {
    collect_agent_pids_to_stop_in_proc(FsPath::new("/proc"), term)
}

// I-059 / 阶段 045 S2：宿主 shell PTY 彻底复位序列（与 scripts/rotate.mjs 对齐）——
// 关闭 SGR/X10/Any-Event 鼠标上报、焦点上报、bracketed paste、Kitty keyboard
// protocol（清零 + 弹栈）、modifyOtherKeys、备屏并恢复光标，消灭 TUI 被强停
// 回壳后残留在 bash 命令行的脏终端模式。
#[cfg(target_os = "linux")]
const SHELL_PTY_RESET_SEQ: &str = "\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?1004l\x1b[?2004l\x1b[=0;1u\x1b[<99u\x1b[>4;0m\x1b[?1049l\x1b[?25h";
// 同一序列的纯 ASCII printf 参数形态：`\\033` 字面量交由 bash 内 printf 解释成 ESC，
// 经 terminal.send 通道传输时零裸 0x1B 字节。
const SHELL_RESET_PRINTF_ARG: &str = "\\033[?1000l\\033[?1002l\\033[?1003l\\033[?1006l\\033[?1004l\\033[?2004l\\033[=0;1u\\033[<99u\\033[>4;0m\\033[?1049l\\033[?25h";

/// 给待发送的 shell 命令包一层 PTY 复位前缀：前导空格防进 `~/.bash_history`，
/// `;`（而非 `&&`）串联，复位失败也不阻断正文；正文 `trim_start` 后前导空格
/// 由 printf 前缀统一提供。
pub(crate) fn wrap_shell_reset_command(cmd: &str) -> String {
    format!(" printf '{SHELL_RESET_PRINTF_ARG}' ; {}", cmd.trim_start())
}

// I-077：新建空壳 bash 的就绪/投递等待参数——轮询间隔、就绪上限超时，以及带
// initial_prompt 时等 Agent 进程启动的最小缓冲与放弃上限。
const FRESH_BASH_READY_TIMEOUT_MS: u64 = 2000;
const FRESH_BASH_READY_POLL_MS: u64 = 50;
const INITIAL_PROMPT_MIN_WAIT_MS: u64 = 1500;
const INITIAL_PROMPT_MAX_WAIT_MS: u64 = 5000;
const INITIAL_PROMPT_POLL_MS: u64 = 100;

/// I-077：新建 bash 空壳是否已就绪可安全注入启动命令——PTY 子进程已 spawn
/// （pid 就绪）、state 为 live，且前台仍是空闲 shell（或尚无前台）；前台已是
/// Agent/启动包装器进程则空壳已被占用，不再视为可注入态。
fn fresh_bash_shell_ready(term: &HerdrTerminal) -> bool {
    if !term.state.eq_ignore_ascii_case("live") {
        return false;
    }
    if term.pid.is_none() {
        return false;
    }
    let fg_argv = term.foreground_argv();
    if is_shell_command_wrapper(&fg_argv) || (!fg_argv.is_empty() && !is_shell_binary(&fg_argv)) {
        return false;
    }
    true
}

/// I-077：initial_prompt 投递安全判据——前台已出现 Agent（或其启动包装器）
/// 进程；纯空闲 bash（含登录前缀）不算。
fn fresh_shell_has_agent_in_foreground(term: &HerdrTerminal) -> bool {
    let fg_argv = term.foreground_argv();
    if fg_argv.is_empty() {
        return false;
    }
    is_shell_command_wrapper(&fg_argv) || !is_shell_binary(&fg_argv)
}

/// I-077：取代裸 `sleep(150ms)` 的空壳就绪等待——轮询 herdr 终端直到新 bash
/// 可安全注入命令（带上限超时；超时后照常尝试注入，由发送失败清理兜底）。
async fn wait_for_fresh_bash_ready(herdr: &HerdrClient, address: &str) {
    let deadline =
        tokio::time::Instant::now() + std::time::Duration::from_millis(FRESH_BASH_READY_TIMEOUT_MS);
    while tokio::time::Instant::now() < deadline {
        if let Ok(term) = herdr.get_terminal(address).await {
            if fresh_bash_shell_ready(&term) {
                return;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(FRESH_BASH_READY_POLL_MS)).await;
    }
}

/// I-077：带 initial_prompt 时等 Agent 前台进程启动后再投递；无论如何至少
/// 缓冲 1500ms，绝不 0ms 写进 bash；到上限仍未检测到 Agent 则照常投递（发送
/// 失败由调用方兜底）。
async fn wait_for_agent_before_initial_prompt(herdr: &HerdrClient, address: &str) {
    let start = tokio::time::Instant::now();
    let min_wait = std::time::Duration::from_millis(INITIAL_PROMPT_MIN_WAIT_MS);
    let max_wait = std::time::Duration::from_millis(INITIAL_PROMPT_MAX_WAIT_MS);
    loop {
        let elapsed = start.elapsed();
        if elapsed >= max_wait {
            return;
        }
        let agent_started = herdr
            .get_terminal(address)
            .await
            .map(|t| fresh_shell_has_agent_in_foreground(&t))
            .unwrap_or(false);
        if agent_started && elapsed >= min_wait {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(INITIAL_PROMPT_POLL_MS)).await;
    }
}

/// 停掉前台 Agent 回壳后对终端 PTY 做彻底复位：向 PTY slave `/proc/{pid}/fd/1`
/// 直写 `SHELL_PTY_RESET_SEQ`，写成功再对 shell 发 `SIGINT`（令 bash readline
/// 丢弃缓冲脏字），全程绝不用 -TERM/-KILL。pid 缺失 / 为 1 / 等于自身 /
/// `/proc` 路径打不开（如 pid 已不存在）一律瞬间零副作用跳过；非 Linux 整体 no-op。
#[cfg(target_os = "linux")]
async fn reset_shell_pty_after_stop(shell_pid: Option<u32>) {
    let pid = match shell_pid {
        Some(pid) if pid > 1 && pid != std::process::id() => pid,
        _ => return,
    };
    // cargo test 夹具 pid 可能与真实进程撞号：测试构建下零真实副作用（生产构建不受影响）
    if cfg!(test) {
        return;
    }
    let mut pty = match tokio::fs::OpenOptions::new()
        .write(true)
        .open(format!("/proc/{pid}/fd/1"))
        .await
    {
        Ok(pty) => pty,
        Err(_) => return,
    };
    if pty.write_all(SHELL_PTY_RESET_SEQ.as_bytes()).await.is_err() {
        return;
    }
    if std::process::Command::new("/bin/kill")
        .args(["-INT", &pid.to_string()])
        .status()
        .is_err()
    {
        let _ = std::process::Command::new("/usr/bin/kill")
            .args(["-INT", &pid.to_string()])
            .status();
    }
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
}

#[cfg(not(target_os = "linux"))]
async fn reset_shell_pty_after_stop(_shell_pid: Option<u32>) {}

async fn stop_foreground_agent_in_shell(
    herdr: &HerdrClient,
    target: &str,
    term: &HerdrTerminal,
) -> Result<(), ApiError> {
    let _ = herdr.interrupt(target).await;

    #[cfg(target_os = "linux")]
    let initial_pids = collect_agent_pids_to_stop(term);
    #[cfg(target_os = "linux")]
    for &pid in &initial_pids {
        let proc_path = PathBuf::from(format!("/proc/{pid}"));
        if proc_path.exists() {
            let _ = tokio::process::Command::new("kill")
                .args(["-TERM", &pid.to_string()])
                .output()
                .await;
        }
    }

    for attempt in 1..=15 {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        if let Ok(g) = herdr.get_terminal(target).await {
            let fg_argv = g.foreground_argv();
            let fg_pid = g.foreground_pid();
            let running_launcher =
                is_shell_command_wrapper(&fg_argv) || is_codex_pane_launcher_argv(&fg_argv);
            let returned_to_shell = if running_launcher {
                false
            } else if let (Some(fp), Some(tp)) = (fg_pid, g.pid) {
                fp == tp && (is_shell_binary(&fg_argv) || fg_argv.is_empty())
            } else {
                is_shell_binary(&fg_argv) || fg_argv.is_empty()
            };
            if returned_to_shell {
                return Ok(());
            }
        }
        if attempt == 5 {
            let _ = herdr.send_keys(target, vec!["ctrl+c".to_string()]).await;
        }
        if attempt == 10 {
            #[cfg(target_os = "linux")]
            {
                let mut kill_pids = initial_pids.clone();
                for p in collect_agent_pids_to_stop(term) {
                    if !kill_pids.contains(&p) {
                        kill_pids.push(p);
                    }
                }
                for pid in kill_pids {
                    let proc_path = PathBuf::from(format!("/proc/{pid}"));
                    if proc_path.exists() {
                        let _ = tokio::process::Command::new("kill")
                            .args(["-KILL", &pid.to_string()])
                            .output()
                            .await;
                    }
                }
            }
        }
    }

    Err(ApiError::conflict(format!(
        "未能及时停止终端「{target}」内的前台 Agent 进程，已中止操作以避免把启动命令误输入对话框，请稍后重试或手动停止原进程"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;
    use crate::crypto::CryptoService;
    use crate::db::Db;
    use crate::models::ProfileSummary;
    use crate::oauth::OAuthManager;
    use std::fs;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use tempfile::tempdir;
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::net::UnixListener;

    #[test]
    fn is_shell_binary_detects_common_shells_and_login_prefixes() {
        assert!(is_shell_binary(&["/bin/bash".into()]));
        assert!(is_shell_binary(&["bash".into(), "-i".into()]));
        assert!(is_shell_binary(&["-bash".into()]));
        assert!(is_shell_binary(&["/usr/bin/zsh".into()]));
        assert!(is_shell_binary(&["/usr/local/bin/-ZSH".into()]));
        assert!(is_shell_binary(&["/bin/sh".into()]));
        assert!(is_shell_binary(&["fish".into()]));
        assert!(is_shell_binary(&["dash".into()]));
        assert!(is_shell_binary(&["ash".into()]));

        assert!(!is_shell_binary(&[]));
        assert!(!is_shell_binary(&["claude".into()]));
        assert!(!is_shell_binary(&[
            "/usr/bin/agy".into(),
            "--conversation".into(),
            "c1".into()
        ]));
        assert!(!is_shell_binary(&["bashful".into()]));
    }

    #[test]
    fn shell_quote_escapes_single_quotes_and_special_chars() {
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("simple"), "'simple'");
        assert_eq!(shell_quote("it's a 'test'"), "'it'\\''s a '\\''test'\\'''");
        assert_eq!(shell_quote("/tmp/my dir/$HOME"), "'/tmp/my dir/$HOME'");
        // I-223 / C297：agy `--settings '{"model":"..."}'` 逐字安全单引号，JSON 双引号与空格不被 shell 破坏。
        assert_eq!(shell_quote("--settings"), "'--settings'");
        assert_eq!(
            shell_quote("{\"model\":\"Gemini 4 Hydrogen (Low)\"}"),
            "'{\"model\":\"Gemini 4 Hydrogen (Low)\"}'"
        );
    }

    #[test]
    fn write_launch_script_generates_safe_0600_script() {
        let tmp = tempdir().unwrap();
        let inst_dir = tmp.path().join("nested").join("inst-1");
        let cwd = tmp.path().join("work dir");
        fs::create_dir_all(&cwd).unwrap();

        let mut env_map = HashMap::new();
        env_map.insert("DBUS_SESSION_BUS_ADDRESS".into(), "".into());
        env_map.insert("ANTHROPIC_API_KEY".into(), "sk-ant-'secret'".into());
        env_map.insert("Z_OPT".into(), "val with space".into());
        env_map.insert("1BAD_KEY".into(), "ignored".into());
        env_map.insert("BAD-KEY".into(), "ignored".into());
        env_map.insert("BAD=KEY".into(), "ignored".into());
        env_map.insert("".into(), "ignored".into());

        let argv = vec![
            "agy".into(),
            "--conversation".into(),
            "conv-123".into(),
            "arg'quote".into(),
        ];

        let script_path = write_launch_script(&inst_dir, &cwd, &env_map, &argv).unwrap();
        assert_eq!(script_path, inst_dir.join("run-session.sh"));
        assert!(script_path.exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&script_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let content = fs::read_to_string(&script_path).unwrap();
        let expected_cd = format!("cd '{}' || exit 1", cwd.display());
        let expected_unset = format!("unset {}", STRIP_ENV_KEYS.join(" "));
        let expected_lines = vec![
            "#!/usr/bin/env bash",
            expected_unset.as_str(),
            "export ANTHROPIC_API_KEY='sk-ant-'\\''secret'\\'''",
            "unset DBUS_SESSION_BUS_ADDRESS",
            "export Z_OPT='val with space'",
            expected_cd.as_str(),
            "exec 'agy' '--conversation' 'conv-123' 'arg'\\''quote'",
        ];
        assert_eq!(content, format!("{}\n", expected_lines.join("\n")));
        assert!(!content.contains("1BAD_KEY"));
        assert!(!content.contains("BAD-KEY"));
        assert!(!content.contains("BAD=KEY"));
    }

    #[test]
    fn is_idle_shell_and_env_matching_guards_work() {
        let idle_term = HerdrTerminal {
            address: "t42".into(),
            name: None,
            labels: BTreeMap::from([
                ("agent_panel.managed".into(), "true".into()),
                ("agent_panel.agent".into(), "antigravity".into()),
                ("agent_panel.session_id".into(), "1f64de13".into()),
            ]),
            argv: vec!["/bin/bash".into()],
            agent: None,
            cwd: "/tmp".into(),
            state: "live".into(),
            status: Some(json!({ "state": "idle" })),
            turn: Some(1),
            created_ms: None,
            pid: Some(1562),
            foreground: Some(json!({ "pid": 1562, "argv": ["/bin/bash"] })),
        };
        assert!(is_idle_shell_terminal(&idle_term));
        assert_eq!(resolve_terminal_agent(&idle_term, None), None);

        let launching_term = HerdrTerminal {
            pid: Some(1562),
            foreground: Some(json!({
                "pid": 1999,
                "argv": ["bash", "/tmp/mock-home/.agent-panel/instances/antigravity-s-t42-1f64/run-session.sh"]
            })),
            ..idle_term.clone()
        };
        assert!(!is_idle_shell_terminal(&launching_term));

        let active_agy = HerdrTerminal {
            address: "t4g".into(),
            labels: BTreeMap::new(),
            pid: Some(20103),
            foreground: Some(json!({
                "pid": 20116,
                "argv": ["agy", "--conversation", "1f64de13-c439-4620-a407-3a35c79db806"]
            })),
            ..idle_term.clone()
        };
        assert!(!is_idle_shell_terminal(&active_agy));
        assert_eq!(
            resolve_terminal_agent(&active_agy, None),
            Some(AgentKind::Antigravity)
        );
        assert_eq!(
            resolve_terminal_session_id(&active_agy, AgentKind::Antigravity).as_deref(),
            Some("1f64de13-c439-4620-a407-3a35c79db806")
        );

        // Real process running claude inside a shell carrying stale antigravity label must trust claude
        let switched_agent_shell = HerdrTerminal {
            pid: Some(20103),
            foreground: Some(json!({
                "pid": 20200,
                "argv": ["claude", "--resume", "ses-claude-99"]
            })),
            ..idle_term
        };
        assert_eq!(
            resolve_terminal_agent(&switched_agent_shell, None),
            Some(AgentKind::Claude)
        );
        assert_eq!(
            resolve_terminal_session_id(&switched_agent_shell, AgentKind::Claude).as_deref(),
            Some("ses-claude-99")
        );

        let iso_dir = "/tmp/mock-home/.agent-panel/instances/antigravity-s-t4g-1f64de13";
        let matching_env =
            b"PATH=/usr/bin\0HOME=/tmp/mock-home/.agent-panel/instances/antigravity-s-t4g-1f64de13\0";
        let host_env = b"PATH=/usr/bin\0HOME=/tmp/mock-home\0";
        let claude_env =
            b"HOME=/tmp/mock-home\0CLAUDE_CONFIG_DIR=/tmp/mock-home/.agent-panel/instances/antigravity-s-t4g-1f64de13\0";
        assert!(env_bytes_match_profile_dir(matching_env, iso_dir));
        assert!(env_bytes_match_profile_dir(claude_env, iso_dir));
        assert!(!env_bytes_match_profile_dir(host_env, iso_dir));
    }

    #[test]
    fn env_bytes_match_profile_dir_recognizes_instance_marker() {
        let iso_dir = "/tmp/mock-home/.agent-panel/instances/antigravity-s-t4g-1f64de13";
        // (a) HOME 指向 Antigravity 账号目录，但托管标记指向本实例目录 ⇒ 仍算托管
        let marker_env = format!(
            "HOME=/x/antigravity-accounts/account-1\0{}={}\0",
            INSTANCE_DIR_MARKER_ENV,
            iso_dir
        );
        assert!(env_bytes_match_profile_dir(marker_env.as_bytes(), iso_dir));
        // (b) 托管标记指向其他实例目录 ⇒ 不匹配
        let other_marker_env = format!(
            "HOME=/tmp/mock-home\0{}={}\0",
            INSTANCE_DIR_MARKER_ENV,
            "/tmp/mock-home/.agent-panel/instances/antigravity-s-other-99"
        );
        assert!(!env_bytes_match_profile_dir(
            other_marker_env.as_bytes(),
            iso_dir
        ));
        // (c) 仅宿主 HOME、无标记 ⇒ 不匹配
        assert!(!env_bytes_match_profile_dir(b"HOME=/tmp/mock-home\0", iso_dir));
    }

    #[test]
    fn inject_instance_marker_flows_into_launch_script_without_duplicates() {
        let tmp = tempdir().unwrap();
        let inst_dir = tmp.path().join("inst-m");
        let cwd = tmp.path().join("work dir");
        fs::create_dir_all(&cwd).unwrap();

        let mut env_map = HashMap::new();
        env_map.insert("HOME".into(), "/x/antigravity-accounts/account-1".into());
        inject_instance_marker(&mut env_map, &inst_dir);
        // 换号重跑启动脚本场景：重复注入覆盖旧值，仍只产生一条 export 行
        inject_instance_marker(&mut env_map, &inst_dir);

        assert_eq!(env_map.len(), 2);
        assert_eq!(
            env_map.get(INSTANCE_DIR_MARKER_ENV).map(String::as_str),
            Some(inst_dir.display().to_string().as_str())
        );

        let argv = vec!["agy".into(), "--resume".into(), "s1".into()];
        let script_path = write_launch_script(&inst_dir, &cwd, &env_map, &argv).unwrap();
        let content = fs::read_to_string(&script_path).unwrap();
        let export_line = format!(
            "export {}='{}'",
            INSTANCE_DIR_MARKER_ENV,
            inst_dir.display()
        );
        assert!(content.contains(&export_line));
        assert_eq!(
            content
                .matches(&format!("export {}", INSTANCE_DIR_MARKER_ENV))
                .count(),
            1
        );
    }

    #[test]
    fn extract_codinghub_lifecycle_only_recognizes_rotating_states() {
        let rotating =
            BTreeMap::from([("codinghub.lifecycle".to_string(), "rotating".to_string())]);
        let blocked = BTreeMap::from([(
            "codinghub.lifecycle".to_string(),
            "rotating_blocked".to_string(),
        )]);
        assert_eq!(
            extract_codinghub_lifecycle(&rotating).as_deref(),
            Some("rotating")
        );
        assert_eq!(
            extract_codinghub_lifecycle(&blocked).as_deref(),
            Some("rotating_blocked")
        );
        // 其余取值（无标签 / 其他状态值 / 空白值）一律视为无状态
        assert_eq!(extract_codinghub_lifecycle(&BTreeMap::new()), None);
        assert_eq!(
            extract_codinghub_lifecycle(&BTreeMap::from([(
                "codinghub.lifecycle".to_string(),
                "done".to_string()
            )])),
            None
        );
        assert_eq!(
            extract_codinghub_lifecycle(&BTreeMap::from([(
                "codinghub.lifecycle".to_string(),
                "  ".to_string()
            )])),
            None
        );
        // 与其他业务标签互不干扰
        let mixed = BTreeMap::from([
            ("agent_panel.managed".to_string(), "true".to_string()),
            ("codinghub.lifecycle".to_string(), "rotating".to_string()),
        ]);
        assert_eq!(
            extract_codinghub_lifecycle(&mixed).as_deref(),
            Some("rotating")
        );
    }

    #[test]
    fn guard_lifecycle_rotating_rejects_all_actions_with_409() {
        let rotating =
            BTreeMap::from([("codinghub.lifecycle".to_string(), "rotating".to_string())]);
        // 换号 / 恢复 / 删除（allow_blocked_restart = false）一律 409 Conflict
        let err = guard_lifecycle(&rotating, false).unwrap_err();
        assert_eq!(err.status, StatusCode::CONFLICT);
        assert!(err.message.contains("会话新生"));
        assert!(err.message.contains("rotating"));
        // 重启会话（allow_blocked_restart = true）同样拒止
        let err = guard_lifecycle(&rotating, true).unwrap_err();
        assert_eq!(err.status, StatusCode::CONFLICT);
        assert!(err.message.contains("rotating"));
    }

    #[test]
    fn guard_lifecycle_blocked_rejects_all_but_restart() {
        let blocked = BTreeMap::from([(
            "codinghub.lifecycle".to_string(),
            "rotating_blocked".to_string(),
        )]);
        // 换号 / 恢复 / 删除仍然 409 拒止
        let err = guard_lifecycle(&blocked, false).unwrap_err();
        assert_eq!(err.status, StatusCode::CONFLICT);
        assert!(err.message.contains("rotating_blocked"));
        assert!(err.message.contains("重启会话"));
        // 「重启会话」保持放行（仅拉活老进程，不擅自篡改新生状态）
        assert!(guard_lifecycle(&blocked, true).is_ok());
        // 正常态（无标签 / 其余取值）一律放行
        assert!(guard_lifecycle(&BTreeMap::new(), false).is_ok());
        assert!(guard_lifecycle(&BTreeMap::new(), true).is_ok());
        let other = BTreeMap::from([("codinghub.lifecycle".to_string(), "done".to_string())]);
        assert!(guard_lifecycle(&other, false).is_ok());
    }

    fn terminal_with_labels(labels: BTreeMap<String, String>) -> HerdrTerminal {
        HerdrTerminal {
            address: "t-lock".into(),
            name: None,
            labels,
            argv: vec!["claude".into()],
            agent: None,
            cwd: "/tmp".into(),
            state: "live".into(),
            status: None,
            turn: None,
            created_ms: None,
            pid: Some(100),
            foreground: None,
        }
    }

    #[test]
    fn guard_terminal_unlocked_matrix_and_kill_force_bypass() {
        let now_ms = Utc::now().timestamp_millis();
        let labels_of = |pairs: &[(&str, String)]| -> BTreeMap<String, String> {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect()
        };

        // rotating -> 409 terminal_locked / rotating
        let rotating = terminal_with_labels(labels_of(&[(
            "codinghub.lifecycle",
            "rotating".into(),
        )]));
        let err = guard_terminal_unlocked(&rotating).unwrap_err();
        assert_eq!(err.status, StatusCode::CONFLICT);
        assert_eq!(err.code.as_deref(), Some("terminal_locked"));
        assert_eq!(err.reason.as_deref(), Some("rotating"));
        // kill?force=true bypasses the gate entirely.
        assert!(guard_kill_terminal(&rotating, true).is_ok());
        assert!(guard_kill_terminal(&rotating, false).is_err());
        assert!(ws_client_data_blocked(&rotating.labels));

        // rotating_blocked -> 409 terminal_locked / rotating_blocked
        let blocked = terminal_with_labels(labels_of(&[(
            "codinghub.lifecycle",
            "rotating_blocked".into(),
        )]));
        let err = guard_terminal_unlocked(&blocked).unwrap_err();
        assert_eq!(err.status, StatusCode::CONFLICT);
        assert_eq!(err.reason.as_deref(), Some("rotating_blocked"));
        assert!(guard_kill_terminal(&blocked, true).is_ok());

        // Fresh pty_lock (project format: at + ttl labels) -> 423 pty_lock
        let locked = terminal_with_labels(labels_of(&[
            ("codinghub.pty_lock", "mail:abc".into()),
            ("codinghub.pty_lock_at", now_ms.to_string()),
            ("codinghub.pty_lock_ttl", "120000".into()),
        ]));
        let err = guard_terminal_unlocked(&locked).unwrap_err();
        assert_eq!(err.status, StatusCode::LOCKED);
        assert_eq!(err.code.as_deref(), Some("terminal_locked"));
        assert_eq!(err.reason.as_deref(), Some("pty_lock"));
        assert!(guard_kill_terminal(&locked, true).is_ok());

        // Expired pty_lock (at older than ttl) -> released
        let expired = terminal_with_labels(labels_of(&[
            ("codinghub.pty_lock", "mail:abc".into()),
            ("codinghub.pty_lock_at", (now_ms - 200_000).to_string()),
            ("codinghub.pty_lock_ttl", "120000".into()),
        ]));
        assert!(guard_terminal_unlocked(&expired).is_ok());
        assert!(!ws_client_data_blocked(&expired.labels));

        // Reason-only lock (no timestamp) stays locked, like pty-lock.mjs.
        let reason_only = terminal_with_labels(labels_of(&[(
            "codinghub.pty_lock",
            "rotate".into(),
        )]));
        assert_eq!(
            guard_terminal_unlocked(&reason_only).unwrap_err().status,
            StatusCode::LOCKED
        );

        // Deadline-shaped values: epoch-seconds deadline + RFC3339 + JSON until.
        let now_s = now_ms / 1000;
        let future_deadline = terminal_with_labels(labels_of(&[(
            "codinghub.pty_lock",
            (now_s + 3600).to_string(),
        )]));
        assert!(pty_lock_active(&future_deadline.labels));
        let past_deadline = terminal_with_labels(labels_of(&[(
            "codinghub.pty_lock",
            (now_s - 3600).to_string(),
        )]));
        assert!(!pty_lock_active(&past_deadline.labels));
        let json_until = (now_ms + 60_000).to_string();
        let json_lock = terminal_with_labels(labels_of(&[(
            "codinghub.pty_lock",
            format!("{{\"until\":{json_until}}}"),
        )]));
        assert!(pty_lock_active(&json_lock.labels));

        // Unlocked terminal passes everything.
        let clean = terminal_with_labels(BTreeMap::new());
        assert!(guard_terminal_unlocked(&clean).is_ok());
        assert!(!ws_client_data_blocked(&clean.labels));
    }

    #[test]
    fn strip_env_keys_unify_launch_script_unset_and_host_strip() {
        for key in [
            "GROK_HOME",
            "XAI_API_KEY",
            "KIMI_CODE_HOME",
            "PI_CODING_AGENT_DIR",
            "OMP_AGENT_DIR",
            "AGY_CLI_FORCE_FILE_TOKEN_STORAGE",
            "AGY_CLI_DISABLE_AUTO_UPDATE",
            "DBUS_SESSION_BUS_ADDRESS",
            "CLAUDE_CONFIG_DIR",
            "CODEX_HOME",
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
        ] {
            assert!(
                STRIP_ENV_KEYS.contains(&key),
                "STRIP_ENV_KEYS must cover {key}"
            );
        }

        let tmp = tempdir().unwrap();
        let inst_dir = tmp.path().join("inst-strip");
        let cwd = tmp.path().join("work");
        fs::create_dir_all(&cwd).unwrap();
        let script_path = write_launch_script(
            &inst_dir,
            &cwd,
            &HashMap::new(),
            &["claude".to_string()],
        )
        .unwrap();
        let content = fs::read_to_string(&script_path).unwrap();
        assert!(
            content.contains(&format!("unset {}", STRIP_ENV_KEYS.join(" "))),
            "launch script unset header must come from STRIP_ENV_KEYS:\n{content}"
        );

        let cmd = build_host_default_shell_cmd_with_env(
            tmp.path(),
            &cwd,
            &[],
            &["claude".to_string()],
        );
        for key in STRIP_ENV_KEYS {
            assert!(
                cmd.contains(&format!(" -u {key} ")),
                "host shell cmd must strip {key}: {cmd}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn antigravity_restart_host_dbus_requires_nonempty_xdg_and_is_double_quoted() {
        assert_eq!(shell_double_quote("plain"), "\"plain\"");
        assert_eq!(shell_double_quote("a b\"c$d"), "\"a b\\\"c\\$d\"");

        let tmp = tempdir().unwrap();
        let user_home = tmp.path().join("home");
        let cwd = tmp.path().join("work dir");
        fs::create_dir_all(&user_home).unwrap();
        fs::create_dir_all(&cwd).unwrap();
        let argv = vec!["agy".to_string(), "--conversation".to_string(), "sid-1".into()];

        // Empty XDG_RUNTIME_DIR: no DBUS assignment, parent value stripped.
        let mut empty_env = vec![("XDG_RUNTIME_DIR".to_string(), String::new())];
        let cmd = build_restart_shell_command_for_preserved_home(
            &user_home,
            AgentKind::Antigravity,
            &cwd,
            &argv,
            &mut empty_env,
            Some(&user_home),
        );
        assert!(
            !cmd.contains("DBUS_SESSION_BUS_ADDRESS=\""),
            "empty XDG must not inject DBUS: {cmd}"
        );
        assert!(
            !cmd.contains("DBUS_SESSION_BUS_ADDRESS=unix:"),
            "empty XDG must not inject DBUS: {cmd}"
        );
        assert!(
            cmd.contains(" -u DBUS_SESSION_BUS_ADDRESS "),
            "empty XDG must strip inherited DBUS: {cmd}"
        );

        // Spacey XDG_RUNTIME_DIR: injected double-quoted, still valid shell.
        let mut spacey_env =
            vec![("XDG_RUNTIME_DIR".to_string(), "/run/user/1000 x".to_string())];
        let cmd = build_restart_shell_command_for_preserved_home(
            &user_home,
            AgentKind::Antigravity,
            &cwd,
            &argv,
            &mut spacey_env,
            Some(&user_home),
        );
        assert!(
            cmd.contains("DBUS_SESSION_BUS_ADDRESS=\"unix:path=/run/user/1000 x/bus\""),
            "spacey XDG must be double-quoted: {cmd}"
        );
        let parse = std::process::Command::new("/bin/bash")
            .arg("-n")
            .arg("-c")
            .arg(&cmd)
            .status()
            .expect("bash syntax check");
        assert!(parse.success(), "generated DBUS command must parse: {cmd}");
    }

    #[test]
    fn agy_home_label_value_and_zero_copy_restart_env_construction() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let secondary = tmp.path().join("accounts/claude-sec");
        let host_claude = home.join(".claude");
        fs::create_dir_all(&secondary).unwrap();
        fs::create_dir_all(&host_claude).unwrap();
        fs::create_dir_all(&home).unwrap();

        // agy_home label: resolved target wins, then env HOME, non-agy none.
        let env_map = HashMap::from([("HOME".to_string(), "/some/home".to_string())]);
        assert_eq!(
            agy_home_label_value(
                AgentKind::Antigravity,
                &Some((secondary.clone(), false)),
                &env_map,
            ),
            Some(secondary.clone())
        );
        assert_eq!(
            agy_home_label_value(AgentKind::Antigravity, &None, &env_map),
            Some(PathBuf::from("/some/home"))
        );
        assert_eq!(
            agy_home_label_value(AgentKind::Claude, &Some((secondary.clone(), false)), &env_map),
            None
        );

        // Zero-copy restart env: secondary dir keeps dir+bypass vars...
        let env = zero_copy_restart_env(AgentKind::Claude, &secondary, &home);
        assert!(
            env.contains(&(
                "CLAUDE_CONFIG_DIR".to_string(),
                secondary.display().to_string()
            )),
            "{env:?}"
        );
        assert!(env.contains(&("CLAUDE_SHIM_BYPASS".to_string(), "1".to_string())));
        assert!(env.contains(&(
            "CLAUDE_CODE_DISABLE_AGENT_VIEW".to_string(),
            "1".to_string()
        )));

        let codex_sec = tmp.path().join("accounts/codex-sec");
        fs::create_dir_all(&codex_sec).unwrap();
        let env = zero_copy_restart_env(AgentKind::Codex, &codex_sec, &home);
        assert!(env.contains(&(
            "CODEX_HOME".to_string(),
            codex_sec.display().to_string()
        )));
        assert!(env.contains(&("CODEX_SHIM_BYPASS".to_string(), "1".to_string())));

        let kimi_sec = tmp.path().join("accounts/kimi-sec");
        fs::create_dir_all(&kimi_sec).unwrap();
        let env = zero_copy_restart_env(AgentKind::Kimi, &kimi_sec, &home);
        assert!(env.contains(&(
            "KIMI_CODE_HOME".to_string(),
            kimi_sec.display().to_string()
        )));

        let grok_sec = tmp.path().join("accounts/grok-sec");
        fs::create_dir_all(&grok_sec).unwrap();
        let env = zero_copy_restart_env(AgentKind::Grok, &grok_sec, &home);
        assert!(env.contains(&(
            "GROK_HOME".to_string(),
            grok_sec.display().to_string()
        )));

        // ...while the host dir itself yields no preserved env at all.
        assert!(zero_copy_restart_env(AgentKind::Claude, &host_claude, &home).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn restart_account_dir_from_proc_reads_nonhost_env_only() {
        let tmp = tempdir().unwrap();
        let proc_root = tmp.path().join("proc");
        let home = tmp.path().join("home");
        let iso = tmp.path().join("accounts/claude-iso");
        fs::create_dir_all(&iso).unwrap();
        fs::create_dir_all(&home).unwrap();
        let pid_dir = proc_root.join("4242");
        fs::create_dir_all(&pid_dir).unwrap();
        let mut term = terminal_with_labels(BTreeMap::new());
        term.pid = Some(4242);
        term.foreground = Some(json!({"pid": 4242, "argv": ["claude"]}));

        fs::write(
            pid_dir.join("environ"),
            format!(
                "CLAUDE_CONFIG_DIR={}\0HOME={}\0",
                iso.display(),
                home.display()
            ),
        )
        .unwrap();
        assert_eq!(
            restart_account_dir_from_proc(&proc_root, AgentKind::Claude, &term, &home),
            Some(iso.clone())
        );

        // Host value collapses to None (no preserved binding).
        fs::write(
            pid_dir.join("environ"),
            format!("CLAUDE_CONFIG_DIR={}\0", home.join(".claude").display()),
        )
        .unwrap();
        assert_eq!(
            restart_account_dir_from_proc(&proc_root, AgentKind::Claude, &term, &home),
            None
        );

        // Bytes-level helper: first trimmed non-empty wins.
        assert_eq!(
            proc_environ_value_from_bytes(b"A=1\0CLAUDE_CONFIG_DIR=/x y\0", "CLAUDE_CONFIG_DIR")
                .as_deref(),
            Some("/x y")
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_node_json_command_drains_large_output_without_deadlock() {
        let tmp = tempdir().unwrap();
        let script = tmp.path().join("fake-node.mjs");
        std::fs::write(
            &script,
            "for (let i = 0; i < 4000; i++) process.stderr.write('junk-xxxxxxxxxxxxxxxxxxxx\\n');\n\
             for (let i = 0; i < 4000; i++) process.stdout.write('noise-xxxxxxxxxxxxxxxxxx\\n');\n\
             process.stdout.write(JSON.stringify({ ok: true, value: 42 }) + '\\n');\n",
        )
        .unwrap();
        let value =
            run_node_json_command_with_timeout(&script, &[], "test-drain", 10_000).unwrap();
        assert_eq!(value["value"], 42);
    }

    #[cfg(unix)]
    #[test]
    fn run_node_json_command_timeout_kills_child() {
        let tmp = tempdir().unwrap();
        let pid_file = tmp.path().join("node.pid");
        let script = tmp.path().join("sleep-node.mjs");
        std::fs::write(
            &script,
            format!(
                "import {{ writeFileSync }} from 'node:fs';\n\
                 writeFileSync('{}', String(process.pid));\n\
                 setTimeout(() => {{}}, 30000);\n",
                pid_file.display()
            ),
        )
        .unwrap();
        let started = std::time::Instant::now();
        let err =
            run_node_json_command_with_timeout(&script, &[], "test-timeout", 1_200).unwrap_err();
        assert!(
            err.to_string().contains("超时"),
            "timeout error expected: {err:#}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(6),
            "must return promptly, took {:?}",
            started.elapsed()
        );
        let pid: u32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let mut gone = false;
        for _ in 0..20 {
            if !FsPath::new(&format!("/proc/{pid}")).exists() {
                gone = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(gone, "timed-out node child {pid} must be reaped");
    }

    #[tokio::test]
    async fn delete_sessions_fail_closed_503_when_herdr_unavailable() {
        let tmp = tempdir().unwrap();
        let state = omp_launch_test_state(tmp.path(), tmp.path().join("missing.sock"));
        let err = delete_sessions(
            State(state),
            Json(DeleteSessionsRequest {
                items: vec![DeleteSessionTarget {
                    agent: AgentKind::Claude,
                    session_id: "some-session".into(),
                }],
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(err.status, StatusCode::SERVICE_UNAVAILABLE);
    }

    #[test]
    fn restart_inherited_labels_preserve_rotating_blocked_lifecycle() {
        let term_labels = BTreeMap::from([
            (
                "codinghub.lifecycle".to_string(),
                "rotating_blocked".to_string(),
            ),
            ("agent_panel.managed".to_string(), "true".to_string()),
            ("agent_panel.profile_id".to_string(), "prof-1".to_string()),
            ("agent_panel.profile_name".to_string(), "主力号".to_string()),
            (
                "agent_panel.instance_dir".to_string(),
                "/tmp/agent-panel/instances/claude-r-1".to_string(),
            ),
            ("agent_panel.agent".to_string(), "claude".to_string()),
            ("herdr.space".to_string(), "ws-1".to_string()),
        ]);
        let inherited = restart_inherited_labels(&term_labels);
        // rotating_blocked 放行重启时标签必须原样保留，不擅自抹掉
        assert_eq!(
            inherited.get("codinghub.lifecycle").map(String::as_str),
            Some("rotating_blocked")
        );
        assert_eq!(
            inherited.get("herdr.space").map(String::as_str),
            Some("ws-1")
        );
        // 仅剥离面板托管与隔离目录绑定键
        assert!(!inherited.contains_key("agent_panel.managed"));
        assert!(!inherited.contains_key("agent_panel.profile_id"));
        assert!(!inherited.contains_key("agent_panel.profile_name"));
        assert!(!inherited.contains_key("agent_panel.instance_dir"));
        // 放行重启 + 标签保留的组合语义成立
        assert!(guard_lifecycle(&inherited, true).is_ok());
    }

    #[test]
    fn infer_agent_from_argv_recognizes_zcode_cli_process_title() {
        assert_eq!(
            infer_agent_from_argv(&["zcode-cli".to_string()]),
            Some(AgentKind::Zcode)
        );
        assert_eq!(
            infer_agent_from_argv(&["/tmp/mock-home/.local/bin/zcode".to_string()]),
            Some(AgentKind::Zcode)
        );
    }

    #[test]
    fn wrap_shell_reset_command_is_pure_ascii_with_full_escape_tokens() {
        let wrapped = wrap_shell_reset_command(" bash /tmp/demo/run.sh");
        // 零裸 0x1B：转义一律为 `\\033` 字面量，交由 bash 内 printf 解释
        assert!(!wrapped.contains('\x1b'));
        assert!(wrapped.chars().all(|c| c.is_ascii()));
        for token in [
            "?1000l", "?1002l", "?1003l", "?1006l", "?1004l", "?2004l", "=0;1u", "<99u",
            ">4;0m", "?1049l", "?25h",
        ] {
            assert!(wrapped.contains(token), "缺少复位 token: {token}");
        }
        assert!(wrapped.contains("' ; "), "须用 ; 串联复位与正文");
        assert!(!wrapped.contains("&&"), "禁止 && 串联");
        assert!(wrapped.starts_with(' '), "前导空格防进 ~/.bash_history");
        assert_eq!(
            wrapped,
            format!(" printf '{SHELL_RESET_PRINTF_ARG}' ; bash /tmp/demo/run.sh"),
            "正文 trim_start 后由 printf 前缀提供唯一前导空格"
        );
        assert_eq!(
            wrap_shell_reset_command("bash /tmp/demo/run.sh"),
            wrapped,
            "正文既有前导空格被 trim_start 折叠"
        );
    }

    #[tokio::test]
    async fn reset_shell_pty_after_stop_skips_without_side_effects_or_delay() {
        // None / pid=1 / pid=自身：守门瞬间返回，零信号零延迟
        let start = std::time::Instant::now();
        reset_shell_pty_after_stop(None).await;
        reset_shell_pty_after_stop(Some(1)).await;
        reset_shell_pty_after_stop(Some(std::process::id())).await;
        assert!(
            start.elapsed() < std::time::Duration::from_millis(50),
            "守门路径不得引入 80ms 延迟"
        );
        // pid 超出内核 pid_max 上限（Linux 上限 4194304）必不存在：/proc 打开失败瞬间跳过
        let start = std::time::Instant::now();
        reset_shell_pty_after_stop(Some(u32::MAX - 1)).await;
        assert!(
            start.elapsed() < std::time::Duration::from_millis(50),
            "不存在的 pid 必须瞬间跳过"
        );
    }

    #[test]
    fn supports_isolated_profile_switch_enforces_deny_over_allow() {
        // AT2 条款①：Deny 表命中即使同时命中 Allow 表也一律 false（Deny 绝对优先）
        for agent in ISOLATED_SWITCH_DENY_AGENTS {
            assert!(
                !supports_isolated_profile_switch(*agent),
                "{} 在 Deny 表，必须硬禁",
                agent.as_str()
            );
        }
        // Allow 表且不在 Deny 表 → true（单卡隔离换号/选鉴权恢复放行）
        for agent in ISOLATED_SWITCH_ALLOW_AGENTS {
            assert!(!ISOLATED_SWITCH_DENY_AGENTS.contains(agent));
            assert!(
                supports_isolated_profile_switch(*agent),
                "{} 在 Allow 表且不在 Deny 表，必须放行",
                agent.as_str()
            );
        }
        // 两表皆不命中（zcode 按阶段 049 收口不在白名单）→ false
        assert!(!supports_isolated_profile_switch(AgentKind::Zcode));
        // 全量自洽：ALL 13 平台逐一核对守卫结果 == (!Deny && Allow)
        for agent in AgentKind::ALL {
            let expected = !ISOLATED_SWITCH_DENY_AGENTS.contains(&agent)
                && ISOLATED_SWITCH_ALLOW_AGENTS.contains(&agent);
            assert_eq!(
                supports_isolated_profile_switch(agent),
                expected,
                "{} 守卫结果与双表语义不一致",
                agent.as_str()
            );
        }
    }

    #[test]
    fn build_host_default_shell_cmd_strips_all_ten_new_isolation_env_keys() {
        let tmp = tempdir().unwrap();
        let cwd = tmp.path().join("work dir");
        fs::create_dir_all(&cwd).unwrap();
        let argv = vec![
            "claude".to_string(),
            "--resume".to_string(),
            "ses-1".to_string(),
        ];
        let cmd = build_host_default_shell_cmd(tmp.path(), &cwd, &argv);

        // AT2 条款②：新补 10 个隔离环境键逐一经产物 `env -u` 全覆盖
        for key in [
            "PI_CODING_AGENT_DIR",
            "OMP_AGENT_DIR",
            "OMP_CODING_AGENT_DIR",
            "KIMI_CODE_HOME",
            "AGENT_PANEL_INSTANCE_DIR",
            "AGY_SHIM_BYPASS",
            "AGY_CLI_FORCE_FILE_TOKEN_STORAGE",
            "KIMI_API_KEY",
            "DEEPSEEK_API_KEY",
            "OPENAI_BASE_URL",
        ] {
            assert!(
                cmd.contains(&format!("-u {key} ")),
                "STRIP_ENV_KEYS 产物缺少 -u {key}"
            );
        }
        // 既有键不回退（抽查处回归）
        for key in ["ANTHROPIC_API_KEY", "CODEX_HOME", "XDG_CONFIG_HOME"] {
            assert!(cmd.contains(&format!("-u {key} ")));
        }
        // 键总数与统一 STRIP_ENV_KEYS 表一致（含 B5-06 新增的 GROK_HOME /
        // XAI_API_KEY），杜绝重复或遗漏
        assert_eq!(cmd.matches(" -u ").count(), STRIP_ENV_KEYS.len());
        // D-017：四平台 shim 逃生阀同步剥除（宿主默认壳绝不能带旧 bypass env）
        for key in [
            "CLAUDE_SHIM_BYPASS",
            "CODEX_SHIM_BYPASS",
            "KIMI_SHIM_BYPASS",
            "GROK_SHIM_BYPASS",
        ] {
            assert!(
                cmd.contains(&format!("-u {key} ")),
                "STRIP_ENV_KEYS 产物缺少 -u {key}"
            );
        }
        // 命令形态保持：cd 前缀 + HOME 注入 + 原样 argv
        assert!(cmd.starts_with(&format!(
            "cd {} && env -u ",
            shell_quote(&cwd.display().to_string())
        )));
        assert!(cmd.contains(&format!(
            "HOME={}",
            shell_quote(&tmp.path().display().to_string())
        )));
        assert!(cmd.ends_with("'claude' '--resume' 'ses-1'"));
    }

    #[tokio::test]
    async fn find_herdr_space_for_cwd_falls_back_to_projects_registry() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join(".config").join("codinghub")).unwrap();
        let project_dir = tmp.path().join("work").join("codinghub-demo");
        fs::create_dir_all(&project_dir).unwrap();
        fs::write(
            home.join(".config").join("codinghub").join("projects.json"),
            json!({ "projects": [ { "dir": project_dir.display().to_string(), "mode": "M" } ] })
                .to_string(),
        )
        .unwrap();

        // AT2 条款④：herdr 不可达（假 socket 路径）→ 无活终端命中 →
        // 回落读总台在管项目记录表，cwd 即已登记项目根 → 返回目录名作 herdr.space
        let herdr = HerdrClient::with_socket(home.clone(), tmp.path().join("missing.sock"));
        assert_eq!(
            find_herdr_space_for_cwd(&herdr, &project_dir, &home)
                .await
                .as_deref(),
            Some("codinghub-demo")
        );

        // cwd 在已登记项目子目录下同样命中
        let sub = project_dir.join("repo").join("src");
        fs::create_dir_all(&sub).unwrap();
        assert_eq!(
            find_herdr_space_for_cwd(&herdr, &sub, &home)
                .await
                .as_deref(),
            Some("codinghub-demo")
        );

        // cwd 不在已登记项目下 → None
        let other = tmp.path().join("elsewhere");
        fs::create_dir_all(&other).unwrap();
        assert_eq!(find_herdr_space_for_cwd(&herdr, &other, &home).await, None);

        // legacy：无 codinghub/projects.json 时回落 ~/.config/multi-cli/projects.json
        let legacy_home = tmp.path().join("home-legacy");
        let legacy_project = tmp.path().join("work").join("legacy-proj");
        fs::create_dir_all(legacy_home.join(".config").join("multi-cli")).unwrap();
        fs::create_dir_all(&legacy_project).unwrap();
        fs::write(
            legacy_home
                .join(".config")
                .join("multi-cli")
                .join("projects.json"),
            json!({ "projects": [ { "dir": legacy_project.display().to_string() } ] }).to_string(),
        )
        .unwrap();
        let legacy_herdr =
            HerdrClient::with_socket(legacy_home.clone(), tmp.path().join("missing2.sock"));
        assert_eq!(
            find_herdr_space_for_cwd(&legacy_herdr, &legacy_project, &legacy_home)
                .await
                .as_deref(),
            Some("legacy-proj"),
            "codinghub/projects.json 缺席时回落 multi-cli/projects.json"
        );
    }

    #[test]
    fn fresh_bash_shell_readiness_predicates_gate_command_injection() {
        // AT2 条款③（辅助判据）：空壳就绪 / Agent 已启动两个纯函数判据
        let live = |pid: Option<u32>, foreground: Option<Value>| HerdrTerminal {
            address: "t-fresh".into(),
            name: None,
            labels: BTreeMap::new(),
            argv: vec!["/bin/bash".into()],
            agent: None,
            cwd: "/tmp".into(),
            state: "live".into(),
            status: None,
            turn: None,
            created_ms: None,
            pid,
            foreground,
        };
        // 空闲 bash（fg == shell pid）→ 就绪可注入；前台无 Agent
        let idle = live(
            Some(100),
            Some(json!({ "pid": 100, "argv": ["/bin/bash"] })),
        );
        assert!(fresh_bash_shell_ready(&idle));
        assert!(!fresh_shell_has_agent_in_foreground(&idle));
        // PTY 子进程尚未 spawn（pid 缺失）→ 未就绪
        assert!(!fresh_bash_shell_ready(&live(None, None)));
        // 前台已是 Agent 进程 → 不再是空壳；视为 Agent 已启动
        let agent_fg = live(
            Some(100),
            Some(json!({ "pid": 200, "argv": ["claude", "--resume", "ses-1"] })),
        );
        assert!(!fresh_bash_shell_ready(&agent_fg));
        assert!(fresh_shell_has_agent_in_foreground(&agent_fg));
        // 前台是 run-session.sh 启动包装器 → 空壳已被占用，但算 Agent 已启动
        let wrapper_fg = live(
            Some(100),
            Some(json!({
                "pid": 300,
                "argv": ["bash", "-c", "bash '/x/instances/i-1/run-session.sh'; exec /bin/bash"]
            })),
        );
        assert!(!fresh_bash_shell_ready(&wrapper_fg));
        assert!(fresh_shell_has_agent_in_foreground(&wrapper_fg));
        // 非 live 终端一律未就绪
        let mut dead = idle.clone();
        dead.state = "finished".into();
        assert!(!fresh_bash_shell_ready(&dead));
    }

    /// I-087：剥 ANSI 转义与纯 bash 提示符行后提取 `modelProviderNotConfigured`
    /// 真实报错；带内容的命令回显行非纯提示符，保留为上下文。
    #[test]
    fn extract_shell_failure_snippet_strips_ansi_and_bash_prompts() {
        let screen = concat!(
            "\x1b[?2004h\x1b[?1000l\x1b[0m user@dev:~/proj$ \x1b[?2004l\r\n",
            "bash /tmp/x/run.sh\r\n",
            "\x1b[1;31mERROR\x1b[0m: modelProviderNotConfigured: provider `relay` 缺少 api key\r\n",
            "\r\n",
            "user@dev:~$ ",
        );
        let snippet = extract_shell_failure_snippet(screen);
        assert!(
            snippet.contains("modelProviderNotConfigured"),
            "必须提取真实报错: {snippet:?}"
        );
        assert!(!snippet.contains('\x1b'), "必须剥除全部 ANSI 转义序列");
        assert!(!snippet.contains("user@dev"), "纯 bash 提示符行必须剔除: {snippet:?}");
        // 提示符后带输入内容的行非纯提示符，保留上下文
        assert!(snippet.contains("bash /tmp/x/run.sh"));
        assert_eq!(snippet.matches(" | ").count(), 1, "仅剩两行以 | 串联");
    }

    /// I-087：空/纯空白屏幕提取为空串；超过 5 行时只保留最后 5 行非提示符行。
    #[test]
    fn extract_shell_failure_snippet_keeps_last_five_lines_and_handles_blank() {
        assert_eq!(extract_shell_failure_snippet(""), "");
        assert_eq!(extract_shell_failure_snippet("\n\n   \n"), "");
        assert_eq!(extract_shell_failure_snippet("user@dev:~$\nroot@srv:/#\n"), "");

        let mut screen = String::new();
        for i in 1..=8 {
            screen.push_str(&format!("line-{i}\n"));
        }
        let snippet = extract_shell_failure_snippet(&screen);
        for i in 4..=8 {
            assert!(snippet.contains(&format!("line-{i}")), "缺 line-{i}: {snippet:?}");
        }
        assert!(!snippet.contains("line-3"), "只保留最后 5 行: {snippet:?}");
        assert_eq!(snippet.matches(" | ").count(), 4, "最后 5 行以 | 串联");
    }

    #[test]
    fn codex_pane_launcher_never_misclassified_as_idle_shell_and_stops_cleanly() {
        let direct = vec![
            "/opt/scripts/codex-pane-launch.sh".to_string(),
            "codex".to_string(),
            "--dangerously-bypass-approvals-and-sandbox".to_string(),
        ];
        assert!(!is_shell_binary(&direct));
        assert_eq!(infer_agent_from_argv(&direct), Some(AgentKind::Codex));

        let shebang_bash = vec![
            "bash".to_string(),
            "/opt/scripts/codex-pane-launch.sh".to_string(),
            "codex".to_string(),
        ];
        assert!(is_shell_command_wrapper(&shebang_bash));
        assert_eq!(
            infer_agent_from_argv(&shebang_bash),
            Some(AgentKind::Codex)
        );

        let term_direct = HerdrTerminal {
            address: "t-cdx-1".into(),
            name: None,
            labels: BTreeMap::new(),
            argv: direct.clone(),
            agent: None,
            cwd: "/tmp".into(),
            state: "live".into(),
            status: None,
            turn: None,
            created_ms: None,
            pid: Some(4100),
            foreground: Some(json!({ "pid": 4100, "argv": direct })),
        };
        assert!(!is_idle_shell_terminal(&term_direct));

        let term_bash_launcher = HerdrTerminal {
            address: "t-cdx-2".into(),
            name: None,
            labels: BTreeMap::new(),
            argv: vec!["/bin/bash".into()],
            agent: None,
            cwd: "/tmp".into(),
            state: "live".into(),
            status: None,
            turn: None,
            created_ms: None,
            pid: Some(4200),
            foreground: Some(json!({ "pid": 4201, "argv": shebang_bash })),
        };
        assert!(!is_idle_shell_terminal(&term_bash_launcher));

        // Remote foreground PID -> stops ONLY codex --remote (leaving term.pid 4300 alive)
        let term_remote = HerdrTerminal {
            address: "t-cdx-3".into(),
            name: None,
            labels: BTreeMap::new(),
            argv: vec!["/bin/bash".into()],
            agent: Some("codex".into()),
            cwd: "/tmp".into(),
            state: "live".into(),
            status: None,
            turn: None,
            created_ms: None,
            pid: Some(4300),
            foreground: Some(json!({
                "pid": 4302,
                "argv": ["codex", "--remote", "unix:///tmp/codex-pane-x/codex.sock"]
            })),
        };
        assert!(!is_idle_shell_terminal(&term_remote));
        #[cfg(target_os = "linux")]
        {
            let tmp = tempdir().unwrap();
            let proc_root = tmp.path();
            for (pid, ppid, comm) in [
                (4300u32, 1u32, "bash"),
                (4301, 4300, "codex-pane-laun"),
                (4302, 4301, "codex"),
                (4303, 4301, "codex"),
                (4200, 1, "bash"),
                (4201, 4200, "codex-pane-laun"),
                (4202, 4201, "codex"),
                (4203, 4201, "codex"),
            ] {
                let pdir = proc_root.join(pid.to_string());
                fs::create_dir_all(&pdir).unwrap();
                fs::write(
                    pdir.join("stat"),
                    format!("{pid} ({comm}) S {ppid} 0 0 0 0 0 0 0 0 0 0 0 0 0 20 0 1 0 1 0 0 0\n"),
                )
                .unwrap();
            }
            let stop_remote = collect_agent_pids_to_stop_in_proc(proc_root, &term_remote);
            assert_eq!(stop_remote, vec![4302]);
            assert!(!stop_remote.contains(&4300));

            let stop_wrapper = collect_agent_pids_to_stop_in_proc(proc_root, &term_bash_launcher);
            assert!(stop_wrapper.contains(&4202));
            assert!(stop_wrapper.contains(&4203));
            assert!(!stop_wrapper.contains(&4200), "不得杀主 bash shell term.pid");
        }
    }

    #[test]
    fn build_host_default_shell_cmd_with_env_appends_pane_env_without_breaking_strips() {
        let tmp = tempdir().unwrap();
        let cwd = tmp.path().join("work");
        fs::create_dir_all(&cwd).unwrap();
        let argv = vec![
            "codex-pane-launch.sh".to_string(),
            "codex".to_string(),
            "resume".to_string(),
            "sid-1".to_string(),
        ];
        let extra = vec![(
            "CODINGHUB_PANE_FULL_ACCESS_FLAGS".to_string(),
            "--custom-bypass".to_string(),
        )];
        let cmd = build_host_default_shell_cmd_with_env(tmp.path(), &cwd, &extra, &argv);
        assert_eq!(cmd.matches(" -u ").count(), STRIP_ENV_KEYS.len());
        assert!(cmd.contains(&format!(
            "HOME={} CODINGHUB_PANE_FULL_ACCESS_FLAGS='--custom-bypass' 'codex-pane-launch.sh' 'codex' 'resume' 'sid-1'",
            shell_quote(&tmp.path().display().to_string())
        )));
    }

    #[test]
    fn build_host_default_shell_cmd_orders_empty_extra_env_before_home_and_assignments() {
        let tmp = tempdir().unwrap();
        let cwd = tmp.path().join("work dir");
        fs::create_dir_all(&cwd).unwrap();
        let argv = vec!["/bin/sh".to_string(), "-c".to_string()];
        let mut extra = vec![
            ("KEPT".to_string(), "kept value".to_string()),
            ("AGY_CLI_FORCE_FILE_TOKEN_STORAGE".to_string(), String::new()),
        ];
        append_antigravity_host_default_ssh_strip(AgentKind::Antigravity, &mut extra);

        let cmd = build_host_default_shell_cmd_with_env(tmp.path(), &cwd, &extra, &argv);
        let home_at = cmd.find("HOME=").expect("HOME assignment must exist");
        assert!(
            !cmd[home_at..].contains(" -u "),
            "all -u options must precede HOME/assignments: {cmd}"
        );
        for key in [
            "AGY_CLI_DISABLE_AUTO_UPDATE",
            "AGY_CLI_FORCE_FILE_TOKEN_STORAGE",
            "SSH_CONNECTION",
            "SSH_CLIENT",
            "SSH_TTY",
        ] {
            let pos = cmd
                .find(&format!(" -u {key} "))
                .unwrap_or_else(|| panic!("missing -u {key}: {cmd}"));
            assert!(pos < home_at, "-u {key} must precede HOME: {cmd}");
        }
        assert!(cmd.contains("HOME="));
        assert!(cmd.contains("KEPT='kept value'"));

        // 非 Antigravity 不追加 SSH 剥离。
        let mut claude_extra = vec![("KEPT".to_string(), "v".to_string())];
        append_antigravity_host_default_ssh_strip(AgentKind::Claude, &mut claude_extra);
        assert!(!claude_extra.iter().any(|(key, _)| key.starts_with("SSH_")));
    }

    #[cfg(unix)]
    #[test]
    fn antigravity_host_default_shell_cmd_executes_through_real_bash_with_ssh_and_update_stripped() {
        let tmp = tempdir().unwrap();
        let cwd = tmp.path().join("work dir");
        fs::create_dir_all(&cwd).unwrap();
        // 宿主默认 / 隔离副号 / 继承脏隔离 + SSH 三态中的宿主默认态：
        // 生成命令必须可被真实 bash 执行，并剥掉禁更新与 ssh 变量。
        let script = concat!(
            "printf 'DISABLE=%s\\n' \"${AGY_CLI_DISABLE_AUTO_UPDATE-UNSET}\"\n",
            "printf 'FORCE=%s\\n' \"${AGY_CLI_FORCE_FILE_TOKEN_STORAGE-UNSET}\"\n",
            "printf 'SSH_CONNECTION=%s\\n' \"${SSH_CONNECTION-UNSET}\"\n",
            "printf 'SSH_CLIENT=%s\\n' \"${SSH_CLIENT-UNSET}\"\n",
            "printf 'SSH_TTY=%s\\n' \"${SSH_TTY-UNSET}\"\n",
            "printf 'HOME=%s\\n' \"$HOME\"\n",
            "printf 'KEPT=%s\\n' \"${KEPT-UNSET}\"\n",
        );
        let argv = vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            script.to_string(),
        ];
        let mut extra = vec![("KEPT".to_string(), "kept".to_string())];
        append_antigravity_host_default_ssh_strip(AgentKind::Antigravity, &mut extra);
        let cmd = build_host_default_shell_cmd_with_env(tmp.path(), &cwd, &extra, &argv);

        let output = std::process::Command::new("/bin/bash")
            .arg("-c")
            .arg(&cmd)
            .env("HOME", "/fixture/parent-home")
            .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
            .env("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1")
            .env("SSH_CONNECTION", "10.0.0.1 40000 10.0.0.2 22")
            .env("SSH_CLIENT", "10.0.0.1 40000 22")
            .env("SSH_TTY", "/dev/pts/9")
            .output()
            .expect("generated host-default command must run through bash");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(0),
            "stdout={stdout} stderr={stderr} cmd={cmd}"
        );
        assert!(stdout.contains("DISABLE=UNSET"), "{stdout}");
        assert!(stdout.contains("FORCE=UNSET"), "{stdout}");
        assert!(stdout.contains("SSH_CONNECTION=UNSET"), "{stdout}");
        assert!(stdout.contains("SSH_CLIENT=UNSET"), "{stdout}");
        assert!(stdout.contains("SSH_TTY=UNSET"), "{stdout}");
        assert!(
            stdout.contains(&format!("HOME={}", tmp.path().display())),
            "{stdout}"
        );
        assert!(stdout.contains("KEPT=kept"), "{stdout}");
    }

    #[cfg(unix)]
    #[test]
    fn antigravity_restart_home_env_isolated_branch_matches_sub_prefix_semantics() {
        let tmp = tempdir().unwrap();
        let user_home = tmp.path().join("home");
        let account_home = tmp.path().join("accounts").join("secondary");
        let cwd = tmp.path().join("work dir");
        fs::create_dir_all(&user_home).unwrap();
        fs::create_dir_all(&account_home).unwrap();
        fs::create_dir_all(&cwd).unwrap();

        let script = concat!(
            "printf 'HOME=%s\\n' \"$HOME\"\n",
            "printf 'SHIM=%s\\n' \"${AGY_SHIM_BYPASS-UNSET}\"\n",
            "printf 'FORCE=%s\\n' \"${AGY_CLI_FORCE_FILE_TOKEN_STORAGE-UNSET}\"\n",
            "printf 'DBUS=%s\\n' \"${DBUS_SESSION_BUS_ADDRESS-UNSET}\"\n",
            "printf 'DISABLE=%s\\n' \"${AGY_CLI_DISABLE_AUTO_UPDATE-UNSET}\"\n",
            "printf 'SSH_CONNECTION=%s\\n' \"${SSH_CONNECTION-UNSET}\"\n",
            "printf 'SSH_CLIENT=%s\\n' \"${SSH_CLIENT-UNSET}\"\n",
            "printf 'SSH_TTY=%s\\n' \"${SSH_TTY-UNSET}\"\n",
        );
        let argv = vec!["/bin/sh".to_string(), "-c".to_string(), script.to_string()];
        let mut pane_env = Vec::new();
        append_antigravity_host_default_ssh_strip(AgentKind::Antigravity, &mut pane_env);
        let cmd = build_restart_shell_command_for_preserved_home(
            &user_home,
            AgentKind::Antigravity,
            &cwd,
            &argv,
            &mut pane_env,
            Some(&account_home),
        );

        let expected_home = format!("HOME={}", shell_quote(&account_home.display().to_string()));
        assert_eq!(
            cmd.matches(&expected_home).count(),
            1,
            "HOME must be unique: {cmd}"
        );
        assert!(
            !cmd.contains(&format!(
                "HOME={}",
                shell_quote(&user_home.display().to_string())
            )),
            "isolated restart must not keep host HOME: {cmd}"
        );
        for assignment in [
            "AGY_SHIM_BYPASS=1",
            "AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1",
            "DBUS_SESSION_BUS_ADDRESS=\"disabled:\"",
            "AGY_CLI_DISABLE_AUTO_UPDATE=true",
        ] {
            assert!(cmd.contains(assignment), "missing {assignment}: {cmd}");
        }
        for key in [
            "AGY_SHIM_BYPASS",
            "AGY_CLI_FORCE_FILE_TOKEN_STORAGE",
            "DBUS_SESSION_BUS_ADDRESS",
            "AGY_CLI_DISABLE_AUTO_UPDATE",
        ] {
            assert!(
                !cmd.contains(&format!(" -u {key} ")),
                "isolated restart must not strip managed key {key}: {cmd}"
            );
        }
        let home_at = cmd.find(&expected_home).expect("HOME assignment");
        assert!(
            !cmd[home_at..].contains(" -u "),
            "all -u options must precede HOME: {cmd}"
        );

        let parse = std::process::Command::new("/bin/bash")
            .arg("-n")
            .arg("-c")
            .arg(&cmd)
            .status()
            .expect("bash syntax check");
        assert!(
            parse.success(),
            "generated isolated command must parse: {cmd}"
        );

        let output = std::process::Command::new("/bin/bash")
            .arg("-c")
            .arg(&cmd)
            .env("HOME", "/fixture/parent-home")
            .env("AGY_SHIM_BYPASS", "0")
            .env("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "0")
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/old/bus")
            .env("AGY_CLI_DISABLE_AUTO_UPDATE", "false")
            .env("SSH_CONNECTION", "10.0.0.1 40000 10.0.0.2 22")
            .env("SSH_CLIENT", "10.0.0.1 40000 22")
            .env("SSH_TTY", "/dev/pts/9")
            .output()
            .expect("generated isolated command must run through bash");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(0),
            "stdout={stdout} stderr={stderr} cmd={cmd}"
        );
        assert!(
            stdout.contains(&format!("HOME={}", account_home.display())),
            "{stdout}"
        );
        for line in [
            "SHIM=1",
            "FORCE=1",
            "DBUS=disabled:",
            "DISABLE=true",
            "SSH_CONNECTION=UNSET",
            "SSH_CLIENT=UNSET",
            "SSH_TTY=UNSET",
        ] {
            assert!(stdout.contains(line), "missing {line}: {stdout}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn antigravity_restart_home_env_host_branch_matches_host_prefix_semantics() {
        let tmp = tempdir().unwrap();
        let user_home = tmp.path().join("home");
        let cwd = tmp.path().join("work dir");
        fs::create_dir_all(&user_home).unwrap();
        fs::create_dir_all(&cwd).unwrap();

        let script = concat!(
            "printf 'HOME=%s\\n' \"$HOME\"\n",
            "printf 'SHIM=%s\\n' \"${AGY_SHIM_BYPASS-UNSET}\"\n",
            "printf 'FORCE=%s\\n' \"${AGY_CLI_FORCE_FILE_TOKEN_STORAGE-UNSET}\"\n",
            "printf 'DBUS=%s\\n' \"${DBUS_SESSION_BUS_ADDRESS-UNSET}\"\n",
            "printf 'DISABLE=%s\\n' \"${AGY_CLI_DISABLE_AUTO_UPDATE-UNSET}\"\n",
            "printf 'SSH_CONNECTION=%s\\n' \"${SSH_CONNECTION-UNSET}\"\n",
            "printf 'SSH_CLIENT=%s\\n' \"${SSH_CLIENT-UNSET}\"\n",
            "printf 'SSH_TTY=%s\\n' \"${SSH_TTY-UNSET}\"\n",
        );
        let argv = vec!["/bin/sh".to_string(), "-c".to_string(), script.to_string()];
        let mut pane_env =
            vec![("XDG_RUNTIME_DIR".to_string(), "/run/user/1000".to_string())];
        let cmd = build_restart_shell_command_for_preserved_home(
            &user_home,
            AgentKind::Antigravity,
            &cwd,
            &argv,
            &mut pane_env,
            Some(&user_home),
        );

        let expected_home = format!("HOME={}", shell_quote(&user_home.display().to_string()));
        assert_eq!(
            cmd.matches(&expected_home).count(),
            1,
            "HOME must be unique: {cmd}"
        );
        assert!(cmd.contains("AGY_SHIM_BYPASS=1"), "{cmd}");
        assert!(
            cmd.contains("DBUS_SESSION_BUS_ADDRESS=\"unix:path=/run/user/1000/bus\""),
            "host DBUS must be injected double-quoted when XDG_RUNTIME_DIR is set: {cmd}"
        );
        assert!(
            !cmd.contains("DBUS_SESSION_BUS_ADDRESS='unix:path=/run/user/1000/bus'"),
            "host DBUS must not be single-quoted: {cmd}"
        );
        for key in [
            "AGY_CLI_FORCE_FILE_TOKEN_STORAGE",
            "AGY_CLI_DISABLE_AUTO_UPDATE",
        ] {
            assert!(
                cmd.contains(&format!(" -u {key} ")),
                "host restart must strip {key}: {cmd}"
            );
        }
        for key in ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"] {
            assert!(
                cmd.contains(&format!(" -u {key} ")),
                "host restart must strip {key}: {cmd}"
            );
        }
        for key in ["AGY_SHIM_BYPASS", "DBUS_SESSION_BUS_ADDRESS"] {
            assert!(
                !cmd.contains(&format!(" -u {key} ")),
                "host restart must not redundantly strip {key}: {cmd}"
            );
        }
        let home_at = cmd.find(&expected_home).expect("HOME assignment");
        assert!(
            !cmd[home_at..].contains(" -u "),
            "all -u options must precede HOME: {cmd}"
        );

        let parse = std::process::Command::new("/bin/bash")
            .arg("-n")
            .arg("-c")
            .arg(&cmd)
            .status()
            .expect("bash syntax check");
        assert!(parse.success(), "generated host command must parse: {cmd}");

        let output = std::process::Command::new("/bin/bash")
            .arg("-c")
            .arg(&cmd)
            .env("HOME", "/fixture/parent-home")
            .env("XDG_RUNTIME_DIR", "/run/user/1000")
            .env("AGY_SHIM_BYPASS", "0")
            .env("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1")
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/old/bus")
            .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
            .env("SSH_CONNECTION", "10.0.0.1 40000 10.0.0.2 22")
            .env("SSH_CLIENT", "10.0.0.1 40000 22")
            .env("SSH_TTY", "/dev/pts/9")
            .output()
            .expect("generated host command must run through bash");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(0),
            "stdout={stdout} stderr={stderr} cmd={cmd}"
        );
        assert!(
            stdout.contains(&format!("HOME={}", user_home.display())),
            "{stdout}"
        );
        for line in [
            "SHIM=1",
            "FORCE=UNSET",
            "DBUS=unix:path=/run/user/1000/bus",
            "DISABLE=UNSET",
            "SSH_CONNECTION=UNSET",
            "SSH_CLIENT=UNSET",
            "SSH_TTY=UNSET",
        ] {
            assert!(stdout.contains(line), "missing {line}: {stdout}");
        }

        // 符号链接指向宿主 HOME 时仍须按 canonicalize 结果走宿主分支。
        let linked_home = tmp.path().join("home-link");
        std::os::unix::fs::symlink(&user_home, &linked_home).unwrap();
        let mut linked_env =
            vec![("XDG_RUNTIME_DIR".to_string(), "/run/user/1000".to_string())];
        let linked_cmd = build_restart_shell_command_for_preserved_home(
            &user_home,
            AgentKind::Antigravity,
            &cwd,
            &argv,
            &mut linked_env,
            Some(&linked_home),
        );
        assert!(
            linked_cmd.contains("DBUS_SESSION_BUS_ADDRESS=\"unix:path=/run/user/1000/bus\""),
            "canonicalized host home must use host prefix: {linked_cmd}"
        );
        assert!(
            !linked_cmd.contains("AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1"),
            "canonicalized host home must not use isolated assignments: {linked_cmd}"
        );
    }

    #[test]
    fn antigravity_restart_home_env_none_branch_keeps_existing_command() {
        let tmp = tempdir().unwrap();
        let user_home = tmp.path().join("home");
        let account_home = tmp.path().join("accounts").join("secondary");
        let cwd = tmp.path().join("work dir");
        fs::create_dir_all(&user_home).unwrap();
        fs::create_dir_all(&account_home).unwrap();
        fs::create_dir_all(&cwd).unwrap();
        let argv = vec![
            "agy".to_string(),
            "--conversation".to_string(),
            "sid-1".to_string(),
        ];
        let extra = vec![
            ("KEPT".to_string(), "kept value".to_string()),
            (
                "AGY_CLI_FORCE_FILE_TOKEN_STORAGE".to_string(),
                String::new(),
            ),
        ];
        let expected = build_host_default_shell_cmd_with_env(&user_home, &cwd, &extra, &argv);

        let mut pane_env = extra.clone();
        let cmd = build_restart_shell_command_for_preserved_home(
            &user_home,
            AgentKind::Antigravity,
            &cwd,
            &argv,
            &mut pane_env,
            None,
        );
        assert_eq!(
            cmd, expected,
            "absence of codinghub.agy_home must keep byte-identical default command"
        );
        assert!(!cmd.contains("AGY_SHIM_BYPASS=1"), "{cmd}");
        assert!(
            !cmd.contains("DBUS_SESSION_BUS_ADDRESS=\"unix:path="),
            "{cmd}"
        );

        // 非 Antigravity 即使误传 preserved home 也必须保持默认命令。
        let mut claude_env = Vec::new();
        let claude_cmd = build_restart_shell_command_for_preserved_home(
            &user_home,
            AgentKind::Claude,
            &cwd,
            &argv,
            &mut claude_env,
            Some(&account_home),
        );
        let claude_expected = build_host_default_shell_cmd_with_env(&user_home, &cwd, &[], &argv);
        assert_eq!(claude_cmd, claude_expected);
    }

    #[test]
    fn antigravity_restart_home_env_host_branch_detects_file_token_dual_backend() {
        let tmp = tempdir().unwrap();
        let user_home = tmp.path().join("host-dual");
        let cwd = tmp.path().join("work dir");
        fs::create_dir_all(user_home.join(".gemini").join("antigravity-cli")).unwrap();
        fs::create_dir_all(&cwd).unwrap();

        let script = concat!(
            "printf 'HOME=%s\\n' \"$HOME\"\n",
            "printf 'SHIM=%s\\n' \"${AGY_SHIM_BYPASS-UNSET}\"\n",
            "printf 'FORCE=%s\\n' \"${AGY_CLI_FORCE_FILE_TOKEN_STORAGE-UNSET}\"\n",
            "printf 'DBUS=%s\\n' \"${DBUS_SESSION_BUS_ADDRESS-UNSET}\"\n",
            "printf 'DISABLE=%s\\n' \"${AGY_CLI_DISABLE_AUTO_UPDATE-UNSET}\"\n",
            "printf 'SSH_CONNECTION=%s\\n' \"${SSH_CONNECTION-UNSET}\"\n",
            "printf 'SSH_CLIENT=%s\\n' \"${SSH_CLIENT-UNSET}\"\n",
            "printf 'SSH_TTY=%s\\n' \"${SSH_TTY-UNSET}\"\n",
        );
        let argv = vec!["/bin/sh".to_string(), "-c".to_string(), script.to_string()];

        // 1) 无 antigravity-oauth-token：保持钥匙串默认态（剥除 AGY_CLI_FORCE_FILE_TOKEN_STORAGE）
        let mut keyring_env =
            vec![("XDG_RUNTIME_DIR".to_string(), "/run/user/1000".to_string())];
        let keyring_cmd = build_restart_shell_command_for_preserved_home(
            &user_home,
            AgentKind::Antigravity,
            &cwd,
            &argv,
            &mut keyring_env,
            Some(&user_home),
        );
        assert!(
            keyring_cmd.contains(" -u AGY_CLI_FORCE_FILE_TOKEN_STORAGE "),
            "keyring mode must strip AGY_CLI_FORCE_FILE_TOKEN_STORAGE: {keyring_cmd}"
        );
        assert!(
            !keyring_cmd.contains("AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1"),
            "keyring mode must not set AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1: {keyring_cmd}"
        );

        // 2) 创建占位 antigravity-oauth-token：自动启用文件令牌态，保留 DBUS 且继续剥除 SSH_* 与禁更新开关
        fs::write(
            user_home
                .join(".gemini")
                .join("antigravity-cli")
                .join("antigravity-oauth-token"),
            b"placeholder-token",
        )
        .unwrap();

        let mut file_env =
            vec![("XDG_RUNTIME_DIR".to_string(), "/run/user/1000".to_string())];
        let file_cmd = build_restart_shell_command_for_preserved_home(
            &user_home,
            AgentKind::Antigravity,
            &cwd,
            &argv,
            &mut file_env,
            Some(&user_home),
        );
        let expected_home = format!("HOME={}", shell_quote(&user_home.display().to_string()));
        assert_eq!(file_cmd.matches(&expected_home).count(), 1, "{file_cmd}");
        assert!(file_cmd.contains("AGY_SHIM_BYPASS=1"), "{file_cmd}");
        assert!(
            file_cmd.contains("AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1"),
            "host file-token mode must set AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1: {file_cmd}"
        );
        assert!(
            !file_cmd.contains(" -u AGY_CLI_FORCE_FILE_TOKEN_STORAGE "),
            "host file-token mode must not strip AGY_CLI_FORCE_FILE_TOKEN_STORAGE: {file_cmd}"
        );
        assert!(
            file_cmd.contains("DBUS_SESSION_BUS_ADDRESS=\"unix:path=/run/user/1000/bus\""),
            "host file-token mode must keep host DBUS expansion: {file_cmd}"
        );
        assert!(
            !file_cmd.contains("DBUS_SESSION_BUS_ADDRESS=disabled:"),
            "host file-token mode must not disable DBUS: {file_cmd}"
        );
        assert!(
            file_cmd.contains(" -u AGY_CLI_DISABLE_AUTO_UPDATE "),
            "host file-token mode must continue stripping AGY_CLI_DISABLE_AUTO_UPDATE: {file_cmd}"
        );
        let home_at = file_cmd.find(&expected_home).expect("HOME assignment");
        assert!(
            !file_cmd[home_at..].contains(" -u "),
            "all -u options must precede HOME: {file_cmd}"
        );

        let parse = std::process::Command::new("/bin/bash")
            .arg("-n")
            .arg("-c")
            .arg(&file_cmd)
            .status()
            .expect("bash syntax check");
        assert!(parse.success(), "generated host file-token command must parse: {file_cmd}");

        let output = std::process::Command::new("/bin/bash")
            .arg("-c")
            .arg(&file_cmd)
            .env("HOME", "/fixture/parent-home")
            .env("XDG_RUNTIME_DIR", "/run/user/1000")
            .env("AGY_SHIM_BYPASS", "0")
            .env("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "0")
            .env("DBUS_SESSION_BUS_ADDRESS", "disabled:")
            .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
            .env("SSH_CONNECTION", "10.0.0.1 40000 10.0.0.2 22")
            .env("SSH_CLIENT", "10.0.0.1 40000 22")
            .env("SSH_TTY", "/dev/pts/9")
            .output()
            .expect("generated host file-token command must run through bash");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(0),
            "stdout={stdout} stderr={stderr} cmd={file_cmd}"
        );
        assert!(stdout.contains(&format!("HOME={}", user_home.display())), "{stdout}");
        for line in [
            "SHIM=1",
            "FORCE=1",
            "DBUS=unix:path=/run/user/1000/bus",
            "DISABLE=UNSET",
            "SSH_CONNECTION=UNSET",
            "SSH_CLIENT=UNSET",
            "SSH_TTY=UNSET",
        ] {
            assert!(stdout.contains(line), "missing {line}: {stdout}");
        }
    }

    #[test]
    fn antigravity_host_default_shell_cmd_for_agent_handles_none_restart_and_resume_file_token() {
        let tmp = tempdir().unwrap();
        let user_home = tmp.path().join("host-none-branch");
        let cwd = tmp.path().join("work dir");
        fs::create_dir_all(user_home.join(".gemini").join("antigravity-cli")).unwrap();
        fs::create_dir_all(&cwd).unwrap();
        fs::write(
            user_home
                .join(".gemini")
                .join("antigravity-cli")
                .join("antigravity-oauth-token"),
            b"placeholder-token",
        )
        .unwrap();

        let script = concat!(
            "printf 'HOME=%s\\n' \"$HOME\"\n",
            "printf 'FORCE=%s\\n' \"${AGY_CLI_FORCE_FILE_TOKEN_STORAGE-UNSET}\"\n",
            "printf 'DISABLE=%s\\n' \"${AGY_CLI_DISABLE_AUTO_UPDATE-UNSET}\"\n",
            "printf 'KEPT=%s\\n' \"${KEPT-UNSET}\"\n",
            "printf 'SSH_TTY=%s\\n' \"${SSH_TTY-UNSET}\"\n",
        );
        let argv = vec!["/bin/sh".to_string(), "-c".to_string(), script.to_string()];
        let mut pane_env = vec![
            ("KEPT".to_string(), "ok".to_string()),
            (
                "AGY_CLI_FORCE_FILE_TOKEN_STORAGE".to_string(),
                String::new(),
            ),
        ];
        append_antigravity_host_default_ssh_strip(AgentKind::Antigravity, &mut pane_env);

        // preserved_agy_home = None 分支（含宿主机默认恢复路径同源 helper）
        let cmd = build_restart_shell_command_for_preserved_home(
            &user_home,
            AgentKind::Antigravity,
            &cwd,
            &argv,
            &mut pane_env,
            None,
        );
        assert!(
            cmd.contains("AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1"),
            "None branch with host file token must inject AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1: {cmd}"
        );
        assert!(
            !cmd.contains(" -u AGY_CLI_FORCE_FILE_TOKEN_STORAGE "),
            "None branch with host file token must not strip AGY_CLI_FORCE_FILE_TOKEN_STORAGE: {cmd}"
        );
        assert!(
            !cmd.contains("DBUS_SESSION_BUS_ADDRESS=disabled:"),
            "None branch with host file token must not disable DBUS: {cmd}"
        );

        let expected_home = format!("HOME={}", shell_quote(&user_home.display().to_string()));
        let home_at = cmd.find(&expected_home).expect("HOME assignment");
        assert!(
            !cmd[home_at..].contains(" -u "),
            "all -u options must precede HOME: {cmd}"
        );

        let output = std::process::Command::new("/bin/bash")
            .arg("-c")
            .arg(&cmd)
            .env("HOME", "/fixture/parent-home")
            .env("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "0")
            .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
            .env("SSH_TTY", "/dev/pts/8")
            .output()
            .expect("generated None-branch command must run through bash");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(0),
            "stdout={stdout} stderr={stderr} cmd={cmd}"
        );
        for line in [
            format!("HOME={}", user_home.display()),
            "FORCE=1".to_string(),
            "DISABLE=UNSET".to_string(),
            "KEPT=ok".to_string(),
            "SSH_TTY=UNSET".to_string(),
        ] {
            assert!(stdout.contains(&line), "missing {line}: {stdout}");
        }

        // 非 Antigravity 即使宿主机存在 antigravity-oauth-token，也必须保持剥除且逐字一致。
        let claude_cmd = build_host_default_shell_cmd_for_agent(
            &user_home,
            AgentKind::Claude,
            &cwd,
            &[],
            &argv,
        );
        let claude_expected = build_host_default_shell_cmd_with_env(&user_home, &cwd, &[], &argv);
        assert_eq!(claude_cmd, claude_expected);
    }

    #[test]
    fn antigravity_restart_proc_home_fallback_and_label_sync_are_absolute_only() {
        let tmp = tempdir().unwrap();
        let proc_root = tmp.path().join("proc");
        let pid = 4242u32;
        let pid_dir = proc_root.join(pid.to_string());
        fs::create_dir_all(&pid_dir).unwrap();
        let account_home = tmp.path().join("accounts").join("secondary");
        fs::create_dir_all(&account_home).unwrap();

        let environ = format!(
            "PATH=/usr/bin\0HOME={}\0AGY_SHIM_BYPASS=0\0",
            account_home.display()
        );
        fs::write(pid_dir.join("environ"), environ).unwrap();
        assert_eq!(
            read_home_from_proc_environ(&proc_root, pid),
            Some(account_home.clone())
        );

        fs::write(pid_dir.join("environ"), b"HOME=relative/home\0").unwrap();
        assert_eq!(read_home_from_proc_environ(&proc_root, pid), None);
        fs::write(pid_dir.join("environ"), b"HOME=\0").unwrap();
        assert_eq!(read_home_from_proc_environ(&proc_root, pid), None);
        fs::write(pid_dir.join("environ"), b"PATH=/usr/bin\0").unwrap();
        assert_eq!(read_home_from_proc_environ(&proc_root, pid), None);

        let mut labels = BTreeMap::new();
        sync_antigravity_preserved_home_label(
            AgentKind::Antigravity,
            Some(&account_home),
            &mut labels,
        );
        assert_eq!(
            labels.get("codinghub.agy_home").map(String::as_str),
            Some(account_home.display().to_string().as_str())
        );

        let mut none_labels = BTreeMap::new();
        sync_antigravity_preserved_home_label(AgentKind::Antigravity, None, &mut none_labels);
        assert!(none_labels.is_empty());

        let mut claude_labels = BTreeMap::new();
        sync_antigravity_preserved_home_label(
            AgentKind::Claude,
            Some(&account_home),
            &mut claude_labels,
        );
        assert!(claude_labels.is_empty());
    }

    fn omp_launch_test_state(tmp: &FsPath, sock_path: PathBuf) -> AppState {
        let home = tmp.join("home");
        let data = tmp.join("data");
        fs::create_dir_all(&home).unwrap();
        let config = AppConfig::resolve(
            Some(data),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            None,
            Vec::new(),
        )
        .unwrap();
        config.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&config.data_dir).unwrap();
        let db = Db::open(&config.db_path()).unwrap();
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        AppState {
            config,
            db,
            crypto,
            herdr: HerdrClient::with_socket(home, sock_path),
            oauth,
        }
    }

    fn spawn_omp_launch_mock(
        sock_path: PathBuf,
        cwd: String,
        captured: Arc<Mutex<Option<Value>>>,
    ) -> tokio::task::JoinHandle<()> {
        let listener = UnixListener::bind(&sock_path).unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let cwd = cwd.clone();
                let captured = captured.clone();
                tokio::spawn(async move {
                    let (reader, mut writer) = stream.into_split();
                    let mut reader = BufReader::new(reader);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let Ok(req) = serde_json::from_str::<Value>(&line) else {
                        return;
                    };
                    let method = req["method"].as_str().unwrap_or("");
                    if method == "terminal.run" {
                        *captured.lock().unwrap() = Some(req["params"].clone());
                    }
                    let terminal = json!({
                        "address": "t-omp-host",
                        "name": req["params"]["name"],
                        "labels": req["params"]["labels"],
                        "argv": req["params"]["argv"],
                        "cwd": cwd,
                        "state": "live",
                        "status": { "state": "working", "app": "omp" },
                        "turn": 0,
                        "pid": 4100,
                        "foreground": { "pid": 4101, "argv": ["omp"] }
                    });
                    let result = match method {
                        "terminal.run" | "terminal.get" => terminal,
                        "terminal.read" => json!({
                            "text": "OMP ready",
                            "complete": true,
                            "how": "screen"
                        }),
                        "terminal.send" => json!({ "status": "working", "turn": 1 }),
                        "terminal.rm" => json!({ "removed": "t-omp-host" }),
                        _ => json!({}),
                    };
                    let response = json!({ "jsonrpc": "2.0", "id": req["id"], "result": result });
                    let _ = writer.write_all(format!("{response}\n").as_bytes()).await;
                });
            }
        })
    }

    #[test]
    fn launch_input_profile_id_defaults_to_empty_for_missing_or_null() {
        let omitted: LaunchInstanceInput = serde_json::from_str(
            r#"{"agent":"omp","name":"host omp","cwd":"/tmp"}"#,
        )
        .unwrap();
        assert!(omitted.profile_id.is_empty());
        assert!(omitted.full_access);

        let null: LaunchInstanceInput = serde_json::from_str(
            r#"{"agent":"omp","profileId":null,"name":"host omp","cwd":"/tmp"}"#,
        )
        .unwrap();
        assert!(null.profile_id.is_empty());
    }

    #[tokio::test]
    async fn launch_omp_without_profile_starts_host_instance_and_strips_isolation_env() {
        let tmp = tempdir().unwrap();
        let cwd = tmp.path().join("workspace");
        fs::create_dir_all(&cwd).unwrap();
        let sock_path = tmp.path().join("herdr.sock");
        let captured = Arc::new(Mutex::new(None));
        let server = spawn_omp_launch_mock(
            sock_path.clone(),
            cwd.display().to_string(),
            captured.clone(),
        );
        let state = omp_launch_test_state(tmp.path(), sock_path);

        let (status, Json(view)) = launch_instance(
            State(state.clone()),
            Json(LaunchInstanceInput {
                agent: AgentKind::Omp,
                profile_id: String::new(),
                name: "OMP Host".to_string(),
                cwd: cwd.display().to_string(),
                full_access: true,
                extra_args: None,
                initial_prompt: None,
            }),
        )
        .await
        .unwrap();

        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(view.profile_name.as_deref(), Some("OMP (Host)"));
        assert_eq!(view.labels.get("agent_panel.managed").map(String::as_str), Some("true"));
        assert_eq!(view.labels.get("agent_panel.agent").map(String::as_str), Some("omp"));
        assert_eq!(
            view.labels.get("agent_panel.profile_name").map(String::as_str),
            Some("OMP (Host)")
        );
        assert!(!view.labels.contains_key("agent_panel.profile_id"));
        assert!(!view.labels.contains_key("agent_panel.instance_dir"));

        let params = captured
            .lock()
            .unwrap()
            .clone()
            .expect("terminal.run must be called");
        let argv = params["argv"].as_array().unwrap();
        assert_eq!(argv[0], "/bin/bash");
        assert_eq!(argv[1], "-lc");
        let command = argv[2].as_str().unwrap();
        assert!(!command.starts_with("exec cd "), "{command}");
        assert!(command.contains(" && exec env -u "), "{command}");
        for stripped in [
            "PI_CODING_AGENT_DIR",
            "OMP_AGENT_DIR",
            "OMP_CODING_AGENT_DIR",
            "AGENT_PANEL_INSTANCE_DIR",
        ] {
            assert!(
                command.contains(&format!(" -u {stripped} ")),
                "host shell command must strip {stripped}: {command}"
            );
        }
        assert!(command.contains("HOME="));
        assert!(command.contains("'omp'"));
        assert!(params.get("env").is_none(), "host launch must not inject isolated env");

        // 真实执行生成的命令：mock `omp` 必须被找到，且隔离变量被 env -u 剥除。
        let mock_bin = tmp.path().join("mock_bin");
        fs::create_dir_all(&mock_bin).unwrap();
        let omp_mock = mock_bin.join("omp");
        fs::write(
            &omp_mock,
            "#!/bin/sh\n\
             if [ \"$1\" = \"--version\" ]; then\n\
               echo 'omp mock'\n\
               exit 0\n\
             fi\n\
             echo \"PWD=$PWD\"\n\
             echo \"OMP_AGENT_DIR=${OMP_AGENT_DIR:-UNSET}\"\n\
             echo \"OMP_CODING_AGENT_DIR=${OMP_CODING_AGENT_DIR:-UNSET}\"\n\
             echo \"HOME=$HOME\"\n\
             exit 0\n",
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&omp_mock, fs::Permissions::from_mode(0o755)).unwrap();
        }
        // `/bin/bash -lc` 会先读 /etc/profile（Debian 系会重置 PATH），
        // 这里在隔离 HOME 的 login profile 里补回 mock_bin，确保真实执行命中 mock。
        let isolated_home = state.config.user_home.clone();
        fs::write(
            isolated_home.join(".bash_profile"),
            format!("export PATH={}:$PATH\n", shell_quote(&mock_bin.display().to_string())),
        )
        .unwrap();
        let output = std::process::Command::new("/bin/bash")
            .arg("-lc")
            .arg(command)
            .env("PATH", format!("{}:/usr/bin:/bin", mock_bin.display()))
            .env("OMP_AGENT_DIR", "/bad/omp")
            .env("OMP_CODING_AGENT_DIR", "/bad/omp2")
            .env("HOME", &isolated_home)
            .output()
            .expect("host-default shell command must be executable");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(0),
            "stdout={stdout} stderr={stderr} command={command}"
        );
        assert!(stdout.contains(&format!("PWD={}", cwd.display())), "{stdout}");
        assert!(stdout.contains("OMP_AGENT_DIR=UNSET"), "{stdout}");
        assert!(stdout.contains("OMP_CODING_AGENT_DIR=UNSET"), "{stdout}");
        assert!(
            stdout.contains(&format!("HOME={}", isolated_home.display())),
            "{stdout}"
        );
        assert_eq!(
            params["labels"]["agent_panel.profile_name"],
            "OMP (Host)"
        );

        let records = state.db.list_instances().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].agent, AgentKind::Omp);
        assert_eq!(records[0].profile_id, "");
        assert_eq!(records[0].profile_name, "OMP (Host)");
        assert_eq!(records[0].profile_dir, "");
        assert!(!state.config.user_home.join(".omp").join("agent").exists());
        assert_eq!(
            fs::read_dir(state.config.instances_dir()).unwrap().count(),
            0,
            "host OMP launch must not create an isolated instance directory"
        );

        server.abort();
    }

    #[tokio::test]
    async fn launch_non_omp_with_empty_profile_id_is_rejected() {
        let tmp = tempdir().unwrap();
        let cwd = tmp.path().join("workspace");
        fs::create_dir_all(&cwd).unwrap();
        let state = omp_launch_test_state(tmp.path(), tmp.path().join("missing.sock"));

        let err = launch_instance(
            State(state),
            Json(LaunchInstanceInput {
                agent: AgentKind::Claude,
                profile_id: String::new(),
                name: "claude host".to_string(),
                cwd: cwd.display().to_string(),
                full_access: true,
                extra_args: None,
                initial_prompt: None,
            }),
        )
        .await
        .expect_err("non-omp empty profileId must be rejected");

        assert_eq!(err.status, StatusCode::BAD_REQUEST);
        assert_eq!(err.message, "profileId 不能为空");
    }

    #[test]
    fn panel_mail_inject_merges_settings_strips_ne_and_skips_dup_remote() {
        let inject = PanelMailInject {
            argv: vec![
                "--settings".into(),
                r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"node hook.mjs"}]}]}}"#
                    .into(),
                "-ne".into(),
                "--no-extensions".into(),
                "--remote".into(),
                "unix:///tmp/injected.sock".into(),
                "--append-flag".into(),
                "value".into(),
            ],
            env: BTreeMap::from([
                ("EDITOR".into(), "/bin/editor".into()),
                ("VISUAL".into(), "/bin/visual".into()),
                ("CODINGHUB_WATCH_DIR".into(), "/run/watch".into()),
                ("HOME".into(), "/should-not-overwrite".into()),
            ]),
            files: Vec::new(),
            strip_flags: vec!["-ne".into(), "--no-extensions".into()],
            restart_argv: Vec::new(),
        };

        let mut argv = vec![
            "codex-pane-launch.sh".into(),
            "codex".into(),
            "-ne".into(),
            "--no-extensions".into(),
            "--settings".into(),
            r#"{"promptSuggestionEnabled":false}"#.into(),
        ];
        let mut env_map = HashMap::from([("HOME".to_string(), "/iso/home".to_string())]);
        apply_panel_mail_inject(&mut argv, &mut env_map, &inject);

        // 禁扩展旗标两侧都被剥除
        assert!(!argv.iter().any(|t| t == "-ne" || t == "--no-extensions"));
        // --settings 深度合并为单个，既有键与新增 hooks.Stop 都保留
        assert_eq!(argv.iter().filter(|t| *t == "--settings").count(), 1);
        let settings_idx = argv.iter().position(|t| t == "--settings").unwrap();
        let settings: Value = serde_json::from_str(&argv[settings_idx + 1]).unwrap();
        assert_eq!(settings["promptSuggestionEnabled"], json!(false));
        assert!(settings["hooks"]["Stop"].is_array());
        // pane 包装下不重复注入 --remote
        assert!(!argv
            .iter()
            .any(|t| t == "--remote" || t.starts_with("--remote=")));
        // 其余参数保序追加
        assert!(argv
            .windows(2)
            .any(|w| w[0] == "--append-flag" && w[1] == "value"));
        // env 只补缺失键，不覆盖既有隔离变量
        assert_eq!(env_map.get("HOME").map(String::as_str), Some("/iso/home"));
        assert_eq!(env_map.get("EDITOR").map(String::as_str), Some("/bin/editor"));
        assert_eq!(env_map.get("VISUAL").map(String::as_str), Some("/bin/visual"));
        assert_eq!(
            env_map.get("CODINGHUB_WATCH_DIR").map(String::as_str),
            Some("/run/watch")
        );

        // Vec<(String, String)> 薄包装：保留既有顺序与值，仅追加缺失键
        let mut env_list = vec![
            ("HOME".to_string(), "/iso/home".to_string()),
            (
                "CODINGHUB_PANE_FULL_ACCESS_FLAGS".to_string(),
                "--custom-bypass".to_string(),
            ),
        ];
        let mut argv_list = vec!["omp".to_string(), "-ne".to_string()];
        apply_panel_mail_inject_with_env_list(&mut argv_list, &mut env_list, &inject);
        assert_eq!(env_list[0], ("HOME".to_string(), "/iso/home".to_string()));
        assert_eq!(
            env_list[1],
            (
                "CODINGHUB_PANE_FULL_ACCESS_FLAGS".to_string(),
                "--custom-bypass".to_string()
            )
        );
        assert!(env_list.iter().any(|(k, v)| k == "EDITOR" && v == "/bin/editor"));
        assert_eq!(
            env_list.iter().filter(|(k, _)| k == "HOME").count(),
            1,
            "HOME must never be duplicated or overridden"
        );
        assert!(!argv_list.iter().any(|t| t == "-ne"));
    }

    #[test]
    fn panel_mail_inject_materializes_files_safely_and_rejects_traversal() {
        let tmp = tempdir().unwrap();
        let cwd = tmp.path().join("workspace");
        fs::create_dir_all(&cwd).unwrap();

        let files = vec![
            PanelMailInjectFile {
                path: ".opencode/plugins/codinghub-mail/index.ts".into(),
                content: "export default { id: 'codinghub-mail' };\n".into(),
                mode: Some(0o600),
            },
            PanelMailInjectFile {
                path: ".opencode/default-mode.txt".into(),
                content: "default 0644\n".into(),
                mode: None,
            },
        ];
        let written = materialize_panel_mail_files(&cwd, &files).unwrap();
        let root = fs::canonicalize(&cwd).unwrap();
        assert_eq!(
            written,
            vec![
                root.join(".opencode/plugins/codinghub-mail/index.ts"),
                root.join(".opencode/default-mode.txt"),
            ]
        );
        assert_eq!(
            fs::read_to_string(&written[0]).unwrap(),
            "export default { id: 'codinghub-mail' };\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&written[0]).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
            let default_mode = fs::metadata(&written[1]).unwrap().permissions().mode() & 0o777;
            assert_eq!(default_mode, 0o644);
        }

        for bad_path in ["../escape", "/abs/escape", "a/../../escape", ".."] {
            let err = materialize_panel_mail_files(
                &cwd,
                &[PanelMailInjectFile {
                    path: bad_path.into(),
                    content: "escape\n".into(),
                    mode: None,
                }],
            )
            .expect_err("traversal/absolute path must be rejected");
            assert!(
                err.to_string().contains("邮局注入文件"),
                "unexpected error for {bad_path}: {err}"
            );
        }
        assert!(!tmp.path().join("escape").exists());
        assert!(!root.join("escape").exists());
        assert_eq!(
            fs::read_dir(&cwd).unwrap().count(),
            1,
            "only the valid .opencode directory may be created"
        );
    }

    #[test]
    fn panel_mail_inject_invokes_real_engines_mjs_for_all_six_engines() {
        let script_path =
            FsPath::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/engines.mjs");
        assert!(
            script_path.is_file(),
            "engines.mjs must exist at {}",
            script_path.display()
        );
        let tmp = tempdir().unwrap();
        let cwd = tmp.path();

        let claude = resolve_panel_mail_inject_from_script(
            &script_path,
            "claude",
            "panel-mail-inject-test",
            cwd,
        )
        .expect("claude mail inject");
        let settings_idx = claude
            .argv
            .iter()
            .position(|t| t == "--settings")
            .expect("claude must inject --settings");
        let settings: Value = serde_json::from_str(&claude.argv[settings_idx + 1]).unwrap();
        assert!(
            settings["hooks"]["Stop"].is_array(),
            "claude --settings must carry hooks.Stop: {settings}"
        );
        assert!(claude.env.contains_key("CODINGHUB_CLAUDE_HOOK_SPOOL"));

        let codex = resolve_panel_mail_inject_from_script(
            &script_path,
            "codex",
            "panel-mail-inject-test",
            cwd,
        )
        .expect("codex mail inject");
        assert!(codex.env.contains_key("EDITOR"));
        assert!(codex.env.contains_key("CODINGHUB_CODEX_APP_SERVER_URL"));

        let agy = resolve_panel_mail_inject_from_script(
            &script_path,
            "agy",
            "panel-mail-inject-test",
            cwd,
        )
        .expect("agy mail inject");
        assert!(agy.env.contains_key("CODINGHUB_WATCH_DIR"));
        assert!(agy.env.contains_key("EDITOR"));

        let pi = resolve_panel_mail_inject_from_script(
            &script_path,
            "pi",
            "panel-mail-inject-test",
            cwd,
        )
        .expect("pi mail inject");
        assert!(pi.argv.iter().any(|t| t == "-e"));
        assert!(pi.env.contains_key("CODINGHUB_EXT_INBOX_DIR"));
        assert!(pi.strip_flags.iter().any(|f| f == "-ne"));

        let omp = resolve_panel_mail_inject_from_script(
            &script_path,
            "omp",
            "panel-mail-inject-test",
            cwd,
        )
        .expect("omp mail inject");
        assert!(omp.argv.iter().any(|t| t == "-e"));
        assert!(omp.env.contains_key("CODINGHUB_EXT_INBOX_DIR"));
        assert!(omp.env.contains_key("CODINGHUB_WATCH_DIR"));

        let opencode = resolve_panel_mail_inject_from_script(
            &script_path,
            "opencode",
            "panel-mail-inject-test",
            cwd,
        )
        .expect("opencode mail inject");
        assert!(opencode
            .files
            .iter()
            .any(|file| file.path == ".opencode/plugins/codinghub-mail/index.ts"));
    }

    #[test]
    fn panel_mail_inject_parses_restart_argv_and_defaults_empty() {
        let tmp = tempdir().unwrap();
        let cwd = tmp.path().join("workspace");
        fs::create_dir_all(&cwd).unwrap();

        let with_restart = tmp.path().join("engines-with-restart.mjs");
        write_panel_mail_inject_restart_mock(
            &with_restart,
            Some(&["-i".to_string(), "boot watch".to_string()]),
        );
        let inject =
            resolve_panel_mail_inject_from_script(&with_restart, "agy", "seat", &cwd).unwrap();
        assert_eq!(
            inject.restart_argv,
            vec!["-i".to_string(), "boot watch".to_string()]
        );

        let without_restart = tmp.path().join("engines-without-restart.mjs");
        write_panel_mail_inject_restart_mock(&without_restart, None);
        let inject =
            resolve_panel_mail_inject_from_script(&without_restart, "claude", "seat", &cwd)
                .unwrap();
        assert!(
            inject.restart_argv.is_empty(),
            "missing restartArgv must default to empty: {:?}",
            inject.restart_argv
        );
        assert!(PanelMailInject::default().restart_argv.is_empty());
    }

    #[derive(Clone)]
    struct RestartMockSpec {
        sock_path: PathBuf,
        old_address: String,
        seat_name: String,
        old_argv: Vec<String>,
        cwd: String,
        home: String,
        screen_text: String,
        // 模拟 omp 启动时 `--model` 回写 config.yml；send_text 后写入篡改内容。
        rewrite_config: Option<(PathBuf, Vec<u8>)>,
    }

    /// fake herdr：旧终端为非 shell 的 Agent 进程（走重启重建分支），`terminal.run`
    /// 返回就绪空壳，`terminal.send` 记录实际注入的重启命令。send 后新终端前台
    /// 切换为 Agent，供重启探活确认未秒退。
    fn spawn_restart_mail_inject_mock(
        spec: RestartMockSpec,
        sent: Arc<Mutex<Vec<String>>>,
    ) -> tokio::task::JoinHandle<()> {
        let listener = UnixListener::bind(&spec.sock_path).unwrap();
        let launched = Arc::new(AtomicBool::new(false));
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let spec = spec.clone();
                let sent = sent.clone();
                let launched = launched.clone();
                tokio::spawn(async move {
                    let (reader, mut writer) = stream.into_split();
                    let mut reader = BufReader::new(reader);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let Ok(req) = serde_json::from_str::<Value>(&line) else {
                        return;
                    };
                    let method = req["method"].as_str().unwrap_or("");
                    let params = req["params"].clone();
                    let target = params["terminal"].as_str().unwrap_or("");
                    let labels = json!({ "codinghub.agy_home": spec.home });
                    let fresh_shell = json!({
                        "address": target,
                        "name": spec.seat_name,
                        "labels": labels,
                        "argv": ["/bin/bash"],
                        "cwd": spec.cwd,
                        "state": "live",
                        "pid": 4200,
                        "foreground": { "pid": 4200, "argv": ["/bin/bash"] }
                    });
                    let launched_agent = json!({
                        "address": target,
                        "name": spec.seat_name,
                        "labels": labels,
                        "argv": spec.old_argv,
                        "cwd": spec.cwd,
                        "state": "live",
                        "status": { "state": "working" },
                        "turn": 0,
                        "pid": 4200,
                        "foreground": { "pid": 4201, "argv": spec.old_argv }
                    });
                    let result = match method {
                        "terminal.list" => json!({ "terminals": [] }),
                        "terminal.get" => {
                            if target == spec.old_address {
                                json!({
                                    "address": spec.old_address,
                                    "name": spec.seat_name,
                                    "labels": labels,
                                    "argv": spec.old_argv,
                                    "cwd": spec.cwd,
                                    "state": "live",
                                    "status": { "state": "working" },
                                    "turn": 0,
                                    "pid": 4100,
                                    "foreground": { "pid": 4101, "argv": spec.old_argv }
                                })
                            } else if launched.load(Ordering::SeqCst) {
                                launched_agent
                            } else {
                                fresh_shell
                            }
                        }
                        "terminal.read" => json!({
                            "text": spec.screen_text,
                            "complete": true,
                            "how": "screen"
                        }),
                        "terminal.run" => json!({
                            "address": "t-restart-new",
                            "name": params["name"],
                            "labels": params["labels"],
                            "argv": params["argv"],
                            "cwd": params["cwd"],
                            "state": "live",
                            "pid": 4200,
                            "foreground": { "pid": 4200, "argv": ["/bin/bash"] }
                        }),
                        "terminal.send" => {
                            sent.lock()
                                .unwrap()
                                .push(params["text"].as_str().unwrap_or("").to_string());
                            if let Some((path, bytes)) = spec.rewrite_config.as_ref() {
                                fs::write(path, bytes).unwrap();
                            }
                            launched.store(true, Ordering::SeqCst);
                            json!({ "ok": true })
                        }
                        _ => json!({ "ok": true }),
                    };
                    let response = json!({ "jsonrpc": "2.0", "id": req["id"], "result": result });
                    let _ = writer.write_all(format!("{response}\n").as_bytes()).await;
                    let _ = writer.flush().await;
                });
            }
        })
    }

    #[tokio::test]
    async fn restart_instance_panel_mail_inject_covers_all_six_engines() {
        let engines_mjs = FsPath::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/engines.mjs");
        assert!(
            engines_mjs.is_file(),
            "engines.mjs must exist at {}",
            engines_mjs.display()
        );

        let cases = [
            (AgentKind::Claude, "claude", "claude"),
            (AgentKind::Codex, "codex", "codex"),
            (AgentKind::Antigravity, "agy", "agy"),
            (AgentKind::Pi, "pi", "pi"),
            (AgentKind::Omp, "omp", "omp"),
            (AgentKind::Opencode, "opencode", "opencode"),
        ];

        for (agent, engine_id, binary) in cases {
            let tmp = tempdir().unwrap();
            let cwd = tmp.path().join("workspace");
            fs::create_dir_all(&cwd).unwrap();
            let sock_path = tmp.path().join("herdr-restart-mail.sock");
            let sent: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
            let seat_name = format!("{PANEL_MAIL_INJECT_TEST_SEAT_PREFIX}{engine_id}");
            let state = omp_launch_test_state(tmp.path(), sock_path.clone());
            let server = spawn_restart_mail_inject_mock(
                RestartMockSpec {
                    sock_path,
                    old_address: "t-old".to_string(),
                    seat_name: seat_name.clone(),
                    old_argv: vec![binary.to_string()],
                    cwd: cwd.display().to_string(),
                    home: state.config.user_home.display().to_string(),
                    screen_text: "agent ready\n".to_string(),
                    rewrite_config: None,
                },
                sent.clone(),
            );

            // Pi：恢复参数故意带 `-ne` / `--no-extensions`，验证重启路径同样执行
            // stripFlags，且注入的 `-e` 扩展仍然保留。
            if agent == AgentKind::Pi {
                let repo_engines =
                    FsPath::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/engines.json");
                let mut registry: Value =
                    serde_json::from_str(&fs::read_to_string(repo_engines).unwrap()).unwrap();
                registry["engines"]["pi"]["resumeCmd"]["standard"] =
                    json!("{binary} -ne --no-extensions --session {id}");
                registry["engines"]["pi"]["resumeCmd"]["fullAccess"] =
                    json!("{binary} {fullAccessFlags} -ne --no-extensions --session {id}");
                fs::write(
                    state.config.data_dir.join("engines.json"),
                    registry.to_string(),
                )
                .unwrap();
            }

            let session_id = format!("ses-{engine_id}");
            let (status, Json(view)) = restart_instance(
                State(state.clone()),
                Path("t-old".to_string()),
                Some(Json(RestartInstanceRequest {
                    session_id: Some(session_id.clone()),
                    full_access: true,
                })),
            )
            .await
            .unwrap_or_else(|err| panic!("{engine_id} restart failed: {err:?}"));

            assert_eq!(status, StatusCode::OK, "{engine_id}");
            assert_eq!(view.session_id.as_deref(), Some(session_id.as_str()));
            assert_eq!(view.reused_shell, Some(false), "{engine_id}");
            server.abort();

            let texts = sent.lock().unwrap();
            let cmd = texts
                .last()
                .unwrap_or_else(|| panic!("{engine_id} restart must inject a shell command"));
            assert!(
                cmd.contains(&seat_name),
                "{engine_id} restart command must carry the seat name / injected env: {cmd}"
            );

            match agent {
                AgentKind::Claude => {
                    assert!(cmd.contains("--settings"), "claude --settings: {cmd}");
                    // 重启命令中的 settings 为 shell 单引号包裹的 JSON，剥壳后解析。
                    let marker = "'--settings' '";
                    let start = cmd
                        .find(marker)
                        .map(|idx| idx + marker.len())
                        .expect("claude --settings must be shell-quoted");
                    let end = cmd[start..]
                        .find('\'')
                        .map(|idx| start + idx)
                        .expect("claude --settings JSON must be closed");
                    let settings: Value = serde_json::from_str(&cmd[start..end]).unwrap();
                    assert!(
                        settings["hooks"]["Stop"].is_array(),
                        "claude --settings must carry hooks.Stop: {settings}"
                    );
                    assert!(
                        cmd.contains("CODINGHUB_CLAUDE_HOOK_SPOOL='"),
                        "claude env must carry CODINGHUB_CLAUDE_HOOK_SPOOL: {cmd}"
                    );
                }
                AgentKind::Codex => {
                    assert!(cmd.contains("EDITOR='"), "codex EDITOR: {cmd}");
                    assert!(
                        cmd.contains("CODINGHUB_CODEX_APP_SERVER_URL='"),
                        "codex app server env: {cmd}"
                    );
                }
                AgentKind::Antigravity => {
                    assert!(
                        cmd.contains("CODINGHUB_WATCH_DIR='"),
                        "agy watch dir env: {cmd}"
                    );
                    assert!(cmd.contains("EDITOR='"), "agy EDITOR: {cmd}");
                }
                AgentKind::Pi => {
                    assert!(cmd.contains("'-e'"), "pi extension argv: {cmd}");
                    assert!(
                        cmd.contains("CODINGHUB_EXT_INBOX_DIR='"),
                        "pi ext inbox env: {cmd}"
                    );
                    assert!(!cmd.contains("-ne"), "pi must strip -ne: {cmd}");
                    assert!(
                        !cmd.contains("--no-extensions"),
                        "pi must strip --no-extensions: {cmd}"
                    );
                }
                AgentKind::Omp => {
                    assert!(cmd.contains("'-e'"), "omp extension argv: {cmd}");
                    assert!(
                        cmd.contains("CODINGHUB_EXT_INBOX_DIR='"),
                        "omp ext inbox env: {cmd}"
                    );
                    assert!(
                        cmd.contains("CODINGHUB_WATCH_DIR='"),
                        "omp watch dir env: {cmd}"
                    );
                }
                AgentKind::Opencode => {
                    assert!(
                        cmd.contains("CODINGHUB_OPENCODE_PLUGIN_DIR='"),
                        "opencode plugin dir env: {cmd}"
                    );
                    let plugin = cwd.join(".opencode/plugins/codinghub-mail/index.ts");
                    assert!(
                        plugin.is_file(),
                        "opencode plugin file must be materialized at {}",
                        plugin.display()
                    );
                    let content = fs::read_to_string(&plugin).unwrap();
                    assert!(
                        content.contains("CODINGHUB_OPENCODE_PLUGIN_DIR"),
                        "opencode plugin must read the injected plugin dir env"
                    );
                }
                other => panic!("unexpected agent in restart mail inject test: {other}"),
            }
        }
    }

    /// 生成临时 mock `engines.mjs`：`--mail-inject` 返回可选的 `restartArgv`，
    /// `--resume-runtime` 返回空 `extraArgs`（按原样续接），用于验证 Rust 侧
    /// 只透传脚本输出、不硬编码任何引擎名。
    fn write_panel_mail_inject_restart_mock(script_path: &FsPath, restart_argv: Option<&[String]>) {
        let restart_field = restart_argv
            .map(|args| format!(", restartArgv: {}", serde_json::to_string(args).unwrap()))
            .unwrap_or_default();
        let script = format!(
            r#"#!/usr/bin/env node
'use strict';
const args = process.argv.slice(2);
if (args[0] === '--mail-inject') {{
  process.stdout.write(JSON.stringify({{
    ok: true,
    engine: args[1],
    argv: [],
    env: {{}},
    files: [],
    stripFlags: []{restart_field}
  }}) + '\n');
  process.exit(0);
}}
if (args[0] === '--resume-runtime') {{
  process.stdout.write(JSON.stringify({{ ok: true, extraArgs: [] }}) + '\n');
  process.exit(0);
}}
process.stderr.write('unsupported args: ' + JSON.stringify(args) + '\n');
process.exit(2);
"#
        );
        fs::write(script_path, script).unwrap();
    }

    #[tokio::test]
    async fn restart_instance_appends_mail_inject_restart_argv_into_resume_command() {
        let prompt = "boot watch\nwith \"double\" quotes and it's $HOME `date`";
        let cases: Vec<(&str, Option<Vec<String>>, bool)> = vec![
            (
                "nonempty",
                Some(vec!["-i".to_string(), prompt.to_string()]),
                true,
            ),
            ("empty", Some(Vec::new()), false),
            ("omitted", None, false),
        ];

        for (label, restart_argv, expect_prompt) in cases {
            let tmp = tempdir().unwrap();
            let cwd = tmp.path().join("workspace");
            fs::create_dir_all(&cwd).unwrap();
            let sock_path = tmp.path().join("herdr-restart-arg.sock");
            let sent: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
            let seat_name = format!("{PANEL_MAIL_INJECT_TEST_SEAT_PREFIX}{label}");
            let state = omp_launch_test_state(tmp.path(), sock_path.clone());

            let repo_engines =
                FsPath::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/engines.json");
            fs::copy(repo_engines, state.config.data_dir.join("engines.json")).unwrap();
            write_panel_mail_inject_restart_mock(
                &state.config.data_dir.join("engines.mjs"),
                restart_argv.as_deref(),
            );

            let server = spawn_restart_mail_inject_mock(
                RestartMockSpec {
                    sock_path,
                    old_address: "t-old".to_string(),
                    seat_name: seat_name.clone(),
                    old_argv: vec!["agy".to_string()],
                    cwd: cwd.display().to_string(),
                    home: state.config.user_home.display().to_string(),
                    screen_text: "agent ready\n".to_string(),
                    rewrite_config: None,
                },
                sent.clone(),
            );

            let session_id = format!("ses-restart-arg-{label}");
            let (status, Json(view)) = restart_instance(
                State(state.clone()),
                Path("t-old".to_string()),
                Some(Json(RestartInstanceRequest {
                    session_id: Some(session_id.clone()),
                    full_access: true,
                })),
            )
            .await
            .unwrap_or_else(|err| panic!("{label} restart failed: {err:?}"));
            assert_eq!(status, StatusCode::OK, "{label}");
            assert_eq!(view.session_id.as_deref(), Some(session_id.as_str()));
            assert_eq!(view.reused_shell, Some(false), "{label}");
            server.abort();

            let texts = sent.lock().unwrap();
            let cmd = texts
                .last()
                .unwrap_or_else(|| panic!("{label} restart must inject a shell command"));
            assert!(
                cmd.contains(&format!("'--conversation' '{session_id}'")),
                "{label} base resume command must stay intact: {cmd}"
            );
            if expect_prompt {
                assert!(
                    cmd.contains(&format!("'-i' {}", shell_quote(prompt))),
                    "{label} restart command must carry safely quoted -i prompt: {cmd}"
                );
            } else {
                assert!(
                    !cmd.contains("'-i'"),
                    "{label} restart command must not carry -i: {cmd}"
                );
            }
        }
    }

    /// 生成临时 mock `engines.mjs`：`--resume-runtime` 按引擎返回固定 JSON（可选把
    /// 实际 argv 与屏幕快照内容写到 `log_dir`），`--mail-inject` 返回空注入。
    fn write_panel_resume_runtime_mock(
        script_path: &FsPath,
        outputs: &Value,
        log_dir: Option<&FsPath>,
    ) {
        let outputs_json = serde_json::to_string(outputs).unwrap();
        let log_dir_literal = match log_dir {
            Some(dir) => format!(
                "const logDir = {};",
                serde_json::to_string(&dir.display().to_string()).unwrap()
            ),
            None => "const logDir = null;".to_string(),
        };
        let script = format!(
            r#"#!/usr/bin/env node
'use strict';
import fs from 'node:fs';
import path from 'node:path';
const args = process.argv.slice(2);
const outputs = {outputs_json};
{log_dir_literal}
function argValue(name) {{
  const i = args.indexOf(name);
  return i >= 0 ? args[i + 1] : null;
}}
if (args[0] === '--mail-inject') {{
  process.stdout.write(JSON.stringify({{ ok: true, argv: [], env: {{}}, files: [], stripFlags: [] }}) + '\n');
  process.exit(0);
}}
if (args[0] === '--resume-runtime') {{
  const engine = args[1];
  const screenFile = argValue('--screen-file');
  let screenText = null;
  if (screenFile) {{
    try {{ screenText = fs.readFileSync(screenFile, 'utf8'); }}
    catch (err) {{ screenText = 'READ_ERROR:' + err.message; }}
  }}
  if (logDir) {{
    fs.mkdirSync(logDir, {{ recursive: true }});
    fs.writeFileSync(
      path.join(logDir, engine + '.json'),
      JSON.stringify({{ args: args, screenText: screenText, screenFile: screenFile }})
    );
  }}
  const out = outputs[engine] || {{ ok: false, extraArgs: [], reason: 'unknown engine ' + engine }};
  process.stdout.write(JSON.stringify(out) + '\n');
  process.exit(0);
}}
process.stderr.write('unsupported args: ' + JSON.stringify(args) + '\n');
process.exit(2);
"#
        );
        fs::write(script_path, script).unwrap();
    }

    fn resume_runtime_output_for(engine_id: &str, omp_config_path: Option<&FsPath>) -> Value {
        match engine_id {
            "claude" => json!({
                "ok": true,
                "model": "claude-opus-4-6",
                "effort": "max",
                "extraArgs": ["--model", "claude-opus-4-6", "--effort", "max"]
            }),
            "codex" => json!({
                "ok": true,
                "model": "gpt-5.3-codex",
                "effort": "high",
                "extraArgs": [
                    "--model",
                    "gpt-5.3-codex",
                    "-c",
                    "model_reasoning_effort=high"
                ]
            }),
            "agy" => json!({
                "ok": true,
                "model": "Gemini 4 Hydrogen",
                "effort": "low",
                // I-223 / C297：agy 档位展示在 --settings JSON 的 model 显示名内，绝不单独出 --effort。
                "extraArgs": ["--settings", "{\"model\":\"Gemini 4 Hydrogen (Low)\"}"]
            }),
            "pi" => json!({
                "ok": true,
                "model": "anthropic/claude-sonnet-4",
                "effort": "high",
                "extraArgs": [
                    "--model",
                    "anthropic/claude-sonnet-4",
                    "--thinking",
                    "high"
                ]
            }),
            "omp" => json!({
                "ok": true,
                "model": "gpt-5.3-codex",
                "effort": "high",
                "extraArgs": ["--model", "gpt-5.3-codex", "--thinking", "high"],
                "preserveConfigYml": true,
                "ompConfigPath": omp_config_path
                    .expect("omp case must provide config path")
                    .display()
                    .to_string()
            }),
            "kimi" => json!({
                "ok": true,
                "model": "kimi-k3",
                "effort": "high",
                // engines.json 无 effortFlag：档位只解析不入 CLI。
                "extraArgs": ["--model", "kimi-k3"]
            }),
            "opencode" => json!({
                "ok": true,
                "model": null,
                "effort": null,
                "extraArgs": [],
                "reason": "opencode 不支持 CLI 模型/档位参数（等待轨道 B）"
            }),
            other => panic!("unexpected engine in resume runtime test: {other}"),
        }
    }

    #[test]
    fn panel_resume_runtime_assembles_model_flags_for_all_seven_engines() {
        let tmp = tempdir().unwrap();
        let cwd = tmp.path().join("work");
        fs::create_dir_all(&cwd).unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let iso_dir = tmp.path().join("instances").join("iso-1");
        fs::create_dir_all(&iso_dir).unwrap();
        let config = AppConfig::resolve(
            Some(tmp.path().join("data")),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            None,
            Vec::new(),
        )
        .unwrap();
        config.ensure_dirs().unwrap();

        let omp_config_path = tmp.path().join("omp-host").join("config.yml");
        let outputs = json!({
            "claude": resume_runtime_output_for("claude", None),
            "codex": resume_runtime_output_for("codex", None),
            "agy": resume_runtime_output_for("agy", None),
            "pi": resume_runtime_output_for("pi", None),
            "omp": resume_runtime_output_for("omp", Some(&omp_config_path)),
            "kimi": resume_runtime_output_for("kimi", None),
            "opencode": resume_runtime_output_for("opencode", None)
        });
        let script_path = tmp.path().join("engines.mjs");
        let log_dir = tmp.path().join("runtime-logs");
        write_panel_resume_runtime_mock(&script_path, &outputs, Some(&log_dir));

        let cases: Vec<(&str, AgentKind, Vec<&str>)> = vec![
            (
                "claude",
                AgentKind::Claude,
                vec!["--model", "claude-opus-4-6", "--effort", "max"],
            ),
            (
                "codex",
                AgentKind::Codex,
                vec![
                    "--model",
                    "gpt-5.3-codex",
                    "-c",
                    "model_reasoning_effort=high",
                ],
            ),
            (
                "agy",
                AgentKind::Antigravity,
                vec!["--settings", "{\"model\":\"Gemini 4 Hydrogen (Low)\"}"],
            ),
            (
                "pi",
                AgentKind::Pi,
                vec![
                    "--model",
                    "anthropic/claude-sonnet-4",
                    "--thinking",
                    "high",
                ],
            ),
            (
                "omp",
                AgentKind::Omp,
                vec!["--model", "gpt-5.3-codex", "--thinking", "high"],
            ),
            ("kimi", AgentKind::Kimi, vec!["--model", "kimi-k3"]),
            ("opencode", AgentKind::Opencode, vec![]),
        ];

        for (engine_id, agent, expected_extra) in cases {
            let screen_text = format!("line one for {engine_id}\nmodel: Existing\n");
            let probe = PanelResumeRuntimeProbe {
                fg_pid: Some(4321),
                term_pid: Some(4300),
                fg_argv: vec![
                    engine_id.to_string(),
                    "--resume".to_string(),
                    "sid-old".to_string(),
                ],
                screen_text: Some(screen_text.clone()),
                config_dir: Some(iso_dir.clone()),
                home: Some(home.clone()),
            };
            let runtime = resolve_panel_resume_runtime_from_script(
                &script_path,
                engine_id,
                "sid-1",
                &cwd,
                &probe,
            )
            .unwrap_or_else(|err| panic!("{engine_id} resume runtime failed: {err:#}"));

            assert_eq!(
                runtime.extra_args,
                expected_extra
                    .iter()
                    .map(|token| token.to_string())
                    .collect::<Vec<_>>(),
                "{engine_id} extraArgs"
            );
            if agent == AgentKind::Opencode {
                assert!(
                    runtime
                        .reason
                        .as_deref()
                        .unwrap_or("")
                        .contains("opencode"),
                    "opencode must record a reason: {:?}",
                    runtime.reason
                );
            } else {
                assert!(!runtime.extra_args.is_empty(), "{engine_id}");
            }
            if agent == AgentKind::Antigravity {
                assert!(
                    !runtime
                        .extra_args
                        .iter()
                        .any(|arg| arg == "--effort" || arg.starts_with("--effort=")),
                    "agy must not emit --effort: {:?}",
                    runtime.extra_args
                );
                let settings = runtime
                    .extra_args
                    .iter()
                    .position(|arg| arg == "--settings")
                    .and_then(|idx| runtime.extra_args.get(idx + 1))
                    .expect("agy must emit --settings <json>");
                let parsed: Value = serde_json::from_str(settings)
                    .unwrap_or_else(|err| panic!("agy --settings must be JSON: {err}: {settings}"));
                assert_eq!(parsed["model"], json!("Gemini 4 Hydrogen (Low)"));
            }
            if agent == AgentKind::Kimi {
                assert!(
                    !runtime
                        .extra_args
                        .iter()
                        .any(|arg| arg == "--effort" || arg == "--thinking"),
                    "kimi must not emit --effort/--thinking: {:?}",
                    runtime.extra_args
                );
            }

            let resume_argv = crate::sessions::build_resume_argv_from_config(
                &config,
                agent,
                "sid-1",
                true,
                &runtime.extra_args,
            )
            .unwrap();
            let mut argv =
                crate::sessions::wrap_pane_launch_argv_from_config(&config, agent, resume_argv);
            let mut pane_env = Vec::new();
            let cmd = build_restart_shell_command(
                &config,
                None,
                &cwd,
                &mut argv,
                &mut pane_env,
            );
            for token in &expected_extra {
                assert!(
                    cmd.contains(&shell_quote(token)),
                    "{engine_id} restart cmd missing quoted {token}: {cmd}"
                );
            }
            if expected_extra.is_empty() {
                assert!(
                    cmd.contains(&format!("'{engine_id}'")) && cmd.contains("'--session' 'sid-1'"),
                    "opencode base resume command must stay intact: {cmd}"
                );
            }

            // 脚本调用协议：参数齐全、屏幕快照逐字节透传，函数返回后临时文件自动删除。
            let log_path = log_dir.join(format!("{engine_id}.json"));
            let log: Value = serde_json::from_str(&fs::read_to_string(&log_path).unwrap()).unwrap();
            let args: Vec<String> = log["args"]
                .as_array()
                .unwrap()
                .iter()
                .map(|value| value.as_str().unwrap().to_string())
                .collect();
            assert_eq!(args[0], "--resume-runtime");
            assert_eq!(args[1], engine_id);
            let value_after = |flag: &str| {
                let idx = args
                    .iter()
                    .position(|arg| arg == flag)
                    .unwrap_or_else(|| panic!("{engine_id} missing {flag}: {args:?}"));
                args[idx + 1].clone()
            };
            assert_eq!(value_after("--session-id"), "sid-1");
            assert_eq!(value_after("--cwd"), cwd.display().to_string());
            assert_eq!(value_after("--fg-pid"), "4321");
            assert_eq!(value_after("--term-pid"), "4300");
            let fg_argv_json: Vec<String> =
                serde_json::from_str(&value_after("--fg-argv-json")).unwrap();
            assert_eq!(fg_argv_json, probe.fg_argv);
            assert_eq!(value_after("--config-dir"), iso_dir.display().to_string());
            assert_eq!(value_after("--home"), home.display().to_string());
            assert_eq!(log["screenText"], json!(screen_text));
            let screen_file = log["screenFile"].as_str().unwrap();
            assert!(
                !FsPath::new(screen_file).exists(),
                "{engine_id} screen temp file must be deleted: {screen_file}"
            );
        }
    }

    #[test]
    fn panel_resume_runtime_falls_back_to_original_resume_when_model_unavailable() {
        let tmp = tempdir().unwrap();
        let cwd = tmp.path().join("work");
        fs::create_dir_all(&cwd).unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let config = AppConfig::resolve(
            Some(tmp.path().join("data")),
            Some(home),
            "127.0.0.1".into(),
            0,
            None,
            Vec::new(),
        )
        .unwrap();
        config.ensure_dirs().unwrap();

        // (a) 脚本正常返回但读不出模型：空 extraArgs + 非空 reason，续接命令保持原样。
        let script_path = tmp.path().join("engines.mjs");
        write_panel_resume_runtime_mock(
            &script_path,
            &json!({
                "claude": {
                    "ok": true,
                    "model": null,
                    "effort": null,
                    "extraArgs": [],
                    "reason": "会话记录与设置中均无模型信息"
                }
            }),
            None,
        );
        let runtime = resolve_panel_resume_runtime_from_script(
            &script_path,
            "claude",
            "sid-fallback",
            &cwd,
            &PanelResumeRuntimeProbe::default(),
        )
        .unwrap();
        assert!(runtime.ok);
        assert!(runtime.extra_args.is_empty());
        assert!(runtime
            .reason
            .as_deref()
            .unwrap_or("")
            .contains("模型"));
        assert!(!runtime.preserve_config_yml);

        let resume_argv = crate::sessions::build_resume_argv_from_config(
            &config,
            AgentKind::Claude,
            "sid-fallback",
            true,
            &runtime.extra_args,
        )
        .unwrap();
        let mut argv =
            crate::sessions::wrap_pane_launch_argv_from_config(&config, AgentKind::Claude, resume_argv);
        let mut pane_env = Vec::new();
        let cmd = build_restart_shell_command(
            &config,
            None,
            &cwd,
            &mut argv,
            &mut pane_env,
        );
        assert!(
            cmd.contains("'claude'")
                && cmd.contains("'--dangerously-skip-permissions'")
                && cmd.contains("'--resume' 'sid-fallback'"),
            "fallback resume command must stay intact: {cmd}"
        );
        assert!(!cmd.contains("'--model'"), "{cmd}");

        // (b) 非法 JSON：显式入口报错，生产入口降级为空结果且不阻断重启。
        let invalid_script = tmp.path().join("invalid-engines.mjs");
        fs::write(&invalid_script, "process.stdout.write('not-json\\n');\n").unwrap();
        assert!(resolve_panel_resume_runtime_from_script(
            &invalid_script,
            "claude",
            "sid-fallback",
            &cwd,
            &PanelResumeRuntimeProbe::default(),
        )
        .is_err());

        // (c) 脚本非 0 退出：生产入口返回缺省空结果（不 panic、不阻断）。
        let repo_engines = FsPath::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/engines.json");
        fs::copy(repo_engines, config.data_dir.join("engines.json")).unwrap();
        fs::write(
            config.data_dir.join("engines.mjs"),
            "process.stderr.write('boom\\n'); process.exit(3);\n",
        )
        .unwrap();
        let fallback = resolve_panel_resume_runtime(
            &config,
            AgentKind::Claude,
            &format!("{PANEL_MAIL_INJECT_TEST_SEAT_PREFIX}fallback"),
            "sid-fallback",
            &cwd,
            &PanelResumeRuntimeProbe::default(),
        );
        assert!(!fallback.ok);
        assert!(fallback.extra_args.is_empty());
        assert!(!fallback.preserve_config_yml);
        assert!(fallback
            .reason
            .as_deref()
            .map(|reason| !reason.is_empty())
            .unwrap_or(false));

        // (d) cfg(test) 默认席位保护：非测试前缀不触发外部 node。
        let skipped = resolve_panel_resume_runtime(
            &config,
            AgentKind::Claude,
            "regular-seat",
            "sid-fallback",
            &cwd,
            &PanelResumeRuntimeProbe::default(),
        );
        assert!(skipped.extra_args.is_empty());
        assert!(skipped
            .reason
            .as_deref()
            .unwrap_or("")
            .contains("单元测试保护"));
    }

    #[test]
    fn omp_config_guard_restores_original_bytes_sha_and_mode_after_launch_rewrite() {
        use sha2::{Digest, Sha256};

        fn sha256_hex(bytes: &[u8]) -> String {
            format!("{:x}", Sha256::digest(bytes))
        }

        let tmp = tempdir().unwrap();
        let config_path = tmp.path().join("omp-agent").join("config.yml");
        fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        let original = b"modelRoles:\n  default: original-model\n# keep\n".to_vec();
        fs::write(&config_path, &original).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&config_path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let original_sha = sha256_hex(&original);

        let mut guard = OmpConfigGuard::new(true, Some(config_path.to_str().unwrap()))
            .expect("guard must be armed");
        // 模拟 omp 启动时 `--model` 回写 config.yml 默认模型并改动权限。
        fs::write(&config_path, b"modelRoles:\n  default: claude-opus-4-6\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&config_path, fs::Permissions::from_mode(0o644)).unwrap();
        }
        guard.restore();
        let restored = fs::read(&config_path).unwrap();
        assert_eq!(sha256_hex(&restored), original_sha);
        assert_eq!(restored, original);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&config_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        // 幂等：重复 restore 不再改动，Drop 亦为 no-op。
        guard.restore();
        assert_eq!(fs::read(&config_path).unwrap(), original);

        // 原文件不存在：启动期间被新建则删除；未启用 / 无路径时不建守卫。
        let absent = tmp.path().join("absent").join("config.yml");
        let mut absent_guard = OmpConfigGuard::new(true, absent.to_str()).expect("absent guard");
        fs::create_dir_all(absent.parent().unwrap()).unwrap();
        fs::write(&absent, b"new\n").unwrap();
        absent_guard.restore();
        assert!(!absent.exists());
        assert!(OmpConfigGuard::new(false, Some(config_path.to_str().unwrap())).is_none());
        assert!(OmpConfigGuard::new(true, None).is_none());

        // Drop 兜底：不显式 restore 也能回滚。
        let drop_path = tmp.path().join("drop-config.yml");
        fs::write(&drop_path, b"before\n").unwrap();
        {
            let _guard = OmpConfigGuard::new(true, Some(drop_path.to_str().unwrap())).unwrap();
            fs::write(&drop_path, b"after\n").unwrap();
        }
        assert_eq!(fs::read(&drop_path).unwrap(), b"before\n");
    }

    #[tokio::test]
    async fn restart_instance_preserves_model_and_effort_from_resume_runtime_script() {
        let cases = [
            ("claude", AgentKind::Claude, "claude"),
            ("codex", AgentKind::Codex, "codex"),
            ("agy", AgentKind::Antigravity, "agy"),
            ("pi", AgentKind::Pi, "pi"),
            ("omp", AgentKind::Omp, "omp"),
            ("kimi", AgentKind::Kimi, "kimi"),
            ("opencode", AgentKind::Opencode, "opencode"),
        ];

        for (engine_id, agent, binary) in cases {
            let tmp = tempdir().unwrap();
            let cwd = tmp.path().join("workspace");
            fs::create_dir_all(&cwd).unwrap();
            let sock_path = tmp.path().join("herdr-resume-runtime.sock");
            let sent: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
            let seat_name =
                format!("{PANEL_MAIL_INJECT_TEST_SEAT_PREFIX}resume-runtime-{engine_id}");
            let state = omp_launch_test_state(tmp.path(), sock_path.clone());

            // 临时引擎注册表 + mock 脚本；仅 omp 携带 preserveConfigYml。
            let repo_engines =
                FsPath::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/engines.json");
            fs::copy(repo_engines, state.config.data_dir.join("engines.json")).unwrap();
            let omp_config_path = tmp.path().join("omp-host").join(".omp/agent/config.yml");
            let original_omp = b"modelRoles:\n  default: original-model\n".to_vec();
            if agent == AgentKind::Omp {
                fs::create_dir_all(omp_config_path.parent().unwrap()).unwrap();
                fs::write(&omp_config_path, &original_omp).unwrap();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(&omp_config_path, fs::Permissions::from_mode(0o600))
                        .unwrap();
                }
            }
            let engine_output = resume_runtime_output_for(
                engine_id,
                (agent == AgentKind::Omp).then_some(omp_config_path.as_path()),
            );
            let script_path = state.config.data_dir.join("engines.mjs");
            write_panel_resume_runtime_mock(&script_path, &json!({ (engine_id): engine_output }), None);

            let rewrite_config = if agent == AgentKind::Omp {
                Some((
                    omp_config_path.clone(),
                    b"modelRoles:\n  default: gpt-5.3-codex\n".to_vec(),
                ))
            } else {
                None
            };
            let server = spawn_restart_mail_inject_mock(
                RestartMockSpec {
                    sock_path,
                    old_address: "t-old".to_string(),
                    seat_name: seat_name.clone(),
                    old_argv: vec![binary.to_string()],
                    cwd: cwd.display().to_string(),
                    home: state.config.user_home.display().to_string(),
                    screen_text: "model: Existing Model\nreasoning effort: low\n".to_string(),
                    rewrite_config,
                },
                sent.clone(),
            );

            let session_id = format!("ses-{engine_id}");
            let (status, Json(view)) = restart_instance(
                State(state.clone()),
                Path("t-old".to_string()),
                Some(Json(RestartInstanceRequest {
                    session_id: Some(session_id.clone()),
                    full_access: true,
                })),
            )
            .await
            .unwrap_or_else(|err| panic!("{engine_id} restart failed: {err:?}"));

            assert_eq!(status, StatusCode::OK, "{engine_id}");
            assert_eq!(view.session_id.as_deref(), Some(session_id.as_str()));
            assert_eq!(view.reused_shell, Some(false), "{engine_id}");
            server.abort();

            let texts = sent.lock().unwrap();
            let cmd = texts
                .last()
                .unwrap_or_else(|| panic!("{engine_id} restart must inject a shell command"));
            match engine_id {
                "claude" => {
                    assert!(cmd.contains("'--model' 'claude-opus-4-6'"), "{cmd}");
                    assert!(cmd.contains("'--effort' 'max'"), "{cmd}");
                }
                "codex" => {
                    assert!(cmd.contains("'--model' 'gpt-5.3-codex'"), "{cmd}");
                    assert!(cmd.contains("'model_reasoning_effort=high'"), "{cmd}");
                }
                "agy" => {
                    assert!(
                        cmd.contains("'--settings' '{\"model\":\"Gemini 4 Hydrogen (Low)\"}'"),
                        "{cmd}"
                    );
                    assert!(
                        !cmd.contains("'--effort'"),
                        "agy must not emit --effort: {cmd}"
                    );
                }
                "pi" => {
                    assert!(
                        cmd.contains("'--model' 'anthropic/claude-sonnet-4'"),
                        "{cmd}"
                    );
                    assert!(cmd.contains("'--thinking' 'high'"), "{cmd}");
                }
                "omp" => {
                    assert!(cmd.contains("'--model' 'gpt-5.3-codex'"), "{cmd}");
                    assert!(cmd.contains("'--thinking' 'high'"), "{cmd}");
                    assert_eq!(
                        fs::read(&omp_config_path).unwrap(),
                        original_omp,
                        "omp config.yml must be byte-restored after restart"
                    );
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let mode = fs::metadata(&omp_config_path)
                            .unwrap()
                            .permissions()
                            .mode()
                            & 0o777;
                        assert_eq!(mode, 0o600);
                    }
                }
                "kimi" => {
                    assert!(cmd.contains("'--model' 'kimi-k3'"), "{cmd}");
                    assert!(
                        !cmd.contains("'--effort'"),
                        "kimi must not emit --effort: {cmd}"
                    );
                }
                "opencode" => {
                    assert!(
                        !cmd.contains("'--model'"),
                        "opencode must not emit --model: {cmd}"
                    );
                    assert!(
                        !cmd.contains("'--thinking'"),
                        "opencode must not emit --thinking: {cmd}"
                    );
                    assert!(
                        !cmd.contains("'--effort'"),
                        "opencode must not emit --effort: {cmd}"
                    );
                    assert!(
                        cmd.contains("'opencode'")
                            && cmd.contains(&format!("'--session' '{session_id}'")),
                        "opencode base resume missing: {cmd}"
                    );
                }
                other => panic!("unexpected engine in restart resume runtime test: {other}"),
            }
        }
    }

    /// Stage-094 (S4a): build a minimal card row for tag/layout tests (no vault
    /// payload needed — the helpers under test only read `summary.agent` / `tags`).
    fn test_profile_row(agent: AgentKind, tags: &[&str]) -> crate::db::ProfileRow {
        let now = Utc::now().to_rfc3339();
        crate::db::ProfileRow {
            summary: ProfileSummary {
                id: "test-profile".into(),
                agent,
                name: "test profile".into(),
                auth_kind: AuthKind::ApiKey,
                base_url: None,
                model: None,
                credential_hint: None,
                tags: tags.iter().map(|t| t.to_string()).collect(),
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
            },
            encrypted_payload: Vec::new(),
        }
    }

    #[cfg(unix)]
    fn collect_symlinks_for_test(root: &FsPath, out: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(root) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                out.push(path);
            } else if meta.is_dir() {
                collect_symlinks_for_test(&path, out);
            }
        }
    }

    /// Stage-094 (S4a): full copy must not contain any symlink resolving into
    /// the host config tree (zero host leaks).
    #[cfg(unix)]
    fn assert_no_symlinks_into(instance_dir: &FsPath, host_dir: &FsPath) {
        let mut links = Vec::new();
        collect_symlinks_for_test(instance_dir, &mut links);
        let host_canonical = fs::canonicalize(host_dir).unwrap();
        for link in &links {
            let target = fs::read_link(link).unwrap();
            let resolved = if target.is_absolute() {
                target
            } else {
                link.parent().unwrap().join(target)
            };
            let canonical = fs::canonicalize(&resolved).unwrap_or(resolved);
            assert!(
                !canonical.starts_with(&host_canonical),
                "symlink {} must not point into host tree {}",
                link.display(),
                host_dir.display()
            );
        }
    }

    #[test]
    fn isolated_dir_options_for_profile_matches_exact_test_full_copy_tag() {
        let tagged = test_profile_row(AgentKind::Claude, &[crate::providers::TEST_FULL_COPY_TAG]);
        assert!(isolated_dir_options_for_profile(&tagged).full_copy);

        let empty = test_profile_row(AgentKind::Claude, &[]);
        assert!(!isolated_dir_options_for_profile(&empty).full_copy);

        let ordinary = test_profile_row(AgentKind::Claude, &["oauth"]);
        assert!(!isolated_dir_options_for_profile(&ordinary).full_copy);

        // 相似前缀不算命中：只认精确的 `test-full-copy`。
        let similar = test_profile_row(AgentKind::Claude, &["test-full-copy-2"]);
        assert!(!isolated_dir_options_for_profile(&similar).full_copy);

        let mixed = test_profile_row(
            AgentKind::Claude,
            &["oauth", crate::providers::TEST_FULL_COPY_TAG],
        );
        assert!(isolated_dir_options_for_profile(&mixed).full_copy);
    }

    /// Stage-094 (S4a): the tag-derived options really switch the three
    /// full-copy providers into the materialized layout (empty session data,
    /// zero host symlinks) while untagged cards keep the legacy shallow links.
    #[test]
    fn isolated_dir_options_for_profile_drives_full_copy_and_legacy_layouts() {
        use crate::models::SecretPayload;
        use crate::providers::antigravity::AntigravityProvider;
        use crate::providers::claude::ClaudeProvider;
        use crate::providers::codex::CodexProvider;
        use crate::providers::AgentProvider;

        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");

        // Claude host state.
        let host_claude = home.join(".claude");
        fs::create_dir_all(host_claude.join("projects")).unwrap();
        fs::create_dir_all(host_claude.join("todos")).unwrap();
        fs::create_dir_all(host_claude.join("shell-snapshots")).unwrap();
        fs::create_dir_all(host_claude.join("sessions")).unwrap();
        fs::write(host_claude.join("projects").join("host.jsonl"), "{}\n").unwrap();

        // Codex host state.
        let host_codex = home.join(".codex");
        fs::create_dir_all(host_codex.join("sessions")).unwrap();
        fs::create_dir_all(host_codex.join("sqlite")).unwrap();
        fs::create_dir_all(host_codex.join("shell_snapshots")).unwrap();
        fs::write(host_codex.join("sessions").join("rollout.jsonl"), "{}\n").unwrap();
        fs::write(host_codex.join("history.jsonl"), "host-history\n").unwrap();

        // Antigravity host state.
        let host_gemini = home.join(".gemini");
        let host_app = host_gemini.join("antigravity-cli");
        fs::create_dir_all(host_app.join("conversations")).unwrap();
        fs::create_dir_all(host_app.join("brain")).unwrap();
        fs::create_dir_all(host_gemini.join("config")).unwrap();
        fs::create_dir_all(home.join(".config").join("codinghub")).unwrap();
        fs::write(host_app.join("conversations").join("host.db"), b"host").unwrap();

        let claude_payload = SecretPayload {
            api_key: Some("sk-ant-test".into()),
            ..Default::default()
        };
        let codex_payload = SecretPayload {
            api_key: Some("sk-openai-test".into()),
            ..Default::default()
        };
        let account = tmp.path().join("antigravity-accounts").join("account-test");
        let mut agy_payload = SecretPayload::default();
        agy_payload.extra_env.insert(
            crate::providers::antigravity::AGY_ACCOUNT_HOME_ENV.to_string(),
            account.display().to_string(),
        );

        // --- Claude API card: tagged ⇒ full copy, untagged ⇒ legacy shallow. ---
        let row = test_profile_row(AgentKind::Claude, &[crate::providers::TEST_FULL_COPY_TAG]);
        let opts = isolated_dir_options_for_profile(&row);
        assert!(opts.full_copy);
        let full = tmp.path().join("inst-claude-full");
        ClaudeProvider
            .prepare_isolated_dir_with_options(&full, &home, &claude_payload, opts)
            .unwrap();
        for item in [
            "projects",
            "todos",
            "shell-snapshots",
            "sessions",
            "session-env",
            "file-history",
        ] {
            let path = full.join(item);
            let meta = fs::symlink_metadata(&path).unwrap();
            assert!(
                meta.is_dir() && !meta.file_type().is_symlink(),
                "claude full copy {item} must be a real dir"
            );
            assert_eq!(
                fs::read_dir(&path).unwrap().count(),
                0,
                "claude full copy {item} must start empty"
            );
        }
        #[cfg(unix)]
        assert_no_symlinks_into(&full, &host_claude);

        let row = test_profile_row(AgentKind::Claude, &["oauth"]);
        let opts = isolated_dir_options_for_profile(&row);
        assert!(!opts.full_copy);
        let shallow = tmp.path().join("inst-claude-shallow");
        ClaudeProvider
            .prepare_isolated_dir_with_options(&shallow, &home, &claude_payload, opts)
            .unwrap();
        #[cfg(unix)]
        for item in ["projects", "todos", "shell-snapshots", "sessions"] {
            let path = shallow.join(item);
            assert!(
                fs::symlink_metadata(&path).unwrap().file_type().is_symlink(),
                "claude legacy path {item} must stay a symlink"
            );
            assert_eq!(fs::read_link(&path).unwrap(), host_claude.join(item));
        }

        // --- Codex API card: tagged ⇒ full copy, untagged ⇒ legacy shallow. ---
        let row = test_profile_row(AgentKind::Codex, &[crate::providers::TEST_FULL_COPY_TAG]);
        let opts = isolated_dir_options_for_profile(&row);
        assert!(opts.full_copy);
        let full = tmp.path().join("inst-codex-full");
        CodexProvider
            .prepare_isolated_dir_with_options(&full, &home, &codex_payload, opts)
            .unwrap();
        for item in ["sessions", "sqlite", "shell_snapshots"] {
            let path = full.join(item);
            let meta = fs::symlink_metadata(&path).unwrap();
            assert!(
                meta.is_dir() && !meta.file_type().is_symlink(),
                "codex full copy {item} must be a real dir"
            );
            assert_eq!(
                fs::read_dir(&path).unwrap().count(),
                0,
                "codex full copy {item} must start empty"
            );
        }
        let history = full.join("history.jsonl");
        let hist_meta = fs::symlink_metadata(&history).unwrap();
        assert!(hist_meta.is_file() && !hist_meta.file_type().is_symlink());
        assert_eq!(fs::metadata(&history).unwrap().len(), 0);
        #[cfg(unix)]
        assert_no_symlinks_into(&full, &host_codex);

        let row = test_profile_row(AgentKind::Codex, &["oauth"]);
        let opts = isolated_dir_options_for_profile(&row);
        assert!(!opts.full_copy);
        let shallow = tmp.path().join("inst-codex-shallow");
        CodexProvider
            .prepare_isolated_dir_with_options(&shallow, &home, &codex_payload, opts)
            .unwrap();
        #[cfg(unix)]
        for item in ["sessions", "history.jsonl", "sqlite"] {
            let path = shallow.join(item);
            assert!(
                fs::symlink_metadata(&path).unwrap().file_type().is_symlink(),
                "codex legacy path {item} must stay a symlink"
            );
            assert_eq!(fs::read_link(&path).unwrap(), host_codex.join(item));
        }

        // --- Antigravity account card: tagged ⇒ full copy, untagged ⇒ shallow. ---
        let row = test_profile_row(
            AgentKind::Antigravity,
            &[crate::providers::TEST_FULL_COPY_TAG],
        );
        let opts = isolated_dir_options_for_profile(&row);
        assert!(opts.full_copy);
        let full = tmp.path().join("inst-agy-full");
        let env = AntigravityProvider
            .prepare_isolated_dir_with_options(&full, &home, &agy_payload, opts)
            .unwrap();
        assert_eq!(
            env.get("HOME").map(String::as_str),
            Some(account.to_string_lossy().as_ref())
        );
        let account_app = account.join(".gemini").join("antigravity-cli");
        for item in ["conversations", "brain"] {
            let path = account_app.join(item);
            let meta = fs::symlink_metadata(&path).unwrap();
            assert!(
                meta.is_dir() && !meta.file_type().is_symlink(),
                "agy full copy {item} must be a real dir"
            );
            assert_eq!(
                fs::read_dir(&path).unwrap().count(),
                0,
                "agy full copy {item} must start empty"
            );
        }
        #[cfg(unix)]
        {
            assert_no_symlinks_into(&account_app, &host_app);
            assert!(
                fs::symlink_metadata(account.join(".config").join("codinghub")).is_err(),
                "agy full copy must drop the codinghub host link"
            );
        }

        let shallow_account = tmp.path().join("antigravity-accounts").join("account-shallow");
        let mut shallow_payload = SecretPayload::default();
        shallow_payload.extra_env.insert(
            crate::providers::antigravity::AGY_ACCOUNT_HOME_ENV.to_string(),
            shallow_account.display().to_string(),
        );
        let row = test_profile_row(AgentKind::Antigravity, &[]);
        let opts = isolated_dir_options_for_profile(&row);
        assert!(!opts.full_copy);
        let shallow = tmp.path().join("inst-agy-shallow");
        AntigravityProvider
            .prepare_isolated_dir_with_options(&shallow, &home, &shallow_payload, opts)
            .unwrap();
        #[cfg(unix)]
        for item in ["conversations", "brain"] {
            let path = shallow_account
                .join(".gemini")
                .join("antigravity-cli")
                .join(item);
            assert!(
                fs::symlink_metadata(&path).unwrap().file_type().is_symlink(),
                "agy legacy path {item} must stay a symlink"
            );
            assert_eq!(fs::read_link(&path).unwrap(), host_app.join(item));
        }
    }
}
