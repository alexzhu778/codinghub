//! Real production adapters wiring `codinghub-lifecycle` into `codinghub-core` (`C1472`).
//!
//! All three required external interfaces of `codinghub-lifecycle` are implemented
//! here with zero no-ops:
//! - [`CoreTerminalIo`] (`TerminalIo`): invokes `hc` / `herdr-core` CLI resolved from
//!   the core's configured environment (`HC_BIN` / `PATH` / `~/.local/bin/{hc,herdr-core}`),
//!   passing through `HC_SOCKET`, `XDG_RUNTIME_DIR`, `HOME`, `PATH` while stripping
//!   `HC_TERMINAL_ID`. Works identically inside the daemon and in the standalone
//!   `codinghub-core rotate-worker` subprocess.
//! - [`CoreMailSender`] (`MailSender`): delegates directly to `codinghub-mail`
//!   (`enqueue_mail`, `read_own_mailbox`, `kick_mail`) and wakes the in-process
//!   `delivery_kick` notify channel.
//! - [`CoreSeatStateSource`] (`SeatStateSource`): reads `codinghub-core`'s in-memory
//!   `seat_mirror` directly with zero socket round-trips.

use crate::seat_state::SeatStateRecord;
use crate::{real_os_home_dir, CoreLoopFlags};
use codinghub_rpc_types::CoreRpcError;
use codinghub_lifecycle::traits::{
    LifecycleLoopSwitches, MailSendError, MailSender, OutboundMailRequest, OutboundMailResult,
    ReadMailRequest, ReadMailResult, SeatStateSource, TerminalIo, TerminalSnapshot,
    TerminalStartOutcome, TerminalStartRequest,
};
use codinghub_lifecycle::watchdog::{GcRawOutcome, ReapedJob, WatchdogDeps};
use codinghub_lifecycle::LifecycleService;
use codinghub_mail::hc::resolve_hc_bin_with;
use codinghub_mail::mail::{enqueue_mail, kick_mail, read_own_mailbox, EnqueueMailRequest};
use codinghub_rpc_types::caller::VerifiedCaller;
use codinghub_rpc_types::subcli::{SubcliGcParams, SubcliJobMeta, SubcliReapParams};
use codinghub_subcli::rpc::{SubcliService, SubcliServiceConfig};
use codinghub_subcli::runner::MailNotifier;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

const HC_LIST_TIMEOUT_MS: u64 = 10_000;
const HC_GET_TIMEOUT_MS: u64 = 20_000;
const HC_READ_TIMEOUT_MS: u64 = 10_000;
const HC_LABEL_TIMEOUT_MS: u64 = 15_000;
const HC_KEYS_TIMEOUT_MS: u64 = 20_000;
pub(crate) const HC_SEND_TIMEOUT_MS: u64 = 75_000;
const HC_STOP_TIMEOUT_MS: u64 = 15_000;
const HC_KEEP_TIMEOUT_MS: u64 = 15_000;
const HC_RUN_TIMEOUT_MS: u64 = 60_000;

/// Resolve effective `HOME` from an env map (falling back to real OS home).
pub fn env_home_dir(env: &HashMap<String, String>) -> PathBuf {
    env.get("HOME")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(real_os_home_dir)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// Resolve `rotate-settings.json` path respecting `env` overrides.
pub fn resolve_rotate_settings_path(env: &HashMap<String, String>) -> PathBuf {
    if let Some(raw) = env
        .get("CODINGHUB_ROTATE_SETTINGS_FILE")
        .or_else(|| env.get("ROTATE_SETTINGS_FILE"))
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        return PathBuf::from(raw);
    }
    env_home_dir(env)
        .join(".config")
        .join("codinghub")
        .join("rotate-settings.json")
}

/// Resolve `limits.json` path respecting `env` overrides (`codinghub_subcli::jobs` single source).
pub fn resolve_limits_path(env: &HashMap<String, String>) -> PathBuf {
    let btree: BTreeMap<String, String> = env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    codinghub_subcli::jobs::resolve_limits_file_path(&btree).unwrap_or_else(|| env_home_dir(env).join(".config/codinghub/limits.json"))
}

/// Real [`TerminalIo`] backed by the resolved `hc` / `herdr-core` binary.
pub struct CoreTerminalIo {
    pub(crate) env: HashMap<String, String>,
    home: String,
}

impl CoreTerminalIo {
    pub fn new(env: HashMap<String, String>) -> Self {
        let home = env_home_dir(&env).to_string_lossy().into_owned();
        Self { env, home }
    }

    fn resolve_bin(&self) -> Option<PathBuf> {
        resolve_hc_bin_with(&|k| self.env.get(k).cloned(), &self.home)
    }

