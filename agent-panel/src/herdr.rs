use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::UnixStream;
use toml_edit::DocumentMut;

pub const KIND_DATA: u8 = 0;
pub const KIND_CREDIT: u8 = 1;
pub const KIND_CLOSE: u8 = 2;
pub const KIND_RESIZE: u8 = 3;
pub const KIND_FOCUS: u8 = 4;
pub const MAX_FRAME_LEN: usize = 16 * 1024 * 1024;

pub fn encode_frame(channel: u32, kind: u8, payload: &[u8]) -> Vec<u8> {
    let len = u32::try_from(payload.len()).unwrap_or(u32::MAX);
    let mut buf = Vec::with_capacity(9 + payload.len());
    buf.extend_from_slice(&channel.to_le_bytes());
    buf.push(kind);
    buf.extend_from_slice(&len.to_le_bytes());
    buf.extend_from_slice(payload);
    buf
}

pub async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> Result<Option<(u32, u8, Vec<u8>)>> {
    let mut hdr = [0u8; 9];
    let mut read = 0;
    while read < 9 {
        let n = r.read(&mut hdr[read..]).await?;
        if n == 0 {
            if read == 0 {
                return Ok(None);
            }
            bail!("herdr-core framed stream EOF mid-header");
        }
        read += n;
    }

    let channel = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
    let kind = hdr[4];
    let len = u32::from_le_bytes([hdr[5], hdr[6], hdr[7], hdr[8]]) as usize;
    if len > MAX_FRAME_LEN {
        bail!("herdr-core frame too large: {len} bytes");
    }

    let mut payload = vec![0u8; len];
    if len > 0 {
        r.read_exact(&mut payload).await?;
    }
    Ok(Some((channel, kind, payload)))
}

pub struct HerdrAttachStream {
    pub channel: u32,
    pub early_frames: Vec<(u32, u8, Vec<u8>)>,
    pub reader: BufReader<OwnedReadHalf>,
    pub writer: OwnedWriteHalf,
}

#[derive(Debug, Error)]
pub enum HerdrError {
    #[error("herdr-core 未连接 ({socket}): {message}")]
    Unavailable { socket: String, message: String },
    #[error("herdr-core RPC 错误 [{kind}]: {message}")]
    Rpc { kind: String, message: String },
}

#[derive(Debug, Clone)]
pub struct HerdrClient {
    user_home: PathBuf,
    override_socket: Option<PathBuf>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct HerdrTerminal {
    pub address: String,
    pub name: Option<String>,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub argv: Vec<String>,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub status: Option<Value>,
    #[serde(default)]
    pub turn: Option<u64>,
    #[serde(default)]
    pub created_ms: Option<u64>,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub foreground: Option<Value>,
}

/// Detailed terminal view returned by `terminal.get`, preserving optional exit metadata
/// (`exit_code`, `signal`, `reason`) when a process finishes right after launch.
#[derive(Debug, Clone, Deserialize)]
pub struct HerdrTerminalDetails {
    #[serde(flatten)]
    pub terminal: HerdrTerminal,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub signal: Option<i32>,
    #[serde(default)]
    pub reason: Option<String>,
}

impl HerdrTerminal {
    pub fn status_word(&self) -> Option<String> {
        match &self.status {
            Some(Value::String(s)) => Some(s.clone()),
            Some(Value::Object(obj)) => obj
                .get("state")
                .and_then(Value::as_str)
                .map(str::to_string),
            _ => None,
        }
    }

