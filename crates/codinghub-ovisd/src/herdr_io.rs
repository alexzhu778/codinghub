//! Async Unix Domain Socket JSON-RPC 2.0 client for `herdr-core` (`herdr_io.rs`).
//! Implements `HerdrTransport` including `call`, `subscribe_events`, and `attach_pane`.
//! Strictly read-only during R1; never proactively mutates panes, labels, or geometry.

use crate::state::{
    BoxFuture, HerdrEventStream, HerdrTransport, PtyAttachOpts, PtyInbound, PtyStreamHandle,
};
use anyhow::{anyhow, Context as _, Result};
use axum::body::Bytes;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::mpsc;

pub struct HerdrUdsClient {
    socket_path: Option<PathBuf>,
    next_id: AtomicU64,
    next_writer_token: AtomicU64,
    timeout: Duration,
    live_writers: Arc<Mutex<HashMap<String, (u64, mpsc::Sender<PtyInbound>)>>>,
}

impl HerdrUdsClient {
    pub fn new(explicit_socket: Option<PathBuf>) -> Self {
        let socket_path = explicit_socket.or_else(discover_herdr_socket);
        Self {
            socket_path,
            next_id: AtomicU64::new(1),
            next_writer_token: AtomicU64::new(1),
            timeout: Duration::from_secs(4),
            live_writers: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    async fn call_inner(&self, method: &str, params: Value) -> Result<Value> {
        let sock = self
            .socket_path
            .as_ref()
            .ok_or_else(|| anyhow!("herdr-core socket not configured or discovered"))?;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let req_line = format!(
            "{}\n",
            serde_json::to_string(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": params,
            }))?
        );

        let fut = async {
            let mut stream = UnixStream::connect(sock)
                .await
                .with_context(|| format!("connect herdr-core socket {}", sock.display()))?;
            stream.write_all(req_line.as_bytes()).await?;
            stream.flush().await?;

            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            let n = reader.read_line(&mut line).await?;
            if n == 0 {
                anyhow::bail!("herdr-core closed connection before replying to {method}");
            }
            let reply: Value = serde_json::from_str(line.trim())
                .with_context(|| format!("invalid JSON-RPC reply for {method}"))?;
            if let Some(err) = reply.get("error") {
                let msg = err
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("herdr-core RPC error");
                let code = err
                    .get("code")
                    .and_then(Value::as_i64)
                    .unwrap_or(-32000);
                anyhow::bail!("herdr-core error ({code}): {msg}");
            }
            Ok(reply.get("result").cloned().unwrap_or(Value::Null))
        };

        let call_timeout = if method == "terminal.send" {
            self.timeout.max(Duration::from_secs(20))
        } else {
            self.timeout
        };
        tokio::time::timeout(call_timeout, fut)
            .await
            .map_err(|_| anyhow!("herdr-core RPC timeout for {method}"))?
    }

    async fn subscribe_events_inner(&self) -> Result<HerdrEventStream> {
        let sock = self
            .socket_path
            .as_ref()
            .ok_or_else(|| anyhow!("herdr-core socket not configured or discovered"))?;
        crate::herdr_stream::subscribe_events(sock).await
    }

    async fn attach_pane_inner(
        &self,
        pane_id: &str,
        opts: PtyAttachOpts,
    ) -> Result<PtyStreamHandle> {
        let sock = self
            .socket_path
            .as_ref()
            .ok_or_else(|| anyhow!("herdr-core socket not configured or discovered"))?;
        // Always open a writable attach channel (matching Ovis `attach-session.ts:221`; read-only
        // enforcement stays in `session_hub.rs`) and register it in `live_writers` so both interactive
        // keystrokes and automatic terminal replies use the 0ms live channel instead of 400ms short attaches.
        let handle = crate::herdr_stream::attach_pane(sock, pane_id, opts).await?;
        let token = self.next_writer_token.fetch_add(1, Ordering::Relaxed);
        let tx_watch = handle.input_tx.clone();
        let pane_key = pane_id.to_string();
        if let Ok(mut guard) = self.live_writers.lock() {
            guard.insert(pane_key.clone(), (token, tx_watch.clone()));
        }
        let writers = Arc::clone(&self.live_writers);
        tokio::spawn(async move {
            tx_watch.closed().await;
            if let Ok(mut guard) = writers.lock() {
                if guard.get(&pane_key).is_some_and(|(t, _)| *t == token) {
                    guard.remove(&pane_key);
                }
            }
        });
        Ok(handle)
    }

    async fn write_pane_raw_inner(
        &self,
        pane_id: &str,
        bytes: Bytes,
        automatic: bool,
    ) -> Result<()> {
        let live_tx = self
            .live_writers
            .lock()
            .ok()
            .and_then(|mut guard| {
                if let Some((_, tx)) = guard.get(pane_id) {
                    if !tx.is_closed() {
                        return Some(tx.clone());
                    }
                    guard.remove(pane_id);
                }
                None
            });
        if let Some(tx) = live_tx {
            let msg = if automatic {
                PtyInbound::AutomaticData(bytes.clone())
            } else {
                PtyInbound::Data(bytes.clone())
            };
            if tx.send(msg).await.is_ok() {
                return Ok(());
            }
        }

        let sock = self
            .socket_path
            .as_ref()
            .ok_or_else(|| anyhow!("herdr-core socket not configured or discovered"))?;
        let (cols, rows) = match self
            .call_inner("terminal.get", json!({ "terminal": pane_id }))
            .await
        {
            Ok(info) => (
                info.get("cols")
                    .and_then(Value::as_u64)
                    .and_then(|v| u16::try_from(v).ok())
                    .unwrap_or(120),
                info.get("rows")
                    .and_then(Value::as_u64)
                    .and_then(|v| u16::try_from(v).ok())
                    .unwrap_or(40),
            ),
            Err(_) => (120, 40),
        };
        crate::herdr_stream::write_pane_bytes(sock, pane_id, cols, rows, &bytes, automatic).await
    }
}