    pub(crate) fn run_hc(&self, args: &[String], timeout_ms: u64) -> Result<(i32, String, String), CoreRpcError> {
        let Some(bin) = self.resolve_bin() else {
            return Err(CoreRpcError::core_unavailable(
                "未找到 hc/herdr-core 可执行（设 HC_BIN 指定）",
            ));
        };
        let mut cmd = Command::new(&bin);
        // C1479 §2.3: Clean minimal env for `hc` — never leak daemon env/secrets.
        cmd.args(args)
            .env_clear()
            .env("HOME", &self.home)
            .env(
                "PATH",
                self.env
                    .get("PATH")
                    .map(String::as_str)
                    .unwrap_or("/usr/local/bin:/usr/bin:/bin"),
            )
            .env(
                "XDG_RUNTIME_DIR",
                self.env
                    .get("XDG_RUNTIME_DIR")
                    .map(String::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("/run/user/1000"),
            )
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(hc_sock) = self.env.get("HC_SOCKET").filter(|s| !s.trim().is_empty()) {
            cmd.env("HC_SOCKET", hc_sock);
        }
        let mut child = cmd.spawn().map_err(|e| {
            CoreRpcError::core_unavailable(format!("启动 hc 失败 ({}): {e}", bin.display()))
        })?;
        let out_pipe = child.stdout.take();
        let err_pipe = child.stderr.take();
        let out_t = std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut p) = out_pipe {
                let _ = p.read_to_end(&mut buf);
            }
            buf
        });
        let err_t = std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut p) = err_pipe {
                let _ = p.read_to_end(&mut buf);
            }
            buf
        });
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(500));
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break st.code().unwrap_or(1),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = out_t.join();
                        let _ = err_t.join();
                        return Err(CoreRpcError::core_unavailable(format!(
                            "hc {:?} 超时 ({timeout_ms}ms)",
                            args.first().map(String::as_str).unwrap_or("")
                        )));
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => {
                    let _ = out_t.join();
                    let _ = err_t.join();
                    return Err(CoreRpcError::internal(format!("等待 hc 失败: {e}")));
                }
            }
        };
        let stdout = String::from_utf8_lossy(&out_t.join().unwrap_or_default()).to_string();
        let stderr = String::from_utf8_lossy(&err_t.join().unwrap_or_default()).to_string();
        Ok((status, stdout, stderr))
    }
}

fn value_to_argv(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|x| match x {
                Value::String(s) => Some(s.clone()),
                Value::Null => None,
                other => Some(other.to_string()),
            })
            .collect(),
        Some(Value::String(s)) => s.split_whitespace().map(ToString::to_string).collect(),
        _ => Vec::new(),
    }
}

fn value_to_string_map(v: Option<&Value>) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    if let Some(obj) = v.and_then(Value::as_object) {
        for (k, val) in obj {
            let s = match val {
                Value::String(s) => s.clone(),
                Value::Null => continue,
                other => other.to_string(),
            };
            map.insert(k.clone(), s);
        }
    }
    map
}

fn json_to_terminal_snapshot(raw: &Value) -> TerminalSnapshot {
    let obj = raw.as_object();
    let fg = obj
        .and_then(|o| o.get("foreground"))
        .and_then(Value::as_object);
    let str_of = |key: &str| -> Option<String> {
        obj.and_then(|o| o.get(key))
            .and_then(|v| match v {
                Value::Null => None,
                Value::String(s) if !s.is_empty() => Some(s.clone()),
                Value::String(_) => None,
                other => Some(other.to_string()),
            })
    };
    let labels = value_to_string_map(obj.and_then(|o| o.get("labels")));
    let mut env = value_to_string_map(obj.and_then(|o| o.get("env")));
    let address = str_of("address");
    let name = str_of("name");
    let hc_term = str_of("hcTerm")
        .or_else(|| str_of("hc_term"))
        .or_else(|| address.clone())
        .or_else(|| name.clone())
        .unwrap_or_default();
    let state_raw = str_of("state");
    let status_val = obj.and_then(|o| o.get("status"));
    let status_state = match status_val {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(Value::Object(m)) => m
            .get("state")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        _ => None,
    };
    let status_app = match status_val {
        Some(Value::Object(m)) => m
            .get("app")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        _ => None,
    }
    .or_else(|| str_of("statusApp"))
    .or_else(|| str_of("agent"));
    // I-562: Preserve explicit agent status metadata alongside process liveness
    // without conflating terminal process `state` ("live"/"running") with agent
    // status protocol presence (`status_present` / `status_state`).
    if let Some(Value::Object(m)) = status_val
        && let Some(msg) = m
            .get("msg")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    {
        env.entry("statusMsg".to_string())
            .or_insert_with(|| msg.to_string());
    }
    if let Some(ms) = obj
        .and_then(|o| o.get("status_ms").or_else(|| o.get("statusMs")))
        .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
    {
        env.entry("statusMs".to_string())
            .or_insert_with(|| ms.to_string());
    }
    if let Some(ref raw_st) = state_raw {
        env.entry("terminalState".to_string())
            .or_insert_with(|| raw_st.clone());
    }
    let process_live = matches!(
        state_raw.as_deref().map(str::trim),
        Some("live" | "running")
    );
    let live = obj
        .and_then(|o| o.get("live"))
        .and_then(Value::as_bool)
        .unwrap_or(process_live);
    // When the terminal process is live, `TerminalSnapshot.state` carries ONLY
    // the agent status protocol state (`status_state`), so a live bare shell
    // (`state: "live", status: null`) maps to `live=true, state=None` ->
    // `status_present=false, status_state=None` in `observation_from_snapshot`.
    // When not live (exited/finished/dead), keep `status_state.or(state_raw)`.
    let snapshot_state = if live {
        status_state
    } else {
        status_state.or(state_raw)
    };
    let pid = obj
        .and_then(|o| o.get("pid"))
        .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())));
    let fg_pid = obj
        .and_then(|o| {
            o.get("fgPid")
                .or_else(|| o.get("fg_pid"))
                .or_else(|| fg.and_then(|f| f.get("pid")))
        })
        .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())));
    let argv = value_to_argv(obj.and_then(|o| o.get("argv")));
    let fg_argv = value_to_argv(obj.and_then(|o| {
        o.get("fgArgv")
            .or_else(|| o.get("fg_argv"))
            .or_else(|| fg.and_then(|f| f.get("argv")))
    }));
    let cwd = str_of("cwd").map(PathBuf::from);
    let role = str_of("role")
        .or_else(|| labels.get("codinghub.role").cloned())
        .or_else(|| labels.get("seat").cloned())
        .or_else(|| labels.get("agent_panel.seat").cloned())
        .unwrap_or_default();
    let engine = str_of("engine")
        .or_else(|| labels.get("engine").cloned())
        .or_else(|| labels.get("agent_panel.agent").cloned())
        .or_else(|| status_app.clone())
        .unwrap_or_default();
    let native_id = str_of("nativeId")
        .or_else(|| str_of("native_id"))
        .or_else(|| labels.get("codinghub.nativeId").cloned())
        .or_else(|| labels.get("agent_panel.session_id").cloned());

    TerminalSnapshot {
        role,
        name,
        hc_term,
        address,
        engine,
        native_id,
        live,
        state: snapshot_state,
        status_app,
        fg_pid,
        pid,
        argv,
        fg_argv,
        cwd,
        labels,
        env,
    }
}