    pub fn status_app(&self) -> Option<&str> {
        self.status
            .as_ref()
            .and_then(Value::as_object)
            .and_then(|obj| obj.get("app"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
    }

    pub fn foreground_pid(&self) -> Option<u32> {
        self.foreground
            .as_ref()
            .and_then(|fg| fg.get("pid"))
            .and_then(Value::as_u64)
            .and_then(|pid| u32::try_from(pid).ok())
    }

    pub fn foreground_argv(&self) -> Vec<String> {
        match self.foreground.as_ref().and_then(|fg| fg.get("argv")) {
            Some(Value::Array(arr)) => arr
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect(),
            Some(Value::String(s)) => s.split_whitespace().map(str::to_string).collect(),
            _ => Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct RunTerminalParams {
    pub argv: Vec<String>,
    pub cwd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    pub outlive_parent: bool,
    pub no_parent: bool,
    pub no_notify: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct HerdrReadResult {
    pub text: String,
    #[serde(default)]
    pub complete: bool,
    #[serde(default)]
    pub how: String,
    #[serde(default)]
    pub why: Option<String>,
}

impl HerdrClient {
    pub fn new(user_home: PathBuf) -> Self {
        Self {
            user_home,
            override_socket: None,
        }
    }

    #[cfg(test)]
    pub fn with_socket(user_home: PathBuf, socket_path: PathBuf) -> Self {
        Self {
            user_home,
            override_socket: Some(socket_path),
        }
    }

    pub fn socket_path(&self) -> PathBuf {
        if let Some(ref sock) = self.override_socket {
            return sock.clone();
        }
        resolve_socket_path(&self.user_home)
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Value> {
        self.call_with_timeout(method, params, Duration::from_secs(15))
            .await
    }

    /// I-087：可注入读超时的 RPC 通道；`send_text` 用 75s（大于 herdr-core
    /// `draft_wait=60s`），长草稿投递不再被 15s 默认读超时截断。
    pub async fn call_with_timeout(
        &self,
        method: &str,
        params: Value,
        read_timeout: Duration,
    ) -> Result<Value> {
        let socket_path = self.socket_path();
        let socket_str = socket_path.display().to_string();

        let stream = tokio::time::timeout(
            Duration::from_secs(5),
            UnixStream::connect(&socket_path),
        )
        .await
        .map_err(|_| HerdrError::Unavailable {
            socket: socket_str.clone(),
            message: "连接超时".to_string(),
        })?
        .map_err(|e| HerdrError::Unavailable {
            socket: socket_str.clone(),
            message: e.to_string(),
        })?;

        let (read_half, mut write_half) = stream.into_split();
        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        });
        let line_out = format!("{req}\n");

        tokio::time::timeout(read_timeout, async {
            write_half.write_all(line_out.as_bytes()).await?;
            write_half.flush().await?;

            let mut reader = BufReader::new(read_half);
            let mut line_in = String::new();
            let n = reader.read_line(&mut line_in).await?;
            if n == 0 {
                return Err(anyhow::Error::new(HerdrError::Unavailable {
                    socket: socket_str.clone(),
                    message: "herdr-core 关闭了连接".to_string(),
                }));
            }

            let reply: Value = serde_json::from_str(&line_in)
                .context("herdr-core 返回了无效 JSON")?;

            check_rpc_error(&reply)?;

            Ok(reply.get("result").cloned().unwrap_or(Value::Null))
        })
        .await
        .map_err(|_| HerdrError::Unavailable {
            socket: socket_str,
            message: format!("调用 {method} 超时"),
        })?
    }

    pub async fn attach_framed(
        &self,
        target: &str,
        cols: u16,
        rows: u16,
        history: usize,
    ) -> Result<HerdrAttachStream> {
        self.attach_framed_inner(target, cols, rows, history, None)
            .await
    }

    async fn attach_framed_inner(
        &self,
        target: &str,
        cols: u16,
        rows: u16,
        history: usize,
        resize_notifications: Option<bool>,
    ) -> Result<HerdrAttachStream> {
        let socket_path = self.socket_path();
        let socket_str = socket_path.display().to_string();

        let stream = tokio::time::timeout(
            Duration::from_secs(5),
            UnixStream::connect(&socket_path),
        )
        .await
        .map_err(|_| HerdrError::Unavailable {
            socket: socket_str.clone(),
            message: "连接超时".to_string(),
        })?
        .map_err(|e| HerdrError::Unavailable {
            socket: socket_str.clone(),
            message: e.to_string(),
        })?;

        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);

        let handshake = tokio::time::timeout(Duration::from_secs(15), async {
            let hello = json!({
                "jsonrpc": "2.0",
                "id": 0,
                "method": "hello",
                "params": { "framed": true }
            });
            write_half
                .write_all(format!("{hello}\n").as_bytes())
                .await?;
            write_half.flush().await?;

            let mut line_in = String::new();
            let n = reader.read_line(&mut line_in).await?;
            if n == 0 {
                return Err(anyhow::Error::new(HerdrError::Unavailable {
                    socket: socket_str.clone(),
                    message: "herdr-core 关闭了连接".to_string(),
                }));
            }

            let hello_reply: Value = serde_json::from_str(&line_in)
                .context("herdr-core hello 返回了无效 JSON")?;
            check_rpc_error(&hello_reply)?;

            let framed_ok = hello_reply
                .get("result")
                .and_then(|r| r.get("framed"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !framed_ok {
                return Err(anyhow::Error::new(HerdrError::Rpc {
                    kind: "protocol".to_string(),
                    message: "herdr-core 未启用 framed 协议".to_string(),
                }));
            }

            let mut attach_params = json!({
                "terminal": target,
                "observe": false,
                "history": history,
                "cols": cols.max(1),
                "rows": rows.max(1),
            });
            if let Some(rn) = resize_notifications {
                attach_params["resize_notifications"] = json!(rn);
            }
            let attach_req = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "terminal.attach",
                "params": attach_params,
            }))?;
            write_half
                .write_all(&encode_frame(0, KIND_DATA, &attach_req))
                .await?;
            write_half.flush().await?;

            let mut early_frames = Vec::new();
            let channel = loop {
                let Some((ch, kind, payload)) = read_frame(&mut reader).await? else {
                    return Err(anyhow::Error::new(HerdrError::Unavailable {
                        socket: socket_str.clone(),
                        message: "herdr-core 在 attach 握手期间关闭了连接".to_string(),
                    }));
                };
                if ch == 0 && kind == KIND_DATA {
                    let reply: Value = serde_json::from_slice(&payload)
                        .context("herdr-core terminal.attach 返回了无效 JSON")?;
                    check_rpc_error(&reply)?;
                    let ch_num = reply
                        .get("result")
                        .and_then(|r| r.get("channel"))
                        .and_then(Value::as_u64)
                        .context("herdr-core terminal.attach 响应缺少 channel")?;
                    break u32::try_from(ch_num).context("herdr-core channel 超出 u32 范围")?;
                } else {
                    early_frames.push((ch, kind, payload));
                }
            };

            Ok((channel, early_frames))
        })
        .await
        .map_err(|_| HerdrError::Unavailable {
            socket: socket_str,
            message: "terminal.attach 握手超时".to_string(),
        })??;

        Ok(HerdrAttachStream {
            channel: handshake.0,
            early_frames: handshake.1,
            reader,
            writer: write_half,
        })
    }

    pub async fn status(&self) -> Result<Value> {
        self.call("server.status", json!({})).await
    }

    pub async fn list_terminals(&self, all: bool) -> Result<Vec<HerdrTerminal>> {
        let res = self.call("terminal.list", json!({ "all": all })).await?;
        let arr = res
            .get("terminals")
            .cloned()
            .unwrap_or_else(|| Value::Array(vec![]));
        let terms: Vec<HerdrTerminal> =
            serde_json::from_value(arr).context("failed to parse terminal.list response")?;
        Ok(terms)
    }

    pub async fn get_terminal(&self, target: &str) -> Result<HerdrTerminal> {
        let res = self
            .call("terminal.get", json!({ "terminal": target }))
            .await?;
        serde_json::from_value(res).context("failed to parse terminal.get response")
    }

    pub async fn get_terminal_details(&self, target: &str) -> Result<HerdrTerminalDetails> {
        let res = self
            .call("terminal.get", json!({ "terminal": target }))
            .await?;
        serde_json::from_value(res).context("failed to parse terminal.get details response")
    }

    pub async fn run_terminal(&self, params: RunTerminalParams) -> Result<HerdrTerminal> {
        let val = serde_json::to_value(&params)?;
        let res = self.call("terminal.run", val).await?;
        serde_json::from_value(res).context("failed to parse terminal.run response")
    }

    pub async fn read_screen(&self, target: &str, lines: usize) -> Result<HerdrReadResult> {
        let res = self
            .call(
                "terminal.read",
                json!({ "terminal": target, "lines": lines }),
            )
            .await?;
        serde_json::from_value(res).context("failed to parse terminal.read response")
    }

    pub async fn send_text(&self, target: &str, text: &str) -> Result<Value> {
        self.call_with_timeout(
            "terminal.send",
            json!({ "terminal": target, "text": text }),
            Duration::from_secs(75),
        )
        .await
    }

    pub async fn send_keys(&self, target: &str, keys: Vec<String>) -> Result<Value> {
        self.call(
            "terminal.keys",
            json!({ "terminal": target, "keys": keys }),
        )
        .await
    }

    /// C796: Send text via a short-lived `terminal.attach` at the terminal's current `(cols, rows)`
    /// (so nothing is resized, matching `codinghub-ovisd` / upstream Ovis `adapter.ts:type()`)
    /// with bracketed paste, followed by a separate `terminal.keys(["Enter"])` after `submit_delay`.
    pub async fn send_paste_and_enter(
        &self,
        target: &str,
        text: &str,
        submit_delay: Duration,
    ) -> Result<()> {
        let clean = normalize_paste_text(text);
        let raw_term = self
            .call("terminal.get", json!({ "terminal": target }))
            .await?;
        let cols = raw_term
            .get("cols")
            .and_then(Value::as_u64)
            .and_then(|v| u16::try_from(v).ok())
            .unwrap_or(80)
            .max(1);
        let rows = raw_term
            .get("rows")
            .and_then(Value::as_u64)
            .and_then(|v| u16::try_from(v).ok())
            .unwrap_or(24)
            .max(1);
        let mut attach = self
            .attach_framed_inner(target, cols, rows, 0, Some(false))
            .await?;
        let paste_payload = format!("\x1b[200~{clean}\x1b[201~");
        attach
            .writer
            .write_all(&encode_frame(
                attach.channel,
                KIND_DATA,
                paste_payload.as_bytes(),
            ))
            .await?;
        attach.writer.flush().await?;
        let _ = attach
            .writer
            .write_all(&encode_frame(attach.channel, KIND_CLOSE, &[]))
            .await;
        let _ = attach.writer.flush().await;
        let _ = attach.writer.shutdown().await;
        drop(attach);

        if !submit_delay.is_zero() {
            tokio::time::sleep(submit_delay).await;
        }
        self.send_keys(target, vec!["Enter".to_string()]).await?;
        Ok(())
    }

    pub async fn interrupt(&self, target: &str) -> Result<Value> {
        self.call("terminal.interrupt", json!({ "terminal": target }))
            .await
    }

    /// D-107：keep 开关——开启后主程序死亡（含信号死）时 herdr 原地补 shell
    /// （同 t 编号/标签/cwd）；关闭后恢复普通语义。参数 {terminal, keep}，返回 Terminal。
    pub async fn keep_terminal(&self, target: &str, keep: bool) -> Result<HerdrTerminal> {
        let res = self
            .call("terminal.keep", json!({ "terminal": target, "keep": keep }))
            .await?;
        serde_json::from_value(res).context("failed to parse terminal.keep response")
    }

    pub async fn kill(&self, target: &str) -> Result<Value> {
        self.call("terminal.kill", json!({ "terminal": target }))
            .await
    }

    pub async fn rm(&self, target: &str) -> Result<Value> {
        self.call("terminal.rm", json!({ "terminal": target }))
            .await
    }

    pub async fn set_labels(
        &self,
        target: &str,
        labels: BTreeMap<String, String>,
    ) -> Result<HerdrTerminal> {
        let res = self
            .call(
                "terminal.label",
                json!({ "terminal": target, "labels": labels }),
            )
            .await?;
        serde_json::from_value(res).context("failed to parse terminal.label response")
    }
}

/// Resolve herdr-core socket path matching `herdr-core/src/paths.rs`:
/// 1. `$HC_SOCKET`
/// 2. `~/.config/herdr-core/config.toml` `socket` field
/// 3. `$XDG_RUNTIME_DIR/herdr-core/<session>.sock`
/// 4. `~/.local/state/herdr-core/<session>/<session>.sock`
pub fn resolve_socket_path(user_home: &Path) -> PathBuf {
    let resolved = resolve_socket_path_with_env(user_home, &|k| std::env::var(k).ok());
    if resolved.exists() {
        return resolved;
    }

    #[cfg(target_os = "linux")]
    if std::env::var_os("HC_SOCKET").is_none() && std::env::var_os("XDG_RUNTIME_DIR").is_none() {
        let session = std::env::var("HC_SESSION")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "default".to_string());
        if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
            if let Some(uid_str) = status
                .lines()
                .find_map(|l| l.strip_prefix("Uid:"))
                .and_then(|rest| rest.split_whitespace().next())
            {
                let candidate =
                    PathBuf::from(format!("/run/user/{uid_str}/herdr-core/{session}.sock"));
                if candidate.exists() {
                    return candidate;
                }
            }
        }
    }

    resolved
}

pub fn resolve_socket_path_with_env(
    user_home: &Path,
    get_env: &dyn Fn(&str) -> Option<String>,
) -> PathBuf {
    if let Some(sock) = get_env("HC_SOCKET").filter(|s| !s.trim().is_empty()) {
        return PathBuf::from(sock.trim());
    }

    let config_home = get_env("XDG_CONFIG_HOME")
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| user_home.join(".config"));
    let config_path = config_home.join("herdr-core").join("config.toml");

