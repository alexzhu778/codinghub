//! Codex TUI-to-app-server Unix socket peer verification
//! (1:1 port of `server/codex-unix-peer.ts`).

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::OnceLock;

use js_blank::js_trim_end;
use ovis_herdr_env::env_traits::{CommandRequest, CommandRunner};
use regex::Regex;

use crate::error::LaunchProcessError;
use crate::unix_peer::ss_inode;

fn stream_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"^\S+:\s+\S+\s+\S+\s+\S+\s+0001\s+03\s+(\d+)").expect("static stream regex")
    })
}

fn unix_hit_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"^\S+:\s+\S+\s+\S+\s+(\S+)\s+0001\s+(\S+)\s+(\d+)\s+(/.*)$")
            .expect("static unix hit regex")
    })
}

fn ss_peer_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"^u_str\s+\d+\s+\d+\s+(.*)\s+(-?\d+)\s+\*\s+(-?\d+)\s*$")
            .expect("static ss peer regex")
    })
}

/// Parameters for [`codex_unix_peer`] and [`parse_codex_unix_peer`].
#[derive(Debug, Clone)]
pub struct CodexUnixPeerInput<'a> {
    pub path: &'a str,
    pub server: &'a BTreeSet<String>,
    pub tui: &'a BTreeSet<String>,
    pub launched: bool,
}

/// Pure parser matching `server/codex-unix-peer.ts` against `/proc/net/unix` and `ss` stdout.
#[must_use]
pub fn parse_codex_unix_peer(
    input: &CodexUnixPeerInput<'_>,
    proc_net_unix: &str,
    ss_stdout: &str,
) -> Option<String> {
    let mut listeners: Vec<String> = Vec::new();
    let mut accepted: Vec<String> = Vec::new();
    let mut tui_connected = false;

    let s_re = stream_re();
    let h_re = unix_hit_re();

    for line in proc_net_unix.split('\n') {
        if let Some(stream) = s_re.captures(line)
            && let Some(inode) = stream.get(1)
            && input.tui.contains(inode.as_str())
        {
            tui_connected = true;
        }
        let Some(hit) = h_re.captures(line) else {
            continue;
        };
        let flags = hit.get(1).map_or("", |m| m.as_str());
        let state = hit.get(2).map_or("", |m| m.as_str());
        let inode = hit.get(3).map_or("", |m| m.as_str());
        let name = hit.get(4).map_or("", |m| m.as_str());
        if name != input.path {
            continue;
        }
        let flags_num = u64::from_str_radix(flags, 16).unwrap_or(0);
        if (flags_num & 0x10000) != 0 {
            listeners.push(inode.to_string());
        } else if state == "03" && input.server.contains(inode) {
            accepted.push(inode.to_string());
        }
    }

    if listeners.len() != 1 || accepted.len() != 1 {
        return None;
    }
    let listener = listeners.first()?;
    if !input.server.contains(listener) {
        return None;
    }
    let connection = accepted.first()?;

    let mut named = false;
    let mut listed = false;
    let p_re = ss_peer_re();
    for line in ss_stdout.split('\n') {
        let Some(pair) = p_re.captures(line) else {
            continue;
        };
        let addr = pair.get(1).map_or("", |m| m.as_str());
        let conn_raw = pair.get(2).map_or("", |m| m.as_str());
        let client_raw = pair.get(3).map_or("", |m| m.as_str());

        let Ok(client) = ss_inode(client_raw) else {
            continue;
        };
        if client != "0" {
            named = true;
        }
        let Ok(conn) = ss_inode(conn_raw) else {
            continue;
        };
        if js_trim_end(addr) != input.path || conn != *connection {
            continue;
        }
        listed = true;
        if input.tui.contains(&client) {
            return Some(format!("{listener}:{connection}:{client}"));
        }
    }

    if !named && listed && input.launched && tui_connected {
        Some(format!("{listener}:{connection}:launch"))
    } else {
        None
    }
}

/// Verifies the established Unix stream peer between a Codex TUI and its app-server listener,
/// using `proc_net_unix_path` and an injectable [`CommandRunner`] for `ss -xHn state established`.
pub fn codex_unix_peer(
    input: &CodexUnixPeerInput<'_>,
    proc_net_unix_path: &Path,
    runner: &dyn CommandRunner,
) -> Result<Option<String>, LaunchProcessError> {
    let Ok(sockets) = std::fs::read_to_string(proc_net_unix_path) else {
        return Ok(None);
    };
    let mut req = CommandRequest::new(
        "ss",
        vec![
            "-xHn".to_string(),
            "state".to_string(),
            "established".to_string(),
        ],
    );
    req.timeout_ms = Some(1_000);
    req.max_stdout_bytes = Some(2 * 1024 * 1024);
    let Ok(output) = runner.run(&req) else {
        return Ok(None);
    };
    if output.timed_out || output.code != Some(0) {
        return Ok(None);
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(parse_codex_unix_peer(input, &sockets, &stdout))
}