fn is_not_found_output(stderr: &str, stdout: &str) -> bool {
    let joined = format!("{stderr} {stdout}").to_ascii_lowercase();
    joined.contains("not found")
        || joined.contains("not_found")
        || joined.contains("no terminal")
        || joined.contains("unknown terminal")
        || joined.contains("不存在")
        || joined.contains("未找到")
}

impl CoreTerminalIo {
    /// C1479 §2.5: Set or clear keep flag (`hc keep <term>` / `hc keep <term> --off`).
    pub fn set_keep(&self, term: &str, keep: bool) -> Result<(), CoreRpcError> {
        let trimmed = term.trim();
        if trimmed.is_empty() {
            return Err(CoreRpcError::invalid_params("hc keep 缺少终端名"));
        }
        let args = if keep {
            vec!["keep".to_string(), trimmed.to_string()]
        } else {
            vec!["keep".to_string(), trimmed.to_string(), "--off".to_string()]
        };
        let (status, _stdout, stderr) = self.run_hc(&args, HC_KEEP_TIMEOUT_MS)?;
        if status != 0 {
            return Err(CoreRpcError::core_unavailable(format!(
                "hc keep {trimmed} 失败 (exit={status}): {}",
                stderr.trim()
            )));
        }
        Ok(())
    }
}

impl TerminalIo for CoreTerminalIo {
    fn list_terminals(&self, _project_root: &Path) -> Result<Vec<TerminalSnapshot>, CoreRpcError> {
        let args = vec!["ls".to_string(), "--json".to_string()];
        let (status, stdout, stderr) = self.run_hc(&args, HC_LIST_TIMEOUT_MS)?;
        if status != 0 {
            return Err(CoreRpcError::core_unavailable(format!(
                "hc ls 失败 (exit={status}): {}",
                stderr.trim()
            )));
        }
        let trimmed = stdout.trim();
        if trimmed.is_empty() {
            return Err(CoreRpcError::internal("hc ls 返回空输出"));
        }
        let parsed: Value = serde_json::from_str(trimmed)
            .map_err(|e| CoreRpcError::internal(format!("解析 hc ls 输出失败: {e}")))?;
        if let Some(err) = parsed.get("error").filter(|v| !v.is_null() && **v != Value::Bool(false)) {
            return Err(CoreRpcError::core_unavailable(format!("hc ls 错误: {err}")));
        }
        // C1479 §2.1: Reject malformed `hc ls` payloads instead of silently returning empty.
        let Some(arr) = parsed
            .as_array()
            .or_else(|| parsed.get("terminals").and_then(Value::as_array))
        else {
            return Err(CoreRpcError::internal("hc ls 输出格式非法（缺少数组或 terminals 字段）"));
        };
        Ok(arr.iter().map(json_to_terminal_snapshot).collect())
    }