    if let Ok(toml_str) = std::fs::read_to_string(&config_path) {
        if let Ok(doc) = toml_str.parse::<DocumentMut>() {
            if let Some(sock) = doc
                .get("socket")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
            {
                return PathBuf::from(sock.trim());
            }
        }
    }

    let session = get_env("HC_SESSION")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "default".to_string());

    if let Some(runtime_dir) = get_env("XDG_RUNTIME_DIR").filter(|s| !s.trim().is_empty()) {
        return PathBuf::from(runtime_dir.trim())
            .join("herdr-core")
            .join(format!("{session}.sock"));
    }

    let state_home = get_env("XDG_STATE_HOME")
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| user_home.join(".local").join("state"));

    state_home
        .join("herdr-core")
        .join(&session)
        .join(format!("{session}.sock"))
}

/// Sanitize and validate instance name according to `herdr-core` rules:
/// 1-32 chars of `[a-z0-9-_]`, starting with `[a-z0-9]`, and not `t<digits>`.
pub fn sanitize_instance_name(raw: &str) -> Result<String> {
    let lower: String = raw
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();

    // Collapse repeated '-' and trim leading non-alphanumeric
    let mut collapsed = String::with_capacity(lower.len());
    let mut prev_dash = false;
    for c in lower.chars() {
        if c == '-' {
            if !prev_dash {
                collapsed.push(c);
            }
            prev_dash = true;
        } else {
            collapsed.push(c);
            prev_dash = false;
        }
    }

    let trimmed = collapsed
        .trim_start_matches(|c: char| !c.is_ascii_alphanumeric())
        .chars()
        .take(32)
        .collect::<String>()
        .trim_end_matches('-')
        .to_string();

    if trimmed.is_empty() {
        bail!("实例名称清洗后为空，请使用字母、数字、连字符或下划线");
    }

    let is_id_shaped = trimmed.strip_prefix('t').is_some_and(|rest| {
        let mut chars = rest.chars();
        matches!(chars.next(), Some('1'..='9'))
            && chars.all(|c| c.is_ascii_digit() || c.is_ascii_lowercase())
    });
    if is_id_shaped {
        bail!(
            "实例名称不能采用 t<数字/字母> 地址格式（如 t7、t4y，与 herdr 终端自动地址冲突，请换一个自定义名称）: {trimmed}"
        );
    }

    if !trimmed
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
        || !trimmed
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        || trimmed.len() > 32
    {
        bail!("非法实例名称: {trimmed}");
    }

    Ok(trimmed)
}