impl HerdrTransport for HerdrUdsClient {
    fn call(&self, method: &str, params: Value) -> BoxFuture<'_, Result<Value>> {
        let method = method.to_string();
        Box::pin(async move { self.call_inner(&method, params).await })
    }

    fn socket_path(&self) -> Option<PathBuf> {
        self.socket_path.clone()
    }

    fn subscribe_events(&self) -> BoxFuture<'_, Result<HerdrEventStream>> {
        Box::pin(async move { self.subscribe_events_inner().await })
    }

    fn attach_pane(
        &self,
        pane_id: &str,
        opts: PtyAttachOpts,
    ) -> BoxFuture<'_, Result<PtyStreamHandle>> {
        let pane_id = pane_id.to_string();
        Box::pin(async move { self.attach_pane_inner(&pane_id, opts).await })
    }

    fn write_pane_raw(
        &self,
        pane_id: &str,
        bytes: Bytes,
        automatic: bool,
    ) -> BoxFuture<'_, Result<()>> {
        let pane_id = pane_id.to_string();
        Box::pin(async move { self.write_pane_raw_inner(&pane_id, bytes, automatic).await })
    }
}

/// Resolve `herdr-core` Unix socket via the ported upstream `ovis_herdr_core_proto::core_socket()`
/// (`HC_SOCKET` -> `$XDG_CONFIG_HOME/herdr-core/config.toml` -> `$XDG_RUNTIME_DIR/herdr-core/<HC_SESSION|default>.sock`
/// -> `/run/user/<uid>/herdr-core/...` -> `$XDG_STATE_HOME/herdr-core/...`), while preserving
/// explicit `HERDR_CORE_SOCKET` test override. Deliberately ignores legacy `HERDR_SOCKET`.
pub fn discover_herdr_socket_with_env(
    env: &std::collections::HashMap<String, String>,
) -> Option<PathBuf> {
    if let Some(v) = env.get("HERDR_CORE_SOCKET") {
        let t = v.trim();
        if !t.is_empty() {
            return Some(PathBuf::from(t));
        }
    }
    let resolved = ovis_herdr_core_proto::core_socket::core_socket(
        &ovis_herdr_core_proto::core_socket::CoreSocketOptions {
            env: env.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
            ..Default::default()
        },
    );
    let path = resolved.path.trim();
    if path.is_empty() {
        None
    } else {
        Some(PathBuf::from(path))
    }
}

/// Discover `herdr-core` Unix socket from current process environment via `ovis_herdr_core_proto::core_socket()`.
pub fn discover_herdr_socket() -> Option<PathBuf> {
    let env: std::collections::HashMap<String, String> = std::env::vars().collect();
    discover_herdr_socket_with_env(&env)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn discovers_default_socket_under_xdg_runtime_dir_herdr_core() {
        let dir = tempfile::tempdir().unwrap();
        let herdr_dir = dir.path().join("herdr-core");
        std::fs::create_dir_all(&herdr_dir).unwrap();
        let sock = herdr_dir.join("default.sock");
        std::fs::write(&sock, b"").unwrap();

        let mut env = HashMap::new();
        env.insert("HOME".to_string(), dir.path().to_string_lossy().into_owned());
        env.insert(
            "XDG_RUNTIME_DIR".to_string(),
            dir.path().to_string_lossy().into_owned(),
        );
        // Legacy HERDR_SOCKET carrying a stale path MUST be ignored.
        env.insert(
            "HERDR_SOCKET".to_string(),
            "/tmp/stale-legacy-herdr.sock".to_string(),
        );
        let found = discover_herdr_socket_with_env(&env).expect("must resolve default.sock");
        assert_eq!(found, sock);
    }

    #[test]
    fn respects_hc_socket_override() {
        let dir = tempfile::tempdir().unwrap();
        let custom = dir.path().join("custom-hc.sock");
        let mut env = HashMap::new();
        env.insert("HOME".to_string(), dir.path().to_string_lossy().into_owned());
        env.insert(
            "XDG_RUNTIME_DIR".to_string(),
            dir.path().to_string_lossy().into_owned(),
        );
        env.insert(
            "HC_SOCKET".to_string(),
            custom.to_string_lossy().into_owned(),
        );
        let found = discover_herdr_socket_with_env(&env).expect("must resolve HC_SOCKET");
        assert_eq!(found, custom);
    }

    #[test]
    fn respects_socket_configured_in_herdr_core_config_toml() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_dir = dir.path().join("cfg").join("herdr-core");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        let configured_sock = dir.path().join("from-config.sock");
        std::fs::write(
            cfg_dir.join("config.toml"),
            format!("socket = \"{}\"\n", configured_sock.display()),
        )
        .unwrap();

        let mut env = HashMap::new();
        env.insert("HOME".to_string(), dir.path().to_string_lossy().into_owned());
        env.insert(
            "XDG_CONFIG_HOME".to_string(),
            dir.path().join("cfg").to_string_lossy().into_owned(),
        );
        env.insert(
            "XDG_RUNTIME_DIR".to_string(),
            dir.path().to_string_lossy().into_owned(),
        );
        let found = discover_herdr_socket_with_env(&env).expect("must resolve config.toml socket");
        assert_eq!(found, configured_sock);
    }
}