    fn get_terminal(&self, term: &str) -> Result<Option<TerminalSnapshot>, CoreRpcError> {
        let trimmed = term.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let args = vec!["get".to_string(), trimmed.to_string(), "--json".to_string()];
        let (status, stdout, stderr) = self.run_hc(&args, HC_GET_TIMEOUT_MS)?;
        if status != 0 {
            if is_not_found_output(&stderr, &stdout) {
                return Ok(None);
            }
            return Err(CoreRpcError::core_unavailable(format!(
                "hc get {trimmed} 失败 (exit={status}): {}",
                stderr.trim()
            )));
        }
        let out = stdout.trim();
        if out.is_empty() {
            return Ok(None);
        }
        let parsed: Value = serde_json::from_str(out)
            .map_err(|e| CoreRpcError::internal(format!("解析 hc get 输出失败: {e}")))?;
        // C1479 §2.1: Even when exit code is 0, JSON containing `error` MUST be
        // treated as error/not_found — never as a dead terminal snapshot!
        if let Some(err_val) = parsed
            .get("error")
            .filter(|v| !v.is_null() && **v != Value::Bool(false))
        {
            let err_text = err_val.to_string();
            if is_not_found_output(&err_text, "") {
                return Ok(None);
            }
            return Err(CoreRpcError::core_unavailable(format!(
                "hc get {trimmed} 返回错误: {err_text}"
            )));
        }
        let inner = parsed
            .get("terminal")
            .filter(|v| v.is_object())
            .unwrap_or(&parsed);
        if !inner.is_object() || inner.as_object().is_some_and(|m| m.is_empty()) {
            return Ok(None);
        }
        Ok(Some(json_to_terminal_snapshot(inner)))
    }

    fn send_keys(&self, term: &str, key: &str) -> Result<(), CoreRpcError> {
        let args = vec!["keys".to_string(), term.to_string(), key.to_string()];
        let (status, _stdout, stderr) = self.run_hc(&args, HC_KEYS_TIMEOUT_MS)?;
        if status != 0 {
            return Err(CoreRpcError::core_unavailable(format!(
                "hc keys {term} {key} 失败 (exit={status}): {}",
                stderr.trim()
            )));
        }
        Ok(())
    }

    fn set_label(&self, term: &str, key: &str, value: &str) -> Result<(), CoreRpcError> {
        let args = vec![
            "label".to_string(),
            term.to_string(),
            format!("{key}={value}"),
        ];
        let (status, _stdout, stderr) = self.run_hc(&args, HC_LABEL_TIMEOUT_MS)?;
        if status != 0 {
            return Err(CoreRpcError::core_unavailable(format!(
                "hc label {term} {key} 失败 (exit={status}): {}",
                stderr.trim()
            )));
        }
        Ok(())
    }

    fn read_terminal(&self, term: &str) -> Result<String, CoreRpcError> {
        let args = vec!["read".to_string(), term.to_string()];
        let (status, stdout, stderr) = self.run_hc(&args, HC_READ_TIMEOUT_MS)?;
        if status != 0 {
            return Err(CoreRpcError::core_unavailable(format!(
                "hc read {term} 失败 (exit={status}): {}",
                stderr.trim()
            )));
        }
        Ok(stdout)
    }

    fn write_terminal(&self, term: &str, text: &str) -> Result<(), CoreRpcError> {
        let args = vec!["send".to_string(), term.to_string(), text.to_string()];
        let (status, _stdout, stderr) = self.run_hc(&args, HC_SEND_TIMEOUT_MS)?;
        if status != 0 {
            return Err(CoreRpcError::core_unavailable(format!(
                "hc send {term} 失败 (exit={status}): {}",
                stderr.trim()
            )));
        }
        Ok(())
    }

    fn start_terminal(&self, req: &TerminalStartRequest) -> Result<TerminalStartOutcome, CoreRpcError> {
        let mut args = vec!["run".to_string(), "--bg".to_string()];
        let term_name = req.hc_term.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or_else(|| req.role.trim());
        if !term_name.is_empty() { args.push("--name".to_string()); args.push(term_name.to_string()); }
        if let Some(cwd) = &req.cwd {
            args.push("--cwd".to_string());
            args.push(cwd.to_string_lossy().into_owned());
        }
        if req.keep {
            args.push("--keep".to_string());
        }
        for (k, v) in &req.labels {
            args.push("--label".to_string());
            args.push(format!("{k}={v}"));
        }
        args.push("bash".to_string());
        let (status, stdout, stderr) = self.run_hc(&args, HC_RUN_TIMEOUT_MS)?;
        let terminal = if status == 0 {
            serde_json::from_str::<Value>(stdout.trim())
                .ok()
                .map(|v| {
                    let inner = v.get("terminal").filter(|t| t.is_object()).unwrap_or(&v);
                    json_to_terminal_snapshot(inner)
                })
        } else {
            None
        };
        Ok(TerminalStartOutcome {
            terminal,
            stdout,
            stderr,
            exit_code: status,
        })
    }