fn check_rpc_error(reply: &Value) -> Result<()> {
    if let Some(err) = reply.get("error").filter(|v| !v.is_null()) {
        let kind = err
            .get("data")
            .and_then(|d| d.get("kind"))
            .or_else(|| err.get("kind"))
            .and_then(Value::as_str)
            .unwrap_or("rpc")
            .to_string();
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown herdr-core error")
            .to_string();
        let hint = err
            .get("data")
            .and_then(|d| d.get("hint"))
            .and_then(Value::as_str);
        let full_msg = match hint {
            Some(h) if !h.is_empty() => format!("{msg} ({h})"),
            _ => msg,
        };
        return Err(anyhow::Error::new(HerdrError::Rpc {
            kind,
            message: full_msg,
        }));
    }
    Ok(())
}

fn normalize_paste_text(text: &str) -> String {
    let unified = text.replace("\r\n", "\n").replace('\r', "\n");
    let trimmed = unified.trim_matches('\n');
    if trimmed.ends_with('\\') {
        format!("{trimmed} ")
    } else {
        trimmed.to_string()
    }
}

pub fn env_to_btree(map: HashMap<String, String>) -> BTreeMap<String, String> {
    map.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    use tokio::net::UnixListener;

    #[test]
    fn sanitize_instance_name_validates_and_normalizes() {
        assert_eq!(sanitize_instance_name("Claude Work #1").unwrap(), "claude-work-1");
        assert_eq!(sanitize_instance_name("---abc_123---").unwrap(), "abc_123");
        assert!(sanitize_instance_name("t7").is_err());
        assert!(sanitize_instance_name("t4y").is_err());
        assert!(sanitize_instance_name("t1b").is_err());
        assert_eq!(sanitize_instance_name("tab").unwrap(), "tab");
        assert_eq!(sanitize_instance_name("t0a").unwrap(), "t0a");
        assert!(sanitize_instance_name("---").is_err());

        let long = "a".repeat(40);
        assert_eq!(sanitize_instance_name(&long).unwrap().len(), 32);
    }

    #[test]
    fn resolve_socket_path_precedence() {
        let tmp = tempdir().unwrap();
        let home = tmp.path();

        // 1. HC_SOCKET wins
        let p = resolve_socket_path_with_env(home, &|k| match k {
            "HC_SOCKET" => Some("/tmp/custom.sock".into()),
            "XDG_RUNTIME_DIR" => Some("/run/user/1000".into()),
            _ => None,
        });
        assert_eq!(p, PathBuf::from("/tmp/custom.sock"));

        // 2. config.toml wins over XDG_RUNTIME_DIR
        let cfg_dir = home.join(".config").join("herdr-core");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::write(cfg_dir.join("config.toml"), "socket = \"/tmp/from-toml.sock\"\n").unwrap();
        let p = resolve_socket_path_with_env(home, &|k| match k {
            "XDG_RUNTIME_DIR" => Some("/run/user/1000".into()),
            _ => None,
        });
        assert_eq!(p, PathBuf::from("/tmp/from-toml.sock"));

        // Remove config.toml for next tests
        std::fs::remove_file(cfg_dir.join("config.toml")).unwrap();

        // 3. XDG_RUNTIME_DIR
        let p = resolve_socket_path_with_env(home, &|k| match k {
            "XDG_RUNTIME_DIR" => Some("/run/user/1000".into()),
            "HC_SESSION" => Some("dev".into()),
            _ => None,
        });
        assert_eq!(p, PathBuf::from("/run/user/1000/herdr-core/dev.sock"));

        // 4. Fallback ~/.local/state
        let p = resolve_socket_path_with_env(home, &|_| None);
        assert_eq!(
            p,
            home.join(".local/state/herdr-core/default/default.sock")
        );
    }

    #[tokio::test]
    async fn plain_json_rpc_roundtrip_over_unix_socket() {
        let tmp = tempdir().unwrap();
        let sock_path = tmp.path().join("herdr.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (r, mut w) = stream.into_split();
            let mut reader = BufReader::new(r);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(req["method"], "server.status");
            let resp = json!({
                "jsonrpc": "2.0",
                "id": req["id"],
                "result": { "version": "0.2.0", "live": 1 }
            });
            w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
        });

        let client = HerdrClient::with_socket(tmp.path().to_path_buf(), sock_path);
        let status = client.status().await.unwrap();
        assert_eq!(status["version"], "0.2.0");
        assert_eq!(status["live"], 1);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn framed_wire_encode_and_read_roundtrip() {
        let mut wire = Vec::new();
        wire.extend_from_slice(&encode_frame(7, KIND_DATA, b"hello pty"));
        wire.extend_from_slice(&encode_frame(7, KIND_CREDIT, &9u32.to_le_bytes()));
        wire.extend_from_slice(&encode_frame(7, KIND_RESIZE, &[120, 0, 40, 0]));
        wire.extend_from_slice(&encode_frame(7, KIND_FOCUS, &[1]));
        wire.extend_from_slice(&encode_frame(7, KIND_CLOSE, &[]));

        let mut cursor = std::io::Cursor::new(wire);
        assert_eq!(
            read_frame(&mut cursor).await.unwrap(),
            Some((7, KIND_DATA, b"hello pty".to_vec()))
        );
        assert_eq!(
            read_frame(&mut cursor).await.unwrap(),
            Some((7, KIND_CREDIT, 9u32.to_le_bytes().to_vec()))
        );
        assert_eq!(
            read_frame(&mut cursor).await.unwrap(),
            Some((7, KIND_RESIZE, vec![120, 0, 40, 0]))
        );
        assert_eq!(
            read_frame(&mut cursor).await.unwrap(),
            Some((7, KIND_FOCUS, vec![1]))
        );
        assert_eq!(
            read_frame(&mut cursor).await.unwrap(),
            Some((7, KIND_CLOSE, vec![]))
        );
        assert_eq!(read_frame(&mut cursor).await.unwrap(), None);
    }

    #[tokio::test]
    async fn attach_framed_handshake_early_frames_data_credit_resize_close() {
        let tmp = tempdir().unwrap();
        let sock_path = tmp.path().join("herdr-framed.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (r, mut w) = stream.into_split();
            let mut reader = BufReader::new(r);

            // 1. Plain hello line
            let mut hello_line = String::new();
            reader.read_line(&mut hello_line).await.unwrap();
            let hello_req: Value = serde_json::from_str(&hello_line).unwrap();
            assert_eq!(hello_req["method"], "hello");
            assert_eq!(hello_req["params"]["framed"], true);
            let hello_resp = json!({
                "jsonrpc": "2.0",
                "id": hello_req["id"],
                "result": { "framed": true }
            });
            w.write_all(format!("{hello_resp}\n").as_bytes()).await.unwrap();
            w.flush().await.unwrap();

            // 2. Framed terminal.attach on channel 0
            let (ch, kind, payload) = read_frame(&mut reader).await.unwrap().unwrap();
            assert_eq!(ch, 0);
            assert_eq!(kind, KIND_DATA);
            let attach_req: Value = serde_json::from_slice(&payload).unwrap();
            assert_eq!(attach_req["method"], "terminal.attach");
            assert_eq!(attach_req["params"]["terminal"], "t1");
            assert_eq!(attach_req["params"]["cols"], 100);
            assert_eq!(attach_req["params"]["rows"], 30);

            // Send an early frame on channel 3 BEFORE channel 0 RPC reply, coalesced in same write!
            let mut batch = Vec::new();
            batch.extend_from_slice(&encode_frame(3, KIND_DATA, b"history> "));
            let attach_resp = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": attach_req["id"],
                "result": { "channel": 3 }
            }))
            .unwrap();
            batch.extend_from_slice(&encode_frame(0, KIND_DATA, &attach_resp));
            batch.extend_from_slice(&encode_frame(3, KIND_DATA, b"live output"));
            w.write_all(&batch).await.unwrap();
            w.flush().await.unwrap();

            // 3. Expect CREDIT + RESIZE + DATA + CLOSE from client
            let (c1, k1, p1) = read_frame(&mut reader).await.unwrap().unwrap();
            assert_eq!((c1, k1), (3, KIND_CREDIT));
            assert_eq!(u32::from_le_bytes(p1.try_into().unwrap()), 11);

            let (c2, k2, p2) = read_frame(&mut reader).await.unwrap().unwrap();
            assert_eq!((c2, k2), (3, KIND_RESIZE));
            assert_eq!(p2, [120, 0, 40, 0]);

            let (c3, k3, p3) = read_frame(&mut reader).await.unwrap().unwrap();
            assert_eq!((c3, k3, p3), (3, KIND_DATA, b"ls\n".to_vec()));

            let (c4, k4, p4) = read_frame(&mut reader).await.unwrap().unwrap();
            assert_eq!((c4, k4, p4), (3, KIND_CLOSE, Vec::new()));
        });

        let client = HerdrClient::with_socket(tmp.path().to_path_buf(), sock_path);
        let mut attach = client.attach_framed("t1", 100, 30, 2000).await.unwrap();
        assert_eq!(attach.channel, 3);
        assert_eq!(attach.early_frames, vec![(3, KIND_DATA, b"history> ".to_vec())]);

        let live = read_frame(&mut attach.reader).await.unwrap().unwrap();
        assert_eq!(live, (3, KIND_DATA, b"live output".to_vec()));

        attach
            .writer
            .write_all(&encode_frame(3, KIND_CREDIT, &11u32.to_le_bytes()))
            .await
            .unwrap();
        let mut resize_buf = [0u8; 4];
        resize_buf[0..2].copy_from_slice(&120u16.to_le_bytes());
        resize_buf[2..4].copy_from_slice(&40u16.to_le_bytes());
        attach
            .writer
            .write_all(&encode_frame(3, KIND_RESIZE, &resize_buf))
            .await
            .unwrap();
        attach
            .writer
            .write_all(&encode_frame(3, KIND_DATA, b"ls\n"))
            .await
            .unwrap();
        attach
            .writer
            .write_all(&encode_frame(3, KIND_CLOSE, &[]))
            .await
            .unwrap();
        attach.writer.flush().await.unwrap();

        server.await.unwrap();
    }

    #[test]
    fn terminal_foreground_helpers_parse_array_and_string_argv() {
        let t_arr: HerdrTerminal = serde_json::from_value(json!({
            "address": "t1",
            "foreground": {
                "pid": 4242,
                "argv": ["claude", "--resume", "abc-123"]
            }
        }))
        .unwrap();
        assert_eq!(t_arr.foreground_pid(), Some(4242));
        assert_eq!(t_arr.foreground_argv(), vec!["claude", "--resume", "abc-123"]);

        let t_str: HerdrTerminal = serde_json::from_value(json!({
            "address": "t2",
            "foreground": {
                "pid": 9001,
                "argv": "codex resume thread-1"
            }
        }))
        .unwrap();
        assert_eq!(t_str.foreground_pid(), Some(9001));
        assert_eq!(t_str.foreground_argv(), vec!["codex", "resume", "thread-1"]);

        let t_none: HerdrTerminal = serde_json::from_value(json!({ "address": "t3" })).unwrap();
        assert_eq!(t_none.foreground_pid(), None);
        assert!(t_none.foreground_argv().is_empty());
    }

    #[tokio::test]
    async fn c796_send_paste_and_enter_uses_non_resizing_attach_and_enter_key() {
        let tmp = tempdir().unwrap();
        let sock_path = tmp.path().join("herdr-paste.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let server = tokio::spawn(async move {
            // Connection 1: terminal.get to query current (cols, rows) without resizing
            let (stream0, _) = listener.accept().await.unwrap();
            let (r0, mut w0) = stream0.into_split();
            let mut reader0 = BufReader::new(r0);
            let mut get_line = String::new();
            reader0.read_line(&mut get_line).await.unwrap();
            let get_req: Value = serde_json::from_str(&get_line).unwrap();
            assert_eq!(get_req["method"], "terminal.get");
            assert_eq!(get_req["params"]["terminal"], "t-pi");
            let get_resp = json!({
                "jsonrpc": "2.0",
                "id": get_req["id"],
                "result": {
                    "address": "t-pi",
                    "cols": 180,
                    "rows": 45
                }
            });
            w0.write_all(format!("{get_resp}\n").as_bytes())
                .await
                .unwrap();
            w0.flush().await.unwrap();

            // Connection 2: framed terminal.attach preserving current (180, 45) + bracketed paste + close
            let (stream1, _) = listener.accept().await.unwrap();
            let (r1, mut w1) = stream1.into_split();
            let mut reader1 = BufReader::new(r1);

            let mut hello_line = String::new();
            reader1.read_line(&mut hello_line).await.unwrap();
            let hello_req: Value = serde_json::from_str(&hello_line).unwrap();
            assert_eq!(hello_req["method"], "hello");
            assert_eq!(hello_req["params"]["framed"], true);
            let hello_resp = json!({
                "jsonrpc": "2.0",
                "id": hello_req["id"],
                "result": { "framed": true }
            });
            w1.write_all(format!("{hello_resp}\n").as_bytes())
                .await
                .unwrap();
            w1.flush().await.unwrap();

            let (ch, kind, payload) = read_frame(&mut reader1).await.unwrap().unwrap();
            assert_eq!((ch, kind), (0, KIND_DATA));
            let attach_req: Value = serde_json::from_slice(&payload).unwrap();
            assert_eq!(attach_req["method"], "terminal.attach");
            assert_eq!(attach_req["params"]["terminal"], "t-pi");
            assert_eq!(attach_req["params"]["observe"], false);
            assert_eq!(attach_req["params"]["history"], 0);
            assert_eq!(attach_req["params"]["cols"], 180);
            assert_eq!(attach_req["params"]["rows"], 45);
            assert_eq!(attach_req["params"]["resize_notifications"], false);

            let attach_resp = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": attach_req["id"],
                "result": { "channel": 5 }
            }))
            .unwrap();
            w1.write_all(&encode_frame(0, KIND_DATA, &attach_resp))
                .await
                .unwrap();
            w1.flush().await.unwrap();

            let (dc, dk, dp) = read_frame(&mut reader1).await.unwrap().unwrap();
            assert_eq!((dc, dk), (5, KIND_DATA));
            assert_eq!(dp, b"\x1b[200~line1\nline2\\ \x1b[201~");

            let (cc, ck, cp) = read_frame(&mut reader1).await.unwrap().unwrap();
            assert_eq!((cc, ck, cp), (5, KIND_CLOSE, Vec::new()));

            // Connection 3: terminal.keys(["Enter"])
            let (stream2, _) = listener.accept().await.unwrap();
            let (r2, mut w2) = stream2.into_split();
            let mut reader2 = BufReader::new(r2);
            let mut keys_line = String::new();
            reader2.read_line(&mut keys_line).await.unwrap();
            let keys_req: Value = serde_json::from_str(&keys_line).unwrap();
            assert_eq!(keys_req["method"], "terminal.keys");
            assert_eq!(keys_req["params"]["terminal"], "t-pi");
            assert_eq!(keys_req["params"]["keys"], json!(["Enter"]));
            let keys_resp = json!({
                "jsonrpc": "2.0",
                "id": keys_req["id"],
                "result": { "ok": true }
            });
            w2.write_all(format!("{keys_resp}\n").as_bytes())
                .await
                .unwrap();
            w2.flush().await.unwrap();
        });

        let client = HerdrClient::with_socket(tmp.path().to_path_buf(), sock_path);
        client
            .send_paste_and_enter("t-pi", "\r\nline1\r\nline2\\\r\n", Duration::from_millis(10))
            .await
            .unwrap();
        server.await.unwrap();
    }
}