    fn stop_terminal(&self, term: &str) -> Result<(), CoreRpcError> {
        let trimmed = term.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        // C1483 §5.3: Re-fetch the target terminal by address/name before killing
        // and refuse if the returned record disagrees with the requested target.
        match self.get_terminal(trimmed) {
            Ok(Some(snap)) => {
                let matches_addr = snap.address.as_deref() == Some(trimmed);
                let matches_name = snap.name.as_deref() == Some(trimmed);
                let matches_hc = snap.hc_term == trimmed;
                if !(matches_addr || matches_name || matches_hc) {
                    return Err(CoreRpcError::new(
                        "TERMINAL_MISMATCH",
                        format!(
                            "stop_terminal refused: requested {trimmed}, got address={:?} name={:?}",
                            snap.address, snap.name
                        ),
                        2,
                    ));
                }
            }
            Ok(None) => {
                tracing::debug!(term = %trimmed, "stop_terminal: terminal already absent");
            }
            Err(e) => {
                tracing::warn!(term = %trimmed, error = %e, "stop_terminal: pre-kill get failed; refusing kill");
                return Err(e);
            }
        }
        // C1479 §2.4: Even if `kill` errors or times out, still attempt `rm` so
        // corpse terminals never linger forever (matching legacy revive.mjs).
        let kill_args = vec!["kill".to_string(), trimmed.to_string()];
        if let Err(e) = self.run_hc(&kill_args, HC_STOP_TIMEOUT_MS) {
            tracing::warn!(term = %trimmed, error = %e, "hc kill failed; proceeding to hc rm");
        }
        let rm_args = vec!["rm".to_string(), trimmed.to_string()];
        let _ = self.run_hc(&rm_args, HC_STOP_TIMEOUT_MS);
        Ok(())
    }

    fn set_keep(&self, term: &str, keep: bool) -> Result<(), CoreRpcError> {
        CoreTerminalIo::set_keep(self, term, keep)
    }
}

#[path = "screen_transport.rs"] mod screen_transport;
pub use screen_transport::CoreScreenTransport;

/// Real [`MailSender`] backed directly by `codinghub-mail` + `delivery_kick`.
pub struct CoreMailSender {
    delivery_kick: Option<Arc<Notify>>,
}

impl CoreMailSender {
    pub fn new(delivery_kick: Option<Arc<Notify>>) -> Self {
        Self { delivery_kick }
    }
}

impl MailSender for CoreMailSender {
    fn send_mail(&self, req: &OutboundMailRequest) -> Result<OutboundMailResult, MailSendError> {
        let enq_req = EnqueueMailRequest {
            from: req.from.clone(),
            to: req.to.clone(),
            msg_type: req.mail_type.clone(),
            system: req.system || req.bypass_rotate_queue,
            signed: req.body.clone(),
            session_scoped: req.session_scoped,
            bound_native_id: req.bound_native_id.clone(),
            urgent: req.urgent,
            idempotency_key: req.idempotency_key.clone(),
            system_code: req.system_code.clone(),
            ..Default::default()
        };
        let res = enqueue_mail(&req.project_root, &enq_req).map_err(|e| MailSendError::Coded {
            code: e.code,
            message: e.message,
        })?;
        if let Some(kick) = &self.delivery_kick {
            kick.notify_one();
        }
        Ok(OutboundMailResult { mail_id: res.id })
    }

    fn read_mail(&self, req: &ReadMailRequest) -> Result<ReadMailResult, MailSendError> {
        let caller = codinghub_rpc_types::caller::VerifiedCaller {
            seat: Some(req.to.clone()),
            position: None,
            is_host_human: false,
            is_subcli: false,
            subcli_job: None,
            subcli_name: None,
            hc_term: None,
            cwd: req.project_root.clone(),
            project_root: Some(req.project_root.clone()),
            is_external: false,
            source: "core_lifecycle_adapter".to_string(),
            pid: Some(std::process::id()),
            lang: None,
        };
        let outcome = read_own_mailbox(&req.project_root, &req.to, Some(&caller), None, None, None)
            .map_err(|e| MailSendError::Coded {
                code: e.code,
                message: e.message,
            })?;
        Ok(ReadMailResult {
            lines: outcome.lines,
            delivered: outcome.delivered,
            remaining: outcome.remaining,
        })
    }

    fn kick_mail(&self, project_root: &Path, to: &str) -> Result<(), MailSendError> {
        let res = kick_mail(project_root, to).map_err(|e| MailSendError::Coded {
            code: e.code,
            message: e.message,
        });
        if let Some(kick) = &self.delivery_kick {
            kick.notify_one();
        }
        res
    }
}

/// Real [`SeatStateSource`] reading `codinghub-core`'s in-memory `seat_mirror`
/// directly (zero sockets).
pub struct CoreSeatStateSource {
    seat_mirror: Arc<RwLock<HashMap<String, SeatStateRecord>>>,
}

impl CoreSeatStateSource {
    pub fn new(seat_mirror: Arc<RwLock<HashMap<String, SeatStateRecord>>>) -> Self {
        Self { seat_mirror }
    }
}

fn seat_record_to_value(rec: &SeatStateRecord) -> Value {
    let mut val = serde_json::to_value(rec).unwrap_or_else(|_| json!({}));
    if let Some(obj) = val.as_object_mut()
        && !obj.contains_key("effectiveState")
    {
        obj.insert("effectiveState".to_string(), Value::String(rec.state.clone()));
    }
    val
}

fn root_matches(rec: &SeatStateRecord, project_root: &Path) -> bool {
    let target = project_root.to_string_lossy();
    if target.is_empty() {
        return true;
    }
    match rec.project_root.as_deref() {
        Some(r) if !r.is_empty() => r == target.as_ref(),
        _ => false,
    }
}

impl SeatStateSource for CoreSeatStateSource {
    fn list_seat_states(&self, project_root: &Path) -> Result<Vec<Value>, CoreRpcError> {
        let guard = self
            .seat_mirror
            .read()
            .map_err(|_| CoreRpcError::internal("seat_mirror rwlock poisoned"))?;
        Ok(guard
            .values()
            .filter(|rec| root_matches(rec, project_root))
            .map(seat_record_to_value)
            .collect())
    }

    fn get_seat_state(
        &self,
        project_root: &Path,
        role: &str,
    ) -> Result<Option<Value>, CoreRpcError> {
        let key = role.trim();
        if key.is_empty() {
            return Ok(None);
        }
        let guard = self
            .seat_mirror
            .read()
            .map_err(|_| CoreRpcError::internal("seat_mirror rwlock poisoned"))?;
        if let Some(rec) = guard.get(key)
            && (project_root.as_os_str().is_empty() || root_matches(rec, project_root))
        {
            return Ok(Some(seat_record_to_value(rec)));
        }
        Ok(guard
            .values()
            .find(|rec| {
                (project_root.as_os_str().is_empty() || root_matches(rec, project_root))
                    && (rec.seat.as_deref() == Some(key)
                        || rec.terminal.as_deref() == Some(key)
                        || rec.terminal_name.as_deref() == Some(key))
            })
            .map(seat_record_to_value))
    }
}

/// Real [`MailNotifier`] for `codinghub-subcli` routing completion cards through
/// `codinghub-mail` (+ optional in-process `delivery_kick`).
pub struct CoreSubcliMailNotifier {
    delivery_kick: Option<Arc<Notify>>,
}

impl CoreSubcliMailNotifier {
    /// Standalone notifier used by `codinghub-core subcli-pane` (enqueues mail
    /// and kicks the parent mailbox on disk).
    pub fn standalone() -> Self {
        Self { delivery_kick: None }
    }
}

impl MailNotifier for CoreSubcliMailNotifier {
    fn notify_subcli_done(
        &self,
        project_root: &Path,
        meta: &SubcliJobMeta,
        card_text: &str,
    ) -> Result<String, String> {
        let to = meta.parent_name.trim();
        if to.is_empty() {
            return Err("subcli job missing parent_name".to_string());
        }
        let from = if meta.subcli.trim().is_empty() {
            "subcli"
        } else {
            meta.subcli.trim()
        };
        let req = EnqueueMailRequest {
            from: from.to_string(),
            to: to.to_string(),
            msg_type: Some("subcli_done".to_string()),
            system: true,
            signed: card_text.to_string(),
            target_term: None,
            bound_native_id: None,
            idempotency_key: (!meta.job.trim().is_empty())
                .then(|| format!("subcli_done:{}", meta.job.trim())),
            ..Default::default()
        };
        let res = enqueue_mail(project_root, &req).map_err(|e| e.message)?;
        let _ = kick_mail(project_root, to);
        if let Some(kick) = &self.delivery_kick {
            kick.notify_one();
        }
        Ok(res.id)
    }
}

/// Assemble the single shared [`SubcliService`] instance used by both `subcli.*`
/// RPC handlers and `codinghub-lifecycle`'s watchdog reap/GC hooks (`C1478` §2.3).
pub fn build_subcli_service(
    repo_root: PathBuf,
    env: &HashMap<String, String>,
    delivery_kick: Arc<Notify>,
) -> Arc<SubcliService> {
    let hc_bin = resolve_hc_bin_with(
        &|k| env.get(k).cloned(),
        &env_home_dir(env).to_string_lossy(),
    );
    let env_btree: BTreeMap<String, String> = env
        .iter()
        .filter(|(k, _)| k.as_str() != "HC_TERMINAL_ID")
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let tmux_socket = env
        .get("CODINGHUB_SUBCLI_TMUX_SOCKET")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let policy_path = env
        .get("CODINGHUB_SUBCLI_POLICY_FILE")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let backend = env
        .get("CODINGHUB_SUBCLI_BACKEND")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Arc::new(SubcliService::new(SubcliServiceConfig {
        project_root: None,
        env: env_btree,
        install_root: Some(repo_root),
        tmux_socket,
        hc_bin,
        pane_bin: None,
        policy_path,
        backend,
        mail_notifier: Some(Arc::new(CoreSubcliMailNotifier {
            delivery_kick: Some(delivery_kick),
        })),
    }))
}

fn host_internal_caller(root: &Path) -> VerifiedCaller {
    VerifiedCaller {
        seat: None,
        position: None,
        is_host_human: true,
        is_subcli: false,
        subcli_job: None,
        subcli_name: None,
        hc_term: None,
        cwd: root.to_path_buf(),
        project_root: Some(root.to_path_buf()),
        is_external: false,
        source: "core_watchdog_internal".to_string(),
        pid: Some(std::process::id()),
        lang: None,
    }
}

/// Assemble the production [`LifecycleService`] wired to real core adapters,
/// loop switches synchronized strictly from [`CoreLoopFlags`], and the shared
/// [`SubcliService`] instance for watchdog reap/GC (`C1478` §2.3).
pub fn build_lifecycle_service(repo_root: PathBuf, env: HashMap<String, String>, loop_flags: CoreLoopFlags, seat_mirror: Arc<RwLock<HashMap<String, SeatStateRecord>>>, delivery_kick: Arc<Notify>, subcli: Arc<SubcliService>) -> Arc<LifecycleService> {
    build_lifecycle_service_with_breaker(repo_root, env, loop_flags, seat_mirror, delivery_kick, subcli, None)
}

pub fn build_lifecycle_service_with_breaker(repo_root: PathBuf, env: HashMap<String, String>, loop_flags: CoreLoopFlags, seat_mirror: Arc<RwLock<HashMap<String, SeatStateRecord>>>, delivery_kick: Arc<Notify>, subcli: Arc<SubcliService>, breaker: Option<Arc<std::sync::Mutex<codinghub_mail::steps::identity::TerminalBreakerStore>>>) -> Arc<LifecycleService> {
    let switches = Arc::new(LifecycleLoopSwitches::new());
    switches.set_schedule_ticker_enabled(loop_flags.schedule);
    switches.set_watchdog_ticker_enabled(loop_flags.watchdog);

    let terminal_io = Arc::new(CoreTerminalIo::new(env.clone()));
    let mail_sender = Arc::new(CoreMailSender::new(Some(delivery_kick)));
    let seat_state_source = Arc::new(CoreSeatStateSource::new(seat_mirror));
    let rotate_settings_path = resolve_rotate_settings_path(&env);
    let limits_path = resolve_limits_path(&env);
    let registry_path = codinghub_project::roster::get_registry_path_with_env(&env);

    let mut wd_deps = WatchdogDeps::new(
        terminal_io.clone(),
        mail_sender.clone(),
        seat_state_source.clone(),
    );
    let subcli_reap = Arc::clone(&subcli);
    wd_deps.reap = Some(Arc::new(
        move |root: &Path, _now_ms: i64, _env: &BTreeMap<String, String>, timeout_ms: i64| {
            let svc = Arc::clone(&subcli_reap);
            let root_c = root.to_path_buf();
            let run = move || {
                let caller = host_internal_caller(&root_c);
                let params = SubcliReapParams {
                    project_root: Some(root_c.to_string_lossy().into_owned()),
                    extra: Default::default(),
                };
                svc.reap(Some(&caller), &params)
                    .map(|res| {
                        res.reaped
                            .into_iter()
                            .map(|item| ReapedJob {
                                job: item.job,
                                reason: Some(item.reason),
                            })
                            .collect::<Vec<_>>()
                    })
                    .map_err(|e| e.message)
            };
            if timeout_ms > 0 {
                let (tx, rx) = std::sync::mpsc::channel();
                std::thread::spawn(move || {
                    let _ = tx.send(run());
                });
                rx.recv_timeout(Duration::from_millis(timeout_ms as u64))
                    .map_err(|_| format!("reap timeout after {timeout_ms}ms"))?
            } else {
                run()
            }
        },
    ));
    let subcli_gc = Arc::clone(&subcli);
    wd_deps.gc = Some(Arc::new(
        move |root: &Path,
              days: i64,
              force: bool,
              _now_ms: i64,
              timeout_ms: i64,
              _env: &BTreeMap<String, String>| {
            let svc = Arc::clone(&subcli_gc);
            let root_c = root.to_path_buf();
            let run = move || {
                let caller = host_internal_caller(&root_c);
                let params = SubcliGcParams {
                    project_root: Some(root_c.to_string_lossy().into_owned()),
                    dir: None,
                    days: Some(days),
                    force: Some(force),
                    extra: Default::default(),
                };
                let val_list = |extra: &codinghub_rpc_types::ExtraFields, key: &str| -> Vec<Value> {
                    extra
                        .get(key)
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default()
                };
                svc.gc(Some(&caller), &params)
                    .map(|res| GcRawOutcome {
                        ok: res.ok.unwrap_or(true),
                        detail: None,
                        deleted_jobs: val_list(&res.extra, "deletedJobs"),
                        protected_jobs: val_list(&res.extra, "protectedJobs"),
                        timed_out: false,
                        errors: val_list(&res.extra, "errors"),
                    })
                    .map_err(|e| e.message)
            };
            if timeout_ms > 0 {
                let (tx, rx) = std::sync::mpsc::channel();
                std::thread::spawn(move || {
                    let _ = tx.send(run());
                });
                rx.recv_timeout(Duration::from_millis(timeout_ms as u64))
                    .map_err(|_| format!("gc timeout after {timeout_ms}ms"))?
            } else {
                run()
            }
        },
    ));

    let mut rotate_deps = codinghub_lifecycle::rotate::RotateDeps::new(terminal_io.clone(), mail_sender.clone());
    let screen_transport: Arc<dyn codinghub_mail::steps::screen::ScreenTransport> = Arc::new(CoreScreenTransport::new(terminal_io.clone(), breaker));
    rotate_deps.screen_transport = Some(screen_transport.clone());
    rotate_deps.stash_old_draft_fn = Some(codinghub_lifecycle::rotate::blue_green::default_stash_old_draft_with_transport(screen_transport));
    rotate_deps.env = env.clone();
    // C1491 / C1484 §2–3: Never maintain a local copy of lock credential stamping.
    // Reuse `codinghub_lifecycle::rotate::write_worker_credential_to_lock` exclusively
    // when the caller did not already stamp `req.worker_nonce`.
    let worker_env = env.clone();
    rotate_deps.spawn_detached_worker_fn = Some(Arc::new(move |req| {
        let mut req_owned = req.clone();
        if req_owned
            .worker_nonce
            .as_deref()
            .map(str::trim)
            .is_none_or(str::is_empty)
        {
            let caller = if req_owned.watchdog_internal {
                codinghub_lifecycle::rotate::RotateCaller::watchdog_internal()
            } else {
                codinghub_lifecycle::rotate::RotateCaller::human()
            };
            let nonce = codinghub_lifecycle::rotate::write_worker_credential_to_lock(
                &req_owned.root,
                &req_owned.role,
                &caller,
            )
            .map_err(|e| format!("write_worker_credential_to_lock failed: {}", e.message))?;
            req_owned.worker_nonce = Some(nonce);
        }

        let exe = worker_env
            .get("CODINGHUB_ROTATE_WORKER_EXE")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .map(Ok)
            .unwrap_or_else(|| {
                std::env::current_exe().map_err(|e| format!("current_exe failed: {e}"))
            })?;
        // C1500: spawn through the lifecycle fork/exec spawner, never
        // `std::process::Command` — Command closes every inherited fd
        // above 2 in the child before exec, which would drop the
        // launcher's per-seat flock fd (`--lock-fd` /
        // `CODINGHUB_ROTATE_LOCK_FD`) and break the seamless handoff.
        // The fork spawner clears `FD_CLOEXEC` just before fork,
        // restores it in the parent right after, setsids the child,
        // nulls its stdio, strips `HC_TERMINAL_ID`/`ROTATE_NOW_MS`,
        // and reaps it on a waiter thread.
        codinghub_lifecycle::rotate::spawn_detached_worker_exe(&exe, &req_owned)
    }));

    let service = LifecycleService::with_loop_switches(
        repo_root,
        rotate_settings_path,
        terminal_io,
        mail_sender,
        seat_state_source,
        switches,
    )
    .with_watchdog_deps(wd_deps)
    .with_rotate_deps(rotate_deps)
    .with_limits_path(limits_path)
    .with_registry_path(registry_path)
    .with_watchdog_env(env);

    Arc::new(service)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn i562_live_bare_shell_maps_status_absent_not_live() {
        let bare_shell = json!({
            "address": "t11",
            "state": "live",
            "status": null,
            "pid": 1840,
            "argv": ["/bin/bash"],
            "foreground": { "pid": 1840, "argv": ["/bin/bash"] }
        });
        let snap = json_to_terminal_snapshot(&bare_shell);
        assert!(snap.live, "bare shell terminal process is still live");
        assert_eq!(
            snap.state, None,
            "status=null must NOT fall back to process state 'live'"
        );
        assert_eq!(snap.env.get("terminalState").map(String::as_str), Some("live"));

        let running_bare = json!({
            "address": "t12",
            "state": "running",
            "status": null,
            "argv": ["/bin/bash"]
        });
        let snap_run = json_to_terminal_snapshot(&running_bare);
        assert!(snap_run.live);
        assert_eq!(snap_run.state, None);
    }

    #[test]
    fn i562_live_agent_with_status_preserves_status_state_and_metadata() {
        let active = json!({
            "address": "t13",
            "state": "live",
            "status": { "app": "claude-code", "state": "working", "msg": "running task" },
            "status_ms": 1700000000000_i64,
            "pid": 1845,
            "argv": ["/bin/bash"],
            "foreground": { "pid": 141889, "argv": ["claude"] }
        });
        let snap = json_to_terminal_snapshot(&active);
        assert!(snap.live);
        assert_eq!(snap.state.as_deref(), Some("working"));
        assert_eq!(snap.status_app.as_deref(), Some("claude-code"));
        assert_eq!(snap.env.get("statusMsg").map(String::as_str), Some("running task"));
        assert_eq!(snap.env.get("statusMs").map(String::as_str), Some("1700000000000"));
    }

    #[test]
    fn i562_exited_terminal_preserves_exited_state() {
        let exited = json!({
            "address": "t99",
            "state": "exited",
            "status": null,
            "argv": ["/bin/bash"]
        });
        let snap = json_to_terminal_snapshot(&exited);
        assert!(!snap.live);
        assert_eq!(snap.state.as_deref(), Some("exited"));
    }

}
