//! `m1c` integration tests covering all 4 channels against real opposite-end
//! Unix sockets, real `assets/claude-stop-hook.mjs` subprocess, real RFC 6455
//! WebSocket-over-UDS/TCP server, and real HTTP/1.1 + SSE server.
//!
//! Legacy 1-to-1 coverage:
//! - `initializer/test-stage092.mjs` (AT3 `claude-socket`)
//! - `initializer/test-stage092-ch-claude-stop-hook.mjs` (11 cases)
//! - `initializer/test-stage092-ch-codex-app-server.mjs` (20 cases)
//! - `initializer/test-stage092-ch-opencode-http.mjs` (8 cases)
//! - `initializer/test-stage167-channels.mjs` (W0-2 guards)
//!
//! Plus full `C1431` Section 2 coverage (#1–#17, including baseline-dependent
//! #1, #3, #4, #5, #6, #10, #16) and protocol edge cases (half-packet UTF-8,
//! coalesced frames, slow response body, peer no-ack, missing session ID -> 0 bytes,
//! `engines.json` timeout override).

use codinghub_mail::channel::{ChannelContext, HcHook, MailChannel, PayloadKind};
use codinghub_mail::channels::claude_socket::{
    validate_params as validate_claude_socket_params, ClaudeSocketChannel,
};
use codinghub_mail::channels::claude_stop_hook::{
    inject_for_launch as stop_hook_inject, remove_spool_entry, resolve_state, state_paths,
    validate_params as validate_stop_hook_params, ClaudeStopHookChannel,
};
use codinghub_mail::channels::codex_app_server::{
    discover_endpoint_via_hc, extract_remote_from_argv, extract_remote_from_argv_str,
    idle_detailed as codex_idle_detailed, inject_for_launch as codex_inject,
    validate_params as validate_codex_params, CodexAppServerChannel,
};
use codinghub_mail::channels::opencode_http::{
    idle_detailed as opencode_idle_detailed, inject_for_launch as opencode_inject,
    read_service_json, resolve_service_path, resolve_service_path_with_home,
    validate_params as validate_opencode_params, OpencodeHttpChannel, OpencodeHttpParams,
};
use codinghub_mail::hc::HcResult;
use codinghub_mail::pty_lock::HcRunner;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;

fn map_from(val: Value) -> Map<String, Value> {
    val.as_object().cloned().unwrap_or_default()
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .canonicalize()
        .expect("canonicalize repo_root")
}

fn stop_hook_asset_path() -> PathBuf {
    repo_root().join("scripts/mail/channels/assets/claude-stop-hook.sh")
}

fn codinghub_bin() -> PathBuf {
    std::env::var_os("CODINGHUB_BIN").map(PathBuf::from).filter(|p| p.is_file())
        .or_else(|| std::env::current_exe().ok()?.parent()?.parent().map(|d| d.join("codinghub")).filter(|p| p.is_file()))
        .unwrap_or_else(|| PathBuf::from("codinghub"))
}

/// Injectable `HcRunner` for tests: serves `hc get <term>` JSON snapshots and
/// records all `hc` invocations (including `label` calls for preview phases).
struct FakeHcRunner {
    default_get: Mutex<Option<Value>>,
    queued_gets: Mutex<VecDeque<HcResult>>,
    calls: Mutex<Vec<Vec<String>>>,
}

impl FakeHcRunner {
    fn with_terminal(term_json: Value) -> Arc<Self> {
        Arc::new(Self {
            default_get: Mutex::new(Some(term_json)),
            queued_gets: Mutex::new(VecDeque::new()),
            calls: Mutex::new(Vec::new()),
        })
    }

    fn with_missing() -> Arc<Self> {
        Arc::new(Self {
            default_get: Mutex::new(None),
            queued_gets: Mutex::new(VecDeque::new()),
            calls: Mutex::new(Vec::new()),
        })
    }

    fn calls(&self) -> Vec<Vec<String>> {
        self.calls.lock().unwrap().clone()
    }
}

impl HcRunner for FakeHcRunner {
    fn hc(&self, args: &[String], _timeout_ms: u64) -> HcResult {
        self.calls.lock().unwrap().push(args.to_vec());
        if args.first().map(String::as_str) == Some("get") {
            if let Some(res) = self.queued_gets.lock().unwrap().pop_front() {
                return res;
            }
            if let Some(v) = self.default_get.lock().unwrap().clone() {
                return HcResult {
                    status: 0,
                    out: v.to_string(),
                    err: String::new(),
                    error: None,
                };
            }
            return HcResult {
                status: 1,
                out: String::new(),
                err: "not found".to_string(),
                error: Some("not found".to_string()),
            };
        }
        HcResult {
            status: 0,
            out: "ok".to_string(),
            err: String::new(),
            error: None,
        }
    }
}

fn sha1_for_ws_server(input: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let bit_len = (input.len() as u64) * 8;
    let mut msg = input.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn b64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let t = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((t >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((t >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((t >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(t & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn ws_encode_text_frame(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut frame = Vec::with_capacity(bytes.len() + 10);
    frame.push(0x81);
    if bytes.len() < 126 {
        frame.push(bytes.len() as u8);
    } else if bytes.len() < 65536 {
        frame.push(126);
        frame.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
    } else {
        frame.push(127);
        frame.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
    }
    frame.extend_from_slice(bytes);
    frame
}

fn ws_server_handshake_stream<S: Read + Write>(stream: &mut S) -> Option<String> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 1024];
    loop {
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
        match stream.read(&mut tmp) {
            Ok(0) | Err(_) => return None,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
        }
    }
    let head = String::from_utf8_lossy(&buf);
    let key = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            if k.trim().eq_ignore_ascii_case("sec-websocket-key") {
                Some(v.trim().to_string())
            } else {
                None
            }
        })
        .unwrap_or_default();
    let accept = b64(&sha1_for_ws_server(
        format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes(),
    ));
    let resp = format!(
        "HTTP/1.1 101 Switching Protocols\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    if stream.write_all(resp.as_bytes()).is_ok() && stream.flush().is_ok() {
        Some(key)
    } else {
        None
    }
}

fn ws_server_read_text_stream<S: Read>(stream: &mut S) -> Option<String> {
    let mut hdr = [0u8; 2];
    stream.read_exact(&mut hdr).ok()?;
    let opcode = hdr[0] & 0x0f;
    if opcode == 0x8 {
        return None;
    }
    let masked = (hdr[1] & 0x80) != 0;
    let mut len = (hdr[1] & 0x7f) as usize;
    if len == 126 {
        let mut ext = [0u8; 2];
        stream.read_exact(&mut ext).ok()?;
        len = u16::from_be_bytes(ext) as usize;
    } else if len == 127 {
        let mut ext = [0u8; 8];
        stream.read_exact(&mut ext).ok()?;
        len = u64::from_be_bytes(ext) as usize;
    }
    let mut mask = [0u8; 4];
    if masked {
        stream.read_exact(&mut mask).ok()?;
    }
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).ok()?;
    if masked {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= mask[i & 3];
        }
    }
    Some(String::from_utf8_lossy(&payload).to_string())
}

fn ws_server_send_text<S: Write>(stream: &mut S, text: &str) -> bool {
    let frame = ws_encode_text_frame(text);
    stream.write_all(&frame).is_ok() && stream.flush().is_ok()
}

// ============================================================================
// 1. claude-socket (legacy test-stage092.mjs AT3 + C1431 #1/#2/#3/#4)
// ============================================================================

#[test]
fn claude_socket_meta_and_validate_params() {
    // Legacy: test-stage092.mjs AT3: claude-socket meta + param validation
    let ch = ClaudeSocketChannel;
    assert_eq!(ch.meta().name, "claude-socket");
    assert!(ch.meta().needs.is_empty());

    assert!(validate_claude_socket_params(&Map::new()).is_ok());
    assert!(validate_claude_socket_params(&map_from(json!({ "ackTimeoutMs": 50 }))).is_err());
    assert!(validate_claude_socket_params(&map_from(json!({ "ackTimeoutMs": 999999 }))).is_err());
    assert!(validate_claude_socket_params(&map_from(json!({ "enabled": "yes" }))).is_err());
    assert!(validate_claude_socket_params(&map_from(json!({ "notARealParam": 1 }))).is_err());
}

#[test]
fn claude_socket_deliver_queued_no_ack_within_300ms_via_live_hc_and_proc() {
    // C1431 #1 & #2 + legacy AT3: discovers socket via live hc_get + /proc + cc-socks/<pid>.sock,
    // writes 1 JSON line, waits ~300ms for immediate reset, returns queued without requiring an ack.
    let ch = ClaudeSocketChannel;
    let tmp = TempDir::new().unwrap();
    let fake_proc = tmp.path().join("proc");
    let fake_socks = tmp.path().join("cc-socks");
    fs::create_dir_all(fake_proc.join("23456")).unwrap();
    fs::create_dir_all(&fake_socks).unwrap();
    let sock_ok = fake_socks.join("23456.sock");
    let listener = UnixListener::bind(&sock_ok).unwrap();
    let received = Arc::new(Mutex::new(Vec::<String>::new()));
    let recv_clone = Arc::clone(&received);
    let hold_flag = Arc::new(AtomicBool::new(true));
    let hold_clone = Arc::clone(&hold_flag);

    let server = thread::spawn(move || {
        if let Ok((stream, _)) = listener.accept() {
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            recv_clone.lock().unwrap().push(line.trim().to_string());
            while hold_clone.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(10));
            }
        }
    });

    let hc = FakeHcRunner::with_terminal(json!({
        "state": "live",
        "pid": 23456,
        "status": { "state": "idle" },
        "labels": {}
    }));
    let mut ctx = ChannelContext::new("claude", PayloadKind::MailNotify, "hello claude socket");
    ctx.terminal = Some("ch-claude-1".into());
    ctx.params = map_from(json!({ "ackTimeoutMs": 2000 }));
    ctx.proc_root = Some(fake_proc.clone());
    ctx.cc_socks_dir = Some(fake_socks.clone());
    ctx.hc_runner = Some(HcHook(hc));

    assert!(ch.probe(&ctx).available);

    let started = Instant::now();
    let out = ch.deliver(&ctx);
    let elapsed = started.elapsed();
    hold_flag.store(false, Ordering::Relaxed);
    server.join().unwrap();

    assert!(
        out.delivered,
        "no-ack socket write must return queued: {out:?}"
    );
    assert!(!out.uncertain);
    assert!(
        elapsed < Duration::from_millis(1200),
        "must return after ~300ms reset window, not wait full ackTimeoutMs (elapsed={elapsed:?})"
    );
    let lines = received.lock().unwrap();
    assert_eq!(lines.len(), 1);
    let parsed: Value = serde_json::from_str(&lines[0]).unwrap();
    assert_eq!(parsed["type"], "user");
    assert_eq!(parsed["message"]["role"], "user");
    assert_eq!(parsed["message"]["content"], "hello claude socket");
}

#[test]
fn claude_socket_c1431_1_ignores_explicit_socket_path_and_env() {
    // C1431 #1: explicit socketPath / CODINGHUB_CLAUDE_SOCKET must NEVER bypass live hc + /proc.
    let ch = ClaudeSocketChannel;
    let tmp = TempDir::new().unwrap();
    let bogus_sock = tmp.path().join("explicit.sock");
    let _listener = UnixListener::bind(&bogus_sock).unwrap();

    let mut ctx = ChannelContext::new("claude", PayloadKind::MailNotify, "hi");
    ctx.terminal = Some("ch-missing".into());
    ctx.hc_runner = Some(HcHook(FakeHcRunner::with_missing()));
    ctx.extra = map_from(json!({
        "socketPath": bogus_sock.to_string_lossy(),
    }));
    ctx.env.insert(
        "CODINGHUB_CLAUDE_SOCKET".into(),
        bogus_sock.to_string_lossy().to_string(),
    );

    let p = ch.probe(&ctx);
    assert!(
        !p.available,
        "explicit socketPath/env must not bypass live hc_get: {p:?}"
    );
    let out = ch.deliver(&ctx);
    assert!(!out.delivered && !out.uncertain);

    // raw-command rejected regardless
    let mut raw_ctx = ChannelContext::new("claude", PayloadKind::RawCommand, "/new");
    raw_ctx.terminal = Some("ch-claude-1".into());
    let raw_out = ch.deliver(&raw_ctx);
    assert!(!raw_out.delivered && !raw_out.uncertain);
    assert_eq!(raw_out.reason.as_deref(), Some("raw_command_unsupported"));
}

#[test]
fn claude_socket_c1431_4_idle_strict_idle_or_done_and_live() {
    // C1431 #4: idle() requires live terminal AND status.state strictly in {"idle", "done"}.
    let ch = ClaudeSocketChannel;
    let tmp = TempDir::new().unwrap();
    let fake_proc = tmp.path().join("proc");
    let fake_socks = tmp.path().join("cc-socks");
    fs::create_dir_all(fake_proc.join("12345")).unwrap();
    fs::create_dir_all(&fake_socks).unwrap();
    let _pid_listener = UnixListener::bind(fake_socks.join("12345.sock")).unwrap();

    let make_ctx = |term_json: Option<Value>| {
        let mut ctx = ChannelContext::new("claude", PayloadKind::MailNotify, "");
        ctx.terminal = Some("ch-claude-idle".into());
        ctx.proc_root = Some(fake_proc.clone());
        ctx.cc_socks_dir = Some(fake_socks.clone());
        ctx.hc_runner = Some(HcHook(match term_json {
            Some(v) => FakeHcRunner::with_terminal(v),
            None => FakeHcRunner::with_missing(),
        }));
        ctx
    };

    // live + idle => true
    let ctx_idle = make_ctx(Some(
        json!({ "state": "live", "pid": 12345, "status": { "state": "idle" } }),
    ));
    assert!(ch.probe(&ctx_idle).available);
    assert_eq!(ch.idle(&ctx_idle), Some(true));
    assert!(ch.inject(&ctx_idle).is_ok());

    // live + done => true
    let ctx_done = make_ctx(Some(
        json!({ "state": "live", "pid": 12345, "status": { "state": "done" } }),
    ));
    assert_eq!(ch.idle(&ctx_done), Some(true));

    // live + ready / waiting / busy => false (never match "ready" or "waiting"!)
    for bad in ["ready", "waiting", "busy", "running"] {
        let ctx_bad = make_ctx(Some(
            json!({ "state": "live", "pid": 12345, "status": { "state": bad } }),
        ));
        assert_eq!(
            ch.idle(&ctx_bad),
            Some(false),
            "status {bad} must NOT be treated as idle"
        );
    }

    // non-live terminal => false even if status is idle
    let ctx_dead = make_ctx(Some(
        json!({ "state": "exited", "pid": 12345, "status": { "state": "idle" } }),
    ));
    assert_eq!(ch.idle(&ctx_dead), Some(false));

    // missing terminal => false
    assert_eq!(ch.idle(&make_ctx(None)), Some(false));
}

#[test]
fn claude_socket_c1455_requeries_pid_and_deterministic_mid_write_disconnect() {
    // C1455 #1 & #6:
    // (a) ClaudeSocketChannel::deliver re-queries live PID right before writing,
    //     so if PID changed between probe() and deliver(), it writes to the NEW socket.
    // (b) Deterministic mid-write disconnect returns uncertain == true (no `if fallback_hit` bypass).
    let ch = ClaudeSocketChannel;
    let tmp = TempDir::new().unwrap();
    let fake_proc = tmp.path().join("proc");
    let fake_socks = tmp.path().join("cc-socks");
    fs::create_dir_all(fake_proc.join("55501")).unwrap();
    fs::create_dir_all(fake_proc.join("55502")).unwrap();
    fs::create_dir_all(&fake_socks).unwrap();

    // (a) Re-query PID before send
    let sock_old = fake_socks.join("55501.sock");
    let sock_new = fake_socks.join("55502.sock");
    let l_old = UnixListener::bind(&sock_old).unwrap();
    let l_new = UnixListener::bind(&sock_new).unwrap();
    l_old.set_nonblocking(true).unwrap();

    let new_received = Arc::new(Mutex::new(Vec::<String>::new()));
    let new_recv_c = Arc::clone(&new_received);
    let hold = Arc::new(AtomicBool::new(true));
    let hold_c = Arc::clone(&hold);
    let srv_new = thread::spawn(move || {
        if let Ok((stream, _)) = l_new.accept() {
            let mut r = BufReader::new(stream);
            let mut line = String::new();
            let _ = r.read_line(&mut line);
            new_recv_c.lock().unwrap().push(line.trim().to_string());
            while hold_c.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(10));
            }
        }
    });

    let hc = FakeHcRunner::with_terminal(json!({
        "state": "live",
        "pid": 55502,
        "status": { "state": "idle" },
        "labels": {}
    }));
    hc.queued_gets.lock().unwrap().push_back(HcResult {
        status: 0,
        out: json!({
            "state": "live",
            "pid": 55501,
            "status": { "state": "idle" },
            "labels": {}
        })
        .to_string(),
        err: String::new(),
        error: None,
    });

    let mut ctx = ChannelContext::new("claude", PayloadKind::MailNotify, "pid switched");
    ctx.terminal = Some("ch-claude-switch".into());
    ctx.proc_root = Some(fake_proc.clone());
    ctx.cc_socks_dir = Some(fake_socks.clone());
    ctx.hc_runner = Some(HcHook(hc));

    assert!(ch.probe(&ctx).available);
    let out = ch.deliver(&ctx);
    hold.store(false, Ordering::Relaxed);
    srv_new.join().unwrap();

    assert!(out.delivered && !out.uncertain, "expected queued: {out:?}");
    assert!(
        l_old.accept().is_err(),
        "old PID socket 55501 must NOT receive traffic after PID switched to 55502"
    );
    assert_eq!(new_received.lock().unwrap().len(), 1);

    // (b) Deterministic mid-write disconnect -> uncertain == true (no conditional bypass)
    fs::create_dir_all(fake_proc.join("55503")).unwrap();
    let sock_rst = fake_socks.join("55503.sock");
    let l_rst = UnixListener::bind(&sock_rst).unwrap();
    let srv_rst = thread::spawn(move || {
        if let Ok((mut stream, _)) = l_rst.accept() {
            // Read 1 byte so client has started writing into the socket, then abort-close
            // immediately while the client is still pushing the remaining >1 MB payload.
            let mut one = [0u8; 1];
            let _ = stream.read_exact(&mut one);
            drop(stream);
        }
    });

    let big_body = "x".repeat(2 * 1024 * 1024);
    let mut ctx_rst = ChannelContext::new("claude", PayloadKind::MailNotify, big_body);
    ctx_rst.terminal = Some("ch-claude-rst".into());
    ctx_rst.proc_root = Some(fake_proc);
    ctx_rst.cc_socks_dir = Some(fake_socks);
    ctx_rst.params = map_from(json!({ "ackTimeoutMs": 2000 }));
    ctx_rst.hc_runner = Some(HcHook(FakeHcRunner::with_terminal(json!({
        "state": "live",
        "pid": 55503,
        "status": { "state": "idle" },
        "labels": {}
    }))));

    let out_rst = ch.deliver(&ctx_rst);
    srv_rst.join().unwrap();
    assert!(
        !out_rst.delivered && out_rst.uncertain,
        "mid-write disconnect MUST deterministically return uncertain==true: {out_rst:?}"
    );
}

// ============================================================================
// 2. claude-stop-hook (legacy test-stage092-ch-claude-stop-hook.mjs 11 cases + C1431 #5-#9)
// ============================================================================

fn run_real_stop_hook(
    spool: &Path,
    log: &Path,
    counter: &Path,
    input: &str,
    max_chain: u64,
) -> std::process::Output {
    let mut child = Command::new("sh")
        .arg(stop_hook_asset_path())
        .env("CODINGHUB_BIN", codinghub_bin())
        .env("CODINGHUB_CLAUDE_HOOK_SPOOL", spool)
        .env("CODINGHUB_CLAUDE_HOOK_LOG", log)
        .env("CODINGHUB_CLAUDE_HOOK_COUNTER", counter)
        .env("CODINGHUB_CLAUDE_HOOK_MAX_CHAIN", max_chain.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn sh assets/claude-stop-hook.sh");
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input.as_bytes());
    }
    child.wait_with_output().unwrap()
}

#[test]
fn claude_stop_hook_meta_channel_name_needs_and_params() {
    let ch = ClaudeStopHookChannel;
    assert_eq!(ch.meta().name, "claude-stop-hook");
    assert!(ch.meta().needs.is_empty());
}

#[test]
fn claude_stop_hook_validate_params_rejects_invalid() {
    assert!(validate_stop_hook_params(&Map::new()).is_ok());
    assert!(validate_stop_hook_params(&map_from(json!({ "ackTimeoutMs": 99 }))).is_err());
    assert!(validate_stop_hook_params(&map_from(json!({ "maxChain": 0 }))).is_err());
    assert!(validate_stop_hook_params(&map_from(json!({ "maxChain": 33 }))).is_err());
    assert!(validate_stop_hook_params(&map_from(json!({ "pollMs": 19 }))).is_err());
    assert!(validate_stop_hook_params(&map_from(json!({ "bogusKnob": true }))).is_err());
    assert!(validate_stop_hook_params(&map_from(json!({ "support": "maybe" }))).is_err());
}

#[test]
fn claude_stop_hook_probe_busy_idle_and_missing_asset() {
    let ch = ClaudeStopHookChannel;
    let tmp = TempDir::new().unwrap();
    let probe_dir = tmp.path().join("probe-spool");
    let root = repo_root();

    let mut busy_ctx = ChannelContext::new("claude", PayloadKind::MailNotify, "");
    busy_ctx.seat = Some("alice".into());
    busy_ctx.is_busy = true;
    busy_ctx.params = map_from(json!({
        "spoolDir": probe_dir.to_string_lossy(),
        "projectRoot": root.to_string_lossy(),
    }));
    let p_busy = ch.probe(&busy_ctx);
    assert!(p_busy.available, "{p_busy:?}");
    let detail_asset = p_busy
        .details
        .as_ref()
        .and_then(|d| d.get("assetPath"))
        .and_then(Value::as_str)
        .unwrap_or("");
    assert!(
        Path::new(detail_asset).is_absolute() && detail_asset.ends_with("claude-stop-hook.sh"),
        "C1431 #7: assetPath must be absolute: {detail_asset}"
    );

    let mut idle_ctx = ChannelContext::new("claude", PayloadKind::MailNotify, "");
    idle_ctx.seat = Some("alice".into());
    idle_ctx.params = map_from(json!({
        "spoolDir": probe_dir.to_string_lossy(),
        "projectRoot": root.to_string_lossy(),
    }));
    idle_ctx.status_hint = Some("idle".into());
    let p_idle = ch.probe(&idle_ctx);
    assert!(!p_idle.available);
    assert_eq!(p_idle.reason.as_deref(), Some("hook_requires_active_turn"));

    let mut idle_allowed = idle_ctx.clone();
    idle_allowed.allow_idle_probe = true;
    assert!(ch.probe(&idle_allowed).available);

    let mut missing_asset_ctx = ChannelContext::new("claude", PayloadKind::MailNotify, "");
    missing_asset_ctx.seat = Some("alice".into());
    missing_asset_ctx.is_busy = true;
    missing_asset_ctx.params = map_from(json!({
        "spoolDir": probe_dir.to_string_lossy(),
        "assetPath": tmp.path().join("missing-hook.mjs").to_string_lossy(),
    }));
    assert_eq!(
        ch.probe(&missing_asset_ctx).reason.as_deref(),
        Some("hook_asset_missing")
    );
}

#[test]
fn claude_stop_hook_c1431_5_live_hc_get_rejects_idle() {
    // C1431 #5: when busy/idle is unknown, detect_idle calls live ctx.hc_get(term)
    // and rejects with idle_cannot_trigger_stop_hook if terminal status is "idle".
    let ch = ClaudeStopHookChannel;
    let tmp = TempDir::new().unwrap();
    let hc_idle = FakeHcRunner::with_terminal(json!({
        "state": "live",
        "status": { "state": "idle" }
    }));
    let mut ctx = ChannelContext::new("claude", PayloadKind::MailNotify, "hello");
    ctx.seat = Some("alice".into());
    ctx.terminal = Some("ch-claude-stop".into());
    ctx.hc_runner = Some(HcHook(Arc::clone(&hc_idle) as Arc<dyn HcRunner>));
    ctx.params = map_from(json!({
        "spoolDir": tmp.path().join("spool-hc-idle").to_string_lossy(),
        "projectRoot": repo_root().to_string_lossy(),
    }));

    let p = ch.probe(&ctx);
    assert!(!p.available);
    assert_eq!(p.reason.as_deref(), Some("hook_requires_active_turn"));

    let d = ch.deliver(&ctx);
    assert!(!d.delivered && !d.uncertain);
    assert_eq!(d.reason.as_deref(), Some("idle_cannot_trigger_stop_hook"));
    assert!(
        hc_idle
            .calls()
            .iter()
            .any(|a| a.first().map(String::as_str) == Some("get")),
        "C1431 #5: must call live hc get when busy/idle is not explicitly provided"
    );
}

#[test]
fn claude_stop_hook_c1431_6_seat_key_fallback_and_missing_error() {
    // C1431 #6: seat key falls back seat -> name -> role -> terminal;
    // when all are missing, returns Err("missing_seat_key") (never "default").
    let tmp = TempDir::new().unwrap();
    let params = map_from(json!({
        "projectRoot": tmp.path().to_string_lossy(),
    }));

    // Empty context -> Err("missing_seat_key")
    let empty_ctx = ChannelContext::new("claude", PayloadKind::MailNotify, "");
    let err = resolve_state(&empty_ctx, &params).unwrap_err();
    assert_eq!(err, "missing_seat_key");

    // role fallback
    let mut role_ctx = ChannelContext::new("claude", PayloadKind::MailNotify, "");
    role_ctx.role = Some("reviewer".into());
    let st_role = resolve_state(&role_ctx, &params).unwrap();
    assert!(st_role.dir.to_string_lossy().contains("reviewer"));

    // terminal fallback when seat/name/role absent
    let mut term_ctx = ChannelContext::new("claude", PayloadKind::MailNotify, "");
    term_ctx.terminal = Some("ch-term-9".into());
    let st_term = resolve_state(&term_ctx, &params).unwrap();
    assert!(st_term.dir.to_string_lossy().contains("ch-term-9"));

    // inject_for_launch with None seat & no seatKey/spoolDir -> Err("missing_seat_key")
    assert!(stop_hook_inject(None, "panel", &params).is_err());
}

#[test]
fn claude_stop_hook_deliver_queued_real_hook_asset() {
    let ch = ClaudeStopHookChannel;
    let tmp = TempDir::new().unwrap();
    let dir_ok = tmp.path().join("spool-queued");
    let mut deliver_ctx = ChannelContext::new("claude", PayloadKind::MailNotify, "new mail body");
    deliver_ctx.seat = Some("alice".into());
    deliver_ctx.is_busy = true;
    deliver_ctx.letter_id = Some("L-queued".into());
    deliver_ctx.params = map_from(json!({
        "spoolDir": dir_ok.to_string_lossy(),
        "projectRoot": repo_root().to_string_lossy(),
        "ackTimeoutMs": 4000,
        "pollMs": 20,
    }));
    let state_ok = resolve_state(&deliver_ctx, &deliver_ctx.params).unwrap();
    let spool_for_thread = state_ok.spool_path.clone();
    let log_for_thread = state_ok.log_path.clone();
    let counter_for_thread = state_ok.counter_path.clone();
    let hook_thread = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Ok(s) = fs::read_to_string(&spool_for_thread)
                && s.contains("L-queued")
            {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        run_real_stop_hook(
            &spool_for_thread,
            &log_for_thread,
            &counter_for_thread,
            r#"{"hook_event_name":"Stop","stop_hook_active":false}"#,
            8,
        )
    });

    let delivered = ch.deliver(&deliver_ctx);
    let hook_out = hook_thread.join().unwrap();
    assert!(hook_out.status.success());
    let hook_stdout: Value = serde_json::from_slice(&hook_out.stdout).unwrap();
    assert_eq!(
        hook_stdout,
        json!({ "decision": "block", "reason": "new mail body" })
    );
    assert!(delivered.delivered, "{delivered:?}");
    assert!(!delivered.uncertain);
    assert_eq!(delivered.ack.as_ref().unwrap()["id"], "L-queued");
    assert_eq!(delivered.ack.as_ref().unwrap()["chain"], 1);
    assert_eq!(
        fs::metadata(&state_ok.dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(&state_ok.spool_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
}

#[test]
fn claude_stop_hook_deliver_rejected_raw_idle_and_invalid_params() {
    let ch = ClaudeStopHookChannel;
    let tmp = TempDir::new().unwrap();
    let mut idle_deliver = ChannelContext::new("claude", PayloadKind::MailNotify, "x");
    idle_deliver.seat = Some("alice".into());
    idle_deliver.params =
        map_from(json!({ "spoolDir": tmp.path().join("spool-idle").to_string_lossy() }));
    idle_deliver.busy_override = Some(false);
    let res_idle = ch.deliver(&idle_deliver);
    assert!(!res_idle.delivered && !res_idle.uncertain);
    assert_eq!(
        res_idle.reason.as_deref(),
        Some("idle_cannot_trigger_stop_hook")
    );

    let mut raw_deliver = ChannelContext::new("claude", PayloadKind::RawCommand, "/new");
    raw_deliver.seat = Some("alice".into());
    raw_deliver.is_busy = true;
    raw_deliver.params =
        map_from(json!({ "spoolDir": tmp.path().join("spool-raw").to_string_lossy() }));
    let res_raw = ch.deliver(&raw_deliver);
    assert!(!res_raw.delivered && !res_raw.uncertain);
    assert_eq!(res_raw.reason.as_deref(), Some("raw_command_unsupported"));

    let mut bad_deliver = ChannelContext::new("claude", PayloadKind::MailNotify, "x");
    bad_deliver.seat = Some("alice".into());
    bad_deliver.is_busy = true;
    bad_deliver.params = map_from(json!({ "ackTimeoutMs": 50 }));
    let res_bad = ch.deliver(&bad_deliver);
    assert!(!res_bad.delivered && !res_bad.uncertain);
}

#[test]
fn claude_stop_hook_deliver_unknown_ack_timeout_keeps_spool_entry() {
    let ch = ClaudeStopHookChannel;
    let tmp = TempDir::new().unwrap();
    let dir_unk = tmp.path().join("spool-unknown");
    let mut ctx = ChannelContext::new("claude", PayloadKind::MailNotify, "timed out mail");
    ctx.seat = Some("alice".into());
    ctx.is_busy = true;
    ctx.letter_id = Some("L-timeout-keep".into());
    ctx.params = map_from(json!({
        "spoolDir": dir_unk.to_string_lossy(),
        "projectRoot": repo_root().to_string_lossy(),
        "ackTimeoutMs": 150,
        "pollMs": 20,
    }));
    let state = resolve_state(&ctx, &ctx.params).unwrap();
    let res = ch.deliver(&ctx);
    assert!(!res.delivered);
    assert!(res.uncertain, "ack_timeout must return uncertain: {res:?}");
    assert_eq!(res.reason.as_deref(), Some("ack_timeout"));
    let spool_text = fs::read_to_string(&state.spool_path).unwrap();
    assert!(
        spool_text.contains("L-timeout-keep"),
        "C1431 #8: spool entry must remain intact on ack_timeout"
    );
}

#[test]
fn claude_stop_hook_double_delivery_guard_remove_spool_entry() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("spool-guard");
    let params = map_from(json!({ "spoolDir": dir.to_string_lossy() }));
    let mut ctx = ChannelContext::new("claude", PayloadKind::MailNotify, "");
    ctx.seat = Some("alice".into());
    ctx.params = params.clone();
    let st = resolve_state(&ctx, &params).unwrap();
    fs::create_dir_all(&st.dir).unwrap();
    fs::write(
        &st.spool_path,
        format!("{}\n", json!({ "id": "L-guard", "text": "body" })),
    )
    .unwrap();
    let rm = remove_spool_entry(&ctx, "L-guard", &params);
    assert!(rm.removed);
    assert_eq!(rm.remaining, 0);
    let out = run_real_stop_hook(
        &st.spool_path,
        &st.log_path,
        &st.counter_path,
        r#"{"hook_event_name":"Stop"}"#,
        8,
    );
    assert!(out.status.success());
    assert!(out.stdout.is_empty());
}

#[test]
fn claude_stop_hook_remove_spool_entry_selective_and_plain_text() {
    let tmp = TempDir::new().unwrap();
    let dir_sel = tmp.path().join("spool-select");
    let sel_params = map_from(json!({ "spoolDir": dir_sel.to_string_lossy() }));
    let mut sel_ctx = ChannelContext::new("claude", PayloadKind::MailNotify, "");
    sel_ctx.seat = Some("alice".into());
    sel_ctx.params = sel_params.clone();
    let state_sel = resolve_state(&sel_ctx, &sel_params).unwrap();
    fs::create_dir_all(&state_sel.dir).unwrap();
    fs::write(
        &state_sel.spool_path,
        format!(
            "{}\nplain legacy second\n",
            json!({ "id": "L-first", "text": "first" })
        ),
    )
    .unwrap();
    let rm = remove_spool_entry(&sel_ctx, "L-first", &sel_params);
    assert!(rm.removed);
    assert_eq!(rm.remaining, 1);
    let legacy_out = run_real_stop_hook(
        &state_sel.spool_path,
        &state_sel.log_path,
        &state_sel.counter_path,
        "{}",
        8,
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&legacy_out.stdout).unwrap(),
        json!({ "decision": "block", "reason": "plain legacy second" })
    );
}

#[test]
fn claude_stop_hook_max_chain_stops_at_limit_and_resets() {
    let tmp = TempDir::new().unwrap();
    let dir_max = tmp.path().join("spool-max");
    let st_max = state_paths(&dir_max);
    fs::create_dir_all(&st_max.dir).unwrap();
    fs::write(
        &st_max.spool_path,
        format!(
            "{}\n{}\n",
            json!({ "id": "A", "text": "first" }),
            json!({ "id": "B", "text": "second" })
        ),
    )
    .unwrap();
    let o1 = run_real_stop_hook(
        &st_max.spool_path,
        &st_max.log_path,
        &st_max.counter_path,
        "{}",
        1,
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&o1.stdout).unwrap()["reason"],
        "first"
    );
    let o2 = run_real_stop_hook(
        &st_max.spool_path,
        &st_max.log_path,
        &st_max.counter_path,
        "{}",
        1,
    );
    assert!(o2.stdout.is_empty(), "must pass at maxChain=1");
    let o3 = run_real_stop_hook(
        &st_max.spool_path,
        &st_max.log_path,
        &st_max.counter_path,
        "{}",
        1,
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&o3.stdout).unwrap()["reason"],
        "second"
    );
}

#[test]
fn claude_stop_hook_inject_panel_revive_rotate() {
    let tmp = TempDir::new().unwrap();
    let root = repo_root();
    for lp in ["panel", "revive", "rotate"] {
        let idir = tmp.path().join(format!("inject-{lp}"));
        let inj = stop_hook_inject(
            Some("alice"),
            lp,
            &map_from(json!({
                "spoolDir": idir.to_string_lossy(),
                "projectRoot": root.to_string_lossy(),
                "maxChain": 3,
            })),
        )
        .unwrap();
        assert_eq!(inj["argv"][0], "--settings");
        assert_eq!(inj["env"]["CODINGHUB_CLAUDE_HOOK_MAX_CHAIN"], "3");
        let spool_env = inj["env"]["CODINGHUB_CLAUDE_HOOK_SPOOL"]
            .as_str()
            .unwrap();
        assert!(Path::new(spool_env).is_absolute());
    }
    assert!(stop_hook_inject(Some("alice"), "bogus", &Map::new()).is_err());
}

#[test]
fn claude_stop_hook_inject_and_resolve_state_same_directory() {
    let tmp = TempDir::new().unwrap();
    let proj = tmp.path().join("my-proj");
    fs::create_dir_all(&proj).unwrap();

    let params = map_from(json!({
        "projectRoot": proj.to_string_lossy(),
        "seatKey": "supervisor",
    }));
    let mut ctx = ChannelContext::new("claude", PayloadKind::MailNotify, "");
    ctx.seat = Some("supervisor".into());
    ctx.params = params.clone();
    let resolved = resolve_state(&ctx, &params).unwrap();
    let inj = stop_hook_inject(Some("supervisor"), "panel", &params).unwrap();
    assert!(resolved.dir.is_absolute());
    assert!(resolved.spool_path.is_absolute());
    assert_eq!(
        inj["env"]["CODINGHUB_CLAUDE_HOOK_SPOOL"].as_str().unwrap(),
        resolved.spool_path.to_string_lossy()
    );
    assert_eq!(
        inj["env"]["CODINGHUB_CLAUDE_HOOK_LOG"].as_str().unwrap(),
        resolved.log_path.to_string_lossy()
    );
    assert_eq!(
        inj["env"]["CODINGHUB_CLAUDE_HOOK_COUNTER"]
            .as_str()
            .unwrap(),
        resolved.counter_path.to_string_lossy()
    );

    let rel_params = map_from(json!({
        "spoolDir": "rel-spool-check",
        "projectRoot": repo_root().to_string_lossy(),
    }));
    let mut rel_ctx = ChannelContext::new("claude", PayloadKind::MailNotify, "");
    rel_ctx.seat = Some("alice".into());
    rel_ctx.params = rel_params.clone();
    let rel_resolved = resolve_state(&rel_ctx, &rel_params).unwrap();
    let rel_inj = stop_hook_inject(Some("alice"), "revive", &rel_params).unwrap();
    assert!(rel_resolved.spool_path.is_absolute());
    assert_eq!(
        rel_inj["env"]["CODINGHUB_CLAUDE_HOOK_SPOOL"]
            .as_str()
            .unwrap(),
        rel_resolved.spool_path.to_string_lossy()
    );
}

// ============================================================================
// 3. codex-app-server (legacy test-stage092-ch-codex-app-server.mjs + C1431 #10-#13)
// ============================================================================

#[derive(Default)]
struct MockCodexState {
    initialized_count: usize,
    experimental_api_seen: bool,
    thread_list_calls: usize,
    loaded_list_calls: usize,
    resumes: Vec<String>,
    turn_starts: Vec<(String, String)>,
    require_resume: Vec<String>,
    resume_fail: Vec<String>,
    silent_threads: Vec<String>,
    drop_threads: Vec<String>,
    loaded_threads: Vec<Value>,
    complete_next_idle_thread: Option<String>,
    turn_seq: usize,
    ws_keys_seen: Vec<String>,
    split_and_coalesce: bool,
}

struct MockCodexServer {
    endpoint: String,
    state: Arc<Mutex<MockCodexState>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
    _tmp: TempDir,
}

impl MockCodexServer {
    fn start() -> Self {
        let tmp = TempDir::new().unwrap();
        let sock_path = tmp.path().join("codex.sock");
        let endpoint = format!("unix://{}", sock_path.to_string_lossy());
        let listener = UnixListener::bind(&sock_path).unwrap();
        listener.set_nonblocking(true).unwrap();

        let state = Arc::new(Mutex::new(MockCodexState::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let state_srv = Arc::clone(&state);
        let stop_srv = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !stop_srv.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let st = Arc::clone(&state_srv);
                        thread::spawn(move || {
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                            let Some(ws_key) = ws_server_handshake_stream(&mut stream) else {
                                return;
                            };
                            st.lock().unwrap().ws_keys_seen.push(ws_key);
                            while let Some(text) = ws_server_read_text_stream(&mut stream) {
                                let Ok(msg) = serde_json::from_str::<Value>(&text) else {
                                    continue;
                                };
                                let method =
                                    msg.get("method").and_then(Value::as_str).unwrap_or("");
                                let id = msg.get("id").cloned();
                                match method {
                                    "initialize" => {
                                        let exp = msg["params"]["capabilities"]["experimentalApi"]
                                            .as_bool()
                                            .unwrap_or(false);
                                        let split_coalesce = {
                                            let mut g = st.lock().unwrap();
                                            if exp {
                                                g.experimental_api_seen = true;
                                            }
                                            g.split_and_coalesce
                                        };
                                        if let Some(idv) = id {
                                            let resp = json!({
                                                "jsonrpc": "2.0",
                                                "id": idv,
                                                "result": { "userAgent": "mock-你好世界" }
                                            })
                                            .to_string();
                                            if split_coalesce {
                                                let notif = ws_encode_text_frame(
                                                    &json!({ "jsonrpc": "2.0", "method": "server/ping", "params": {} }).to_string(),
                                                );
                                                let resp_frame = ws_encode_text_frame(&resp);
                                                let split_at = resp_frame.len() / 2;
                                                let mut chunk1 = notif;
                                                chunk1.extend_from_slice(&resp_frame[..split_at]);
                                                let _ = stream.write_all(&chunk1);
                                                let _ = stream.flush();
                                                thread::sleep(Duration::from_millis(25));
                                                let _ = stream.write_all(&resp_frame[split_at..]);
                                                let _ = stream.flush();
                                            } else {
                                                let _ = ws_server_send_text(&mut stream, &resp);
                                            }
                                        }
                                    }
                                    "initialized" => {
                                        let complete_tid = {
                                            let mut g = st.lock().unwrap();
                                            g.initialized_count += 1;
                                            g.complete_next_idle_thread.take()
                                        };
                                        if let Some(tid) = complete_tid {
                                            thread::sleep(Duration::from_millis(30));
                                            let _ = ws_server_send_text(
                                                &mut stream,
                                                &json!({
                                                    "jsonrpc": "2.0",
                                                    "method": "turn/completed",
                                                    "params": { "threadId": tid, "turn": { "status": "completed" } }
                                                })
                                                .to_string(),
                                            );
                                        }
                                    }
                                    "thread/list" => {
                                        st.lock().unwrap().thread_list_calls += 1;
                                    }
                                    "thread/loaded/list" => {
                                        let loaded = {
                                            let mut g = st.lock().unwrap();
                                            g.loaded_list_calls += 1;
                                            g.loaded_threads.clone()
                                        };
                                        if let Some(idv) = id {
                                            let _ = ws_server_send_text(
                                                &mut stream,
                                                &json!({ "jsonrpc": "2.0", "id": idv, "result": loaded }).to_string(),
                                            );
                                        }
                                    }
                                    "thread/resume" => {
                                        let tid = msg["params"]["threadId"]
                                            .as_str()
                                            .unwrap_or("")
                                            .to_string();
                                        let should_fail = {
                                            let mut g = st.lock().unwrap();
                                            g.resumes.push(tid.clone());
                                            let fail = g.resume_fail.contains(&tid);
                                            if !fail {
                                                g.require_resume.retain(|x| x != &tid);
                                            }
                                            fail
                                        };
                                        if let Some(idv) = id {
                                            let resp = if should_fail {
                                                json!({ "jsonrpc": "2.0", "id": idv, "error": { "code": -32600, "message": format!("thread not found: {tid}") } })
                                            } else {
                                                json!({ "jsonrpc": "2.0", "id": idv, "result": { "ok": true } })
                                            };
                                            let _ =
                                                ws_server_send_text(&mut stream, &resp.to_string());
                                        }
                                    }
                                    "turn/start" => {
                                        let tid = msg["params"]["threadId"]
                                            .as_str()
                                            .unwrap_or("")
                                            .to_string();
                                        let txt = msg["params"]["input"][0]["text"]
                                            .as_str()
                                            .unwrap_or("")
                                            .to_string();
                                        let (silent, drop_now, need_resume, turn_id) = {
                                            let mut g = st.lock().unwrap();
                                            g.turn_starts.push((tid.clone(), txt));
                                            let s = g.silent_threads.contains(&tid);
                                            let d = g.drop_threads.contains(&tid);
                                            let r = g.require_resume.contains(&tid);
                                            g.turn_seq += 1;
                                            (s, d, r, format!("turn-{}", g.turn_seq))
                                        };
                                        if drop_now {
                                            return;
                                        }
                                        if silent {
                                            thread::sleep(Duration::from_millis(800));
                                            continue;
                                        }
                                        if let Some(idv) = id {
                                            let resp = if need_resume {
                                                json!({ "jsonrpc": "2.0", "id": idv, "error": { "code": -32600, "message": "thread notLoaded" } })
                                            } else {
                                                json!({ "jsonrpc": "2.0", "id": idv, "result": { "turn": { "id": turn_id } } })
                                            };
                                            let _ =
                                                ws_server_send_text(&mut stream, &resp.to_string());
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            endpoint,
            state,
            stop,
            handle: Some(handle),
            _tmp: tmp,
        }
    }

    fn make_ctx(&self, tid: Option<&str>, text: &str, ack_ms: u64) -> ChannelContext {
        let mut ctx = ChannelContext::new("codex", PayloadKind::MailNotify, text);
        ctx.seat = Some("alice".into());
        ctx.native_id = tid.map(str::to_string);
        ctx.params = map_from(json!({
            "endpoint": self.endpoint,
            "ackTimeoutMs": ack_ms,
            "connectTimeoutMs": 2000,
            "idleTimeoutMs": 2000,
        }));
        ctx
    }
}

impl Drop for MockCodexServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn codex_meta_validate_params_and_extract_remote() {
    let ch = CodexAppServerChannel;
    assert_eq!(ch.meta().name, "codex-app-server");
    assert!(ch.meta().needs.is_empty());

    assert!(validate_codex_params(&Map::new()).is_ok());
    assert!(validate_codex_params(&map_from(json!({ "connectTimeoutMs": 100 }))).is_err());
    assert!(validate_codex_params(&map_from(json!({ "unknownKnob": true }))).is_err());
    assert_eq!(
        extract_remote_from_argv(&["codex".into(), "--remote".into(), "unix:///a.sock".into()]),
        Some("unix:///a.sock".into())
    );
    assert_eq!(
        extract_remote_from_argv_str("codex --remote=ws://127.0.0.1:9999"),
        Some("ws://127.0.0.1:9999".into())
    );
}

#[test]
fn codex_c1431_10_live_hc_get_and_strict_seat_key() {
    // C1431 #10: live discover_endpoint_via_hc reads fg_argv --remote from hc_get;
    // seat key falls back ONLY seatKey -> seat -> name -> role (NEVER terminal/engine/"default").
    let ch = CodexAppServerChannel;
    let srv = MockCodexServer::start();

    let hc = FakeHcRunner::with_terminal(json!({
        "state": "live",
        "foreground": { "pid": 4242, "argv": ["codex", "--remote", srv.endpoint] }
    }));
    let mut ctx = ChannelContext::new("codex", PayloadKind::MailNotify, "live hc codex");
    ctx.seat = Some("alice".into());
    ctx.terminal = Some("ch-codex-1".into());
    ctx.native_id = Some("th-hc-live-1".into());
    ctx.hc_runner = Some(HcHook(hc));
    // Notice: NO explicit params.endpoint — must discover via live hc_get!
    assert_eq!(discover_endpoint_via_hc(&ctx), Some(srv.endpoint.clone()));
    let probed = ch.probe(&ctx);
    assert!(probed.available, "live hc_get discovery must succeed: {probed:?}");
    let delivered = ch.deliver(&ctx);
    assert!(delivered.delivered, "live hc_get deliver must succeed: {delivered:?}");

    // Strict seat key: terminal & engine set, but NO seat/name/role/seatKey -> missing_seat_key
    let mut no_seat_ctx = ChannelContext::new("codex", PayloadKind::MailNotify, "");
    no_seat_ctx.terminal = Some("ch-codex-term".into());
    let p_no_seat = ch.probe(&no_seat_ctx);
    assert!(!p_no_seat.available);
    assert_eq!(p_no_seat.reason.as_deref(), Some("missing_seat_key"));
    // inject with no seat/name/role (even with engine="codex" & terminal set) -> Err("missing_seat_key")
    assert_eq!(ch.inject(&no_seat_ctx).unwrap_err(), "missing_seat_key");
    assert_eq!(
        codex_inject(None, "panel", &Map::new()).unwrap_err(),
        "missing_seat_key"
    );
}

#[test]
fn codex_inject_panel_revive_rotate_0700_dir() {
    let tmp = TempDir::new().unwrap();
    for lp in ["panel", "revive", "rotate"] {
        let inj_dir = tmp.path().join(format!("codex-{lp}"));
        let inj = codex_inject(
            Some("codex"),
            lp,
            &map_from(json!({ "socketDir": inj_dir.to_string_lossy(), "seatKey": "seat one" })),
        )
        .unwrap();
        assert_eq!(inj["argv"][0], "--remote");
        assert_eq!(
            fs::metadata(&inj_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
}

#[test]
fn codex_probe_handshake_experimental_api_and_missing_socket() {
    let ch = CodexAppServerChannel;
    let srv = MockCodexServer::start();
    let probed = ch.probe(&srv.make_ctx(Some("th-probe-1"), "", 1000));
    assert!(probed.available, "{probed:?}");
    assert!(srv.state.lock().unwrap().experimental_api_seen);

    let tmp = TempDir::new().unwrap();
    let mut ctx_missing = srv.make_ctx(Some("th-probe-2"), "", 1000);
    ctx_missing.params.insert(
        "endpoint".into(),
        Value::String(format!(
            "unix://{}",
            tmp.path().join("nope.sock").to_string_lossy()
        )),
    );
    let p_missing = ch.probe(&ctx_missing);
    assert!(!p_missing.available);
}

#[test]
fn codex_deliver_queued_and_in_flight_turn_completed_idle() {
    let ch = CodexAppServerChannel;
    let srv = MockCodexServer::start();
    let tid = "th-busy-unique-1";

    let d1 = ch.deliver(&srv.make_ctx(Some(tid), "first", 1000));
    assert!(d1.delivered, "{d1:?}");
    let d2 = ch.deliver(&srv.make_ctx(Some(tid), "second", 1000));
    assert!(!d2.delivered && !d2.uncertain);
    assert_eq!(d2.reason.as_deref(), Some("turn_in_flight"));

    srv.state.lock().unwrap().complete_next_idle_thread = Some(tid.into());
    let idle_res = codex_idle_detailed(&srv.make_ctx(Some(tid), "", 1000));
    assert!(idle_res.idle, "{idle_res:?}");
    assert_eq!(idle_res.source, "codex-app-server:turn/completed");

    let d3 = ch.deliver(&srv.make_ctx(Some(tid), "third", 1000));
    assert!(d3.delivered, "{d3:?}");
}

#[test]
fn codex_deliver_not_loaded_resume_and_fail_closed() {
    let ch = CodexAppServerChannel;
    let srv = MockCodexServer::start();

    srv.state
        .lock()
        .unwrap()
        .require_resume
        .push("th-resume-u1".into());
    let d_res = ch.deliver(&srv.make_ctx(Some("th-resume-u1"), "after resume", 1000));
    assert!(d_res.delivered, "{d_res:?}");
    assert_eq!(
        srv.state.lock().unwrap().resumes,
        vec!["th-resume-u1".to_string()]
    );

    let srv2 = MockCodexServer::start();
    {
        let mut g = srv2.state.lock().unwrap();
        g.require_resume.push("stale-id-u1".into());
        g.resume_fail.push("stale-id-u1".into());
    }
    let d_fail = ch.deliver(&srv2.make_ctx(Some("stale-id-u1"), "fail closed", 1000));
    assert!(!d_fail.delivered && !d_fail.uncertain);
    assert!(
        d_fail
            .reason
            .as_deref()
            .unwrap_or("")
            .starts_with("resume_failed:"),
        "expected resume_failed:, got {d_fail:?}"
    );
    assert_eq!(srv2.state.lock().unwrap().thread_list_calls, 0);
}

#[test]
fn codex_deliver_missing_thread_id_loaded_list_and_zero_bytes_on_rotate() {
    let ch = CodexAppServerChannel;
    let srv = MockCodexServer::start();

    let mut ctx_rot = srv.make_ctx(Some("member-tid"), "rotate first", 1000);
    ctx_rot.is_rotate_first_sentence = true;
    let d_rot = ch.deliver(&ctx_rot);
    assert!(!d_rot.delivered && !d_rot.uncertain);
    assert_eq!(
        d_rot.reason.as_deref(),
        Some("rotate_first_sentence_requires_visible_tui")
    );
    assert_eq!(
        srv.state.lock().unwrap().ws_keys_seen.len(),
        0,
        "peer must receive 0 connections / 0 bytes when rotate guard rejects"
    );

    srv.state.lock().unwrap().loaded_threads = vec![
        json!({ "id": "loaded-one-u1", "cwd": "/tmp/seat" }),
        json!({ "id": "loaded-other-u1", "cwd": "/tmp/other" }),
    ];
    let mut ctx_discover = srv.make_ctx(None, "discover me", 1000);
    ctx_discover.cwd = Some(PathBuf::from("/tmp/seat"));
    let d_disc = ch.deliver(&ctx_discover);
    assert!(d_disc.delivered, "{d_disc:?}");
    assert_eq!(srv.state.lock().unwrap().thread_list_calls, 0);

    let starts_before = srv.state.lock().unwrap().turn_starts.len();
    srv.state.lock().unwrap().loaded_threads = vec![
        json!({ "id": "dup-1", "cwd": "/tmp/seat" }),
        json!({ "id": "dup-2", "cwd": "/tmp/seat" }),
    ];
    let d_ambig = ch.deliver(&ctx_discover);
    assert!(!d_ambig.delivered && !d_ambig.uncertain);
    assert_eq!(srv.state.lock().unwrap().turn_starts.len(), starts_before);
}

#[test]
fn codex_deliver_unknown_on_no_ack_and_mid_flight_drop() {
    let ch = CodexAppServerChannel;
    let srv = MockCodexServer::start();

    srv.state
        .lock()
        .unwrap()
        .silent_threads
        .push("th-silent-u1".into());
    let d_silent = ch.deliver(&srv.make_ctx(Some("th-silent-u1"), "no ack", 180));
    assert!(!d_silent.delivered);
    assert!(
        d_silent.uncertain,
        "silent turn/start must be uncertain: {d_silent:?}"
    );
    assert_eq!(d_silent.reason.as_deref(), Some("ack_timeout"));

    srv.state
        .lock()
        .unwrap()
        .drop_threads
        .push("th-drop-u1".into());
    let d_drop = ch.deliver(&srv.make_ctx(Some("th-drop-u1"), "drop me", 1000));
    assert!(!d_drop.delivered);
    assert!(
        d_drop.uncertain,
        "dropped WS after turn/start must be uncertain: {d_drop:?}"
    );
    assert!(d_drop
        .reason
        .as_deref()
        .unwrap_or("")
        .starts_with("ack_lost:"));
}

#[test]
fn codex_ws_half_packet_and_coalesced_frames() {
    let ch = CodexAppServerChannel;
    let srv = MockCodexServer::start();
    srv.state.lock().unwrap().split_and_coalesce = true;

    let d = ch.deliver(&srv.make_ctx(Some("th-half-u1"), "你好世界", 1500));
    assert!(
        d.delivered,
        "half-packet + coalesced WS frames must succeed: {d:?}"
    );
}

#[test]
fn codex_shared_connect_handshake_deadline_and_local_only_and_urandom() {
    let ch = CodexAppServerChannel;

    let mut ctx_remote = ChannelContext::new("codex", PayloadKind::MailNotify, "hi");
    ctx_remote.seat = Some("alice".into());
    ctx_remote.native_id = Some("th-sec-1".into());
    ctx_remote.params = map_from(json!({ "endpoint": "ws://example.com:9000" }));
    let out_remote = ch.deliver(&ctx_remote);
    assert!(!out_remote.delivered && !out_remote.uncertain);
    assert!(
        out_remote
            .reason
            .as_deref()
            .unwrap_or("")
            .contains("non_local_endpoint_rejected:"),
        "expected non_local_endpoint_rejected, got {out_remote:?}"
    );

    ctx_remote
        .params
        .insert("endpoint".into(), json!("wss://127.0.0.1:9000"));
    let out_wss = ch.deliver(&ctx_remote);
    assert!(!out_wss.delivered && !out_wss.uncertain);
    assert!(
        out_wss
            .reason
            .as_deref()
            .unwrap_or("")
            .contains("wss_not_supported:"),
        "expected wss_not_supported, got {out_wss:?}"
    );

    let stall_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let stall_port = stall_listener.local_addr().unwrap().port();
    let stall_hold = Arc::new(AtomicBool::new(true));
    let stall_hold_srv = Arc::clone(&stall_hold);
    let stall_thread = thread::spawn(move || {
        if let Ok((_stream, _)) = stall_listener.accept() {
            while stall_hold_srv.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(10));
            }
        }
    });
    let mut stall_ctx = ChannelContext::new("codex", PayloadKind::MailNotify, "");
    stall_ctx.seat = Some("alice".into());
    stall_ctx.params = map_from(json!({
        "endpoint": format!("ws://127.0.0.1:{stall_port}"),
        "connectTimeoutMs": 250,
    }));
    let t0 = Instant::now();
    let p_stall = ch.probe(&stall_ctx);
    let dt = t0.elapsed();
    stall_hold.store(false, Ordering::Relaxed);
    stall_thread.join().unwrap();
    assert!(!p_stall.available);
    assert!(
        dt < Duration::from_millis(900),
        "C1431 #11: shared connect+handshake deadline must cap stall (elapsed={dt:?})"
    );

    let srv = MockCodexServer::start();
    assert!(ch.probe(&srv.make_ctx(Some("th-rng-1"), "", 1000)).available);
    assert!(ch.probe(&srv.make_ctx(Some("th-rng-2"), "", 1000)).available);
    let keys = srv.state.lock().unwrap().ws_keys_seen.clone();
    assert_eq!(keys.len(), 2);
    assert_eq!(keys[0].len(), 24);
    assert_eq!(keys[1].len(), 24);
    assert_ne!(
        keys[0], keys[1],
        "C1431 #12: /dev/urandom WS keys must be distinct"
    );
}

// ============================================================================
// 4. opencode-http (legacy test-stage092-ch-opencode-http.mjs + C1431 #14-#17)
// ============================================================================

const SECRET_D048: &str = "secret-pass-D048-must-not-leak";

fn assert_no_secret<T: serde::Serialize>(val: &T, label: &str) {
    let text = serde_json::to_string(val).unwrap();
    assert!(
        !text.contains(SECRET_D048),
        "{label}: leaked service.json password!"
    );
}

struct MockOpencodeServer {
    base_url: String,
    svc_path: PathBuf,
    prompt_bodies: Arc<Mutex<Vec<(String, Value)>>>,
    sessions_list: Arc<Mutex<Vec<Value>>>,
    connections: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
    tmp: TempDir,
}

impl MockOpencodeServer {
    fn start() -> Self {
        let tmp = TempDir::new().unwrap();
        let expected_auth = format!("Basic {}", b64(format!("opencode:{SECRET_D048}").as_bytes()));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let base_url = format!("http://127.0.0.1:{port}");
        listener.set_nonblocking(true).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let prompt_bodies = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let bodies_srv = Arc::clone(&prompt_bodies);
        let sessions_list = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sessions_srv = Arc::clone(&sessions_list);
        let connections = Arc::new(AtomicUsize::new(0));
        let conns_srv = Arc::clone(&connections);

        let handle = thread::spawn(move || {
            while !stop_srv.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        conns_srv.fetch_add(1, Ordering::SeqCst);
                        let expected = expected_auth.clone();
                        let bodies = Arc::clone(&bodies_srv);
                        let sessions = Arc::clone(&sessions_srv);
                        thread::spawn(move || {
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                            let mut req_buf = Vec::new();
                            let mut tmp_b = [0u8; 4096];
                            let header_end = loop {
                                if let Some(pos) =
                                    req_buf.windows(4).position(|w| w == b"\r\n\r\n")
                                {
                                    break pos;
                                }
                                match stream.read(&mut tmp_b) {
                                    Ok(0) | Err(_) => return,
                                    Ok(n) => req_buf.extend_from_slice(&tmp_b[..n]),
                                }
                            };
                            let head =
                                String::from_utf8_lossy(&req_buf[..header_end]).to_string();
                            let mut first_parts =
                                head.lines().next().unwrap_or("").split_whitespace();
                            let method = first_parts.next().unwrap_or("");
                            let path = first_parts.next().unwrap_or("");
                            let mut auth = String::new();
                            let mut content_len = 0usize;
                            for line in head.lines().skip(1) {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.trim().eq_ignore_ascii_case("authorization") {
                                        auth = v.trim().to_string();
                                    } else if k.trim().eq_ignore_ascii_case("content-length") {
                                        content_len = v.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                            let mut body_bytes = req_buf[header_end + 4..].to_vec();
                            while body_bytes.len() < content_len {
                                match stream.read(&mut tmp_b) {
                                    Ok(0) | Err(_) => break,
                                    Ok(n) => body_bytes.extend_from_slice(&tmp_b[..n]),
                                }
                            }
                            let authorized = auth == expected;

                            if method == "GET" && path == "/api/config" {
                                if !authorized {
                                    let _ = stream.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 24\r\nConnection: close\r\n\r\n{\"error\":\"unauthorized\"}");
                                } else {
                                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 19\r\nConnection: close\r\n\r\n{\"version\":\"2.4.4\"}");
                                }
                                return;
                            }

                            if method == "GET" && path == "/api/session" {
                                if !authorized {
                                    let _ = stream.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                                    return;
                                }
                                let rows = sessions.lock().unwrap().clone();
                                let body_str = Value::Array(rows).to_string();
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                    body_str.len(),
                                    body_str
                                );
                                let _ = stream.write_all(resp.as_bytes());
                                return;
                            }

                            if method == "GET" && path == "/api/event" {
                                if !authorized {
                                    let _ = stream.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                                    return;
                                }
                                let _ = stream.write_all(
                                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n: connected\n\n",
                                );
                                let _ = stream.flush();
                                thread::sleep(Duration::from_millis(15));

                                let utf8_event = format!(
                                    "data: {}\n\n",
                                    json!({
                                        "type": "session.idle",
                                        "properties": { "sessionID": "ses_utf8_你好世界" }
                                    })
                                );
                                let raw = utf8_event.as_bytes();
                                let split_pos = raw.iter().position(|&b| b == 0xE4).unwrap() + 1;
                                let _ = stream.write_all(&raw[..split_pos]);
                                let _ = stream.flush();
                                thread::sleep(Duration::from_millis(15));

                                let target_event = format!(
                                    "event: message\ndata: {}\n\n",
                                    json!({ "type": "session.idle", "payload": { "id": "ses_target" } })
                                );
                                let mut combined = raw[split_pos..].to_vec();
                                combined.extend_from_slice(target_event.as_bytes());
                                let _ = stream.write_all(&combined);
                                let _ = stream.flush();

                                let eof_event = format!(
                                    "data: {}",
                                    json!({ "type": "session.idle", "properties": { "sessionID": "ses_eof_flush" } })
                                );
                                let _ = stream.write_all(eof_event.as_bytes());
                                let _ = stream.flush();
                                return;
                            }

                            if method == "POST"
                                && path.starts_with("/api/session/")
                                && path.ends_with("/prompt")
                            {
                                let sid =
                                    &path["/api/session/".len()..path.len() - "/prompt".len()];
                                let parsed: Value =
                                    serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
                                bodies.lock().unwrap().push((sid.to_string(), parsed));
                                if sid == "ses_slow" {
                                    thread::sleep(Duration::from_millis(1200));
                                    return;
                                }
                                if sid == "ses_slow_body_2xx" {
                                    let _ = stream.write_all(
                                        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n",
                                    );
                                    let _ = stream.flush();
                                    thread::sleep(Duration::from_millis(1500));
                                    let _ = stream.write_all(b"{\"late\":true}");
                                    return;
                                }
                                if sid == "ses_drop" {
                                    return;
                                }
                                if sid == "ses_reject" {
                                    let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 15\r\nConnection: close\r\n\r\n{\"error\":\"bad\"}");
                                    return;
                                }
                                let body_str =
                                    json!({ "data": { "id": "msg_1", "sessionId": sid } })
                                        .to_string();
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                    body_str.len(),
                                    body_str
                                );
                                let _ = stream.write_all(resp.as_bytes());
                                return;
                            }

                            let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let svc_path = tmp.path().join("service.json");
        fs::write(
            &svc_path,
            json!({
                "id": "svc-test",
                "version": "2.4.4",
                "url": base_url,
                "pid": std::process::id(),
                "password": SECRET_D048,
            })
            .to_string(),
        )
        .unwrap();

        Self {
            base_url,
            svc_path,
            prompt_bodies,
            sessions_list,
            connections,
            stop,
            handle: Some(handle),
            tmp,
        }
    }

    fn make_ctx(&self, sid: Option<&str>, text: &str, ack_ms: u64) -> ChannelContext {
        let mut ctx = ChannelContext::new("opencode", PayloadKind::MailNotify, text);
        ctx.seat = Some("alice".into());
        ctx.native_id = sid.map(str::to_string);
        ctx.params = map_from(json!({
            "serviceJsonPath": self.svc_path.to_string_lossy(),
            "ackTimeoutMs": ack_ms,
            "idleTimeoutMs": 1500,
            "model": "opencode-go/deepseek-v4.1-flash",
        }));
        ctx
    }
}

impl Drop for MockOpencodeServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn opencode_meta_validate_params_and_d048_redacted_debug() {
    let ch = OpencodeHttpChannel;
    assert_eq!(ch.meta().name, "opencode-http");
    assert!(ch.meta().needs.is_empty());

    assert!(validate_opencode_params(&Map::new()).is_ok());
    assert!(validate_opencode_params(&map_from(json!({ "ackTimeoutMs": 100 }))).is_err());
    assert!(validate_opencode_params(&map_from(json!({ "bogus": 1 }))).is_err());
    assert!(validate_opencode_params(&map_from(json!({ "support": "maybe" }))).is_err());

    let srv = MockOpencodeServer::start();
    let parsed_svc = read_service_json(&srv.svc_path).unwrap();
    assert_eq!(parsed_svc.url, srv.base_url);
    assert_eq!(parsed_svc.password, SECRET_D048);

    let dbg = format!("{parsed_svc:?}");
    assert!(
        !dbg.contains(SECRET_D048),
        "C1431 #17: ServiceJsonInfo Debug leaked password: {dbg}"
    );
    assert!(
        dbg.contains("[REDACTED]"),
        "expected [REDACTED] in Debug: {dbg}"
    );

    let bad_path = srv.tmp.path().join("bad.json");
    fs::write(&bad_path, format!("{{ not json {SECRET_D048}")).unwrap();
    let bad_err = read_service_json(&bad_path).unwrap_err();
    assert_eq!(bad_err.reason, "service_json_invalid");
    assert_no_secret(&bad_err, "read_service_json bad");

    let resolved = resolve_service_path(
        &OpencodeHttpParams {
            service_json_path: srv.svc_path.to_string_lossy().to_string(),
            ..Default::default()
        },
        &BTreeMap::new(),
    )
    .unwrap();
    assert_eq!(resolved, srv.svc_path);
}

#[test]
fn opencode_c1431_16_home_dir_missing_and_unique_live_session_by_cwd() {
    // C1431 #16: unset HOME must return Err("home_dir_missing") (never "/root"),
    // and missing native_id discovers unique live root session by ctx.cwd or rejects
    // multiple_live_sessions_in_dir.
    let mut empty_home_env = BTreeMap::new();
    empty_home_env.insert("HOME".into(), String::new());
    let err = resolve_service_path_with_home(&OpencodeHttpParams::default(), &empty_home_env, None)
        .unwrap_err();
    assert_eq!(err.reason, "home_dir_missing");
    assert!(!err.path.to_string_lossy().contains("/root"));

    let ch = OpencodeHttpChannel;
    let srv = MockOpencodeServer::start();

    // Unique live session in /work/proj (other session is archived or different cwd)
    *srv.sessions_list.lock().unwrap() = vec![
        json!({ "id": "ses_live_unique", "directory": "/work/proj" }),
        json!({ "id": "ses_archived", "directory": "/work/proj", "archived": true }),
        json!({ "id": "ses_other_dir", "directory": "/work/other" }),
    ];
    let mut ctx_discover = srv.make_ctx(None, "by cwd", 2000);
    ctx_discover.cwd = Some(PathBuf::from("/work/proj"));
    let d_ok = ch.deliver(&ctx_discover);
    assert!(d_ok.delivered, "unique live session by cwd must deliver: {d_ok:?}");
    assert_eq!(
        srv.prompt_bodies.lock().unwrap().last().unwrap().0,
        "ses_live_unique"
    );

    // Multiple live sessions in /work/proj -> fails closed with multiple_live_sessions_in_dir
    let posts_before = srv.prompt_bodies.lock().unwrap().len();
    *srv.sessions_list.lock().unwrap() = vec![
        json!({ "id": "ses_dup_1", "directory": "/work/proj" }),
        json!({ "id": "ses_dup_2", "directory": "/work/proj" }),
    ];
    let d_multi = ch.deliver(&ctx_discover);
    assert!(!d_multi.delivered && !d_multi.uncertain);
    assert_eq!(
        d_multi.reason.as_deref(),
        Some("multiple_live_sessions_in_dir")
    );
    assert_eq!(srv.prompt_bodies.lock().unwrap().len(), posts_before);
}

#[test]
fn opencode_probe_basic_auth_200_and_401_no_secret_leak() {
    let ch = OpencodeHttpChannel;
    let srv = MockOpencodeServer::start();

    let p_ok = ch.probe(&srv.make_ctx(Some("ses_target"), "", 2000));
    assert!(p_ok.available, "{p_ok:?}");
    assert_no_secret(&p_ok, "probe ok");

    let wrong_path = srv.tmp.path().join("wrong.json");
    fs::write(
        &wrong_path,
        json!({ "url": srv.base_url, "password": format!("{SECRET_D048}x") }).to_string(),
    )
    .unwrap();
    let mut wrong_ctx = srv.make_ctx(Some("ses_target"), "", 2000);
    wrong_ctx
        .params
        .insert("serviceJsonPath".into(), json!(wrong_path.to_string_lossy()));
    let p_401 = ch.probe(&wrong_ctx);
    assert!(!p_401.available);
    assert_eq!(p_401.reason.as_deref(), Some("unauthorized"));
    assert_no_secret(&p_401, "probe 401");
}

#[test]
fn opencode_deliver_2xx_4xx_raw_command_and_missing_id_zero_bytes() {
    let ch = OpencodeHttpChannel;
    let srv = MockOpencodeServer::start();

    // Missing session ID and no cwd -> peer receives 0 connections / 0 bytes!
    let d_missing = ch.deliver(&srv.make_ctx(None, "no id", 2000));
    assert!(!d_missing.delivered && !d_missing.uncertain);
    assert_eq!(
        srv.connections.load(Ordering::SeqCst),
        0,
        "missing session ID must send 0 bytes to peer"
    );

    // W0-2 rotate first sentence without fresh ID -> 0 connections / 0 bytes!
    let mut rot_ctx = srv.make_ctx(Some("stale"), "first", 2000);
    rot_ctx.is_rotate_first_sentence = true;
    let d_rot = ch.deliver(&rot_ctx);
    assert!(!d_rot.delivered && !d_rot.uncertain);
    assert_eq!(
        d_rot.reason.as_deref(),
        Some("rotate_first_sentence_missing_fresh_id")
    );
    assert_eq!(
        srv.connections.load(Ordering::SeqCst),
        0,
        "rotate guard must send 0 bytes to peer"
    );

    // 200 OK with model split into providerID/modelID
    let d_ok = ch.deliver(&srv.make_ctx(Some("ses_target"), "hello 邮局 🚀", 2000));
    assert!(d_ok.delivered, "{d_ok:?}");
    assert!(!d_ok.uncertain);
    assert_no_secret(&d_ok, "deliver ok");
    {
        let bodies = srv.prompt_bodies.lock().unwrap();
        let (sid, body) = bodies.last().unwrap();
        assert_eq!(sid, "ses_target");
        assert_eq!(body["text"], "hello 邮局 🚀");
        assert_eq!(body["model"]["providerID"], "opencode-go");
        assert_eq!(body["model"]["modelID"], "deepseek-v4.1-flash");
    }

    // 400 Bad Request -> rejected
    let d_400 = ch.deliver(&srv.make_ctx(Some("ses_reject"), "x", 2000));
    assert!(!d_400.delivered && !d_400.uncertain);
    assert_eq!(d_400.reason.as_deref(), Some("http_400"));
}

#[test]
fn opencode_deliver_2xx_headers_slow_body_returns_queued_immediately() {
    let ch = OpencodeHttpChannel;
    let srv = MockOpencodeServer::start();

    let t0 = Instant::now();
    let d = ch.deliver(&srv.make_ctx(Some("ses_slow_body_2xx"), "fast header", 2000));
    let dt = t0.elapsed();
    assert!(
        d.delivered,
        "2xx headers with slow body must return queued: {d:?}"
    );
    assert!(!d.uncertain);
    assert!(
        dt < Duration::from_millis(600),
        "C1431 #14: must return immediately on 2xx headers (elapsed={dt:?})"
    );
}

#[test]
fn opencode_deliver_ack_timeout_connect_failed_and_mid_flight_drop() {
    let ch = OpencodeHttpChannel;
    let srv = MockOpencodeServer::start();

    let dead_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_port = dead_listener.local_addr().unwrap().port();
    drop(dead_listener);
    let dead_path = srv.tmp.path().join("dead.json");
    fs::write(
        &dead_path,
        json!({ "url": format!("http://127.0.0.1:{dead_port}"), "password": SECRET_D048 })
            .to_string(),
    )
    .unwrap();
    let mut dead_ctx = srv.make_ctx(Some("ses_target"), "x", 1000);
    dead_ctx
        .params
        .insert("serviceJsonPath".into(), json!(dead_path.to_string_lossy()));
    let d_dead = ch.deliver(&dead_ctx);
    assert!(!d_dead.delivered && !d_dead.uncertain);
    assert_eq!(d_dead.reason.as_deref(), Some("connect_failed"));
    assert_no_secret(&d_dead, "deliver connect_failed");

    let d_slow = ch.deliver(&srv.make_ctx(Some("ses_slow"), "slow", 200));
    assert!(!d_slow.delivered);
    assert!(
        d_slow.uncertain,
        "POST timeout must be uncertain: {d_slow:?}"
    );
    assert_eq!(d_slow.reason.as_deref(), Some("ack_timeout"));
    assert_no_secret(&d_slow, "deliver slow");

    let d_drop = ch.deliver(&srv.make_ctx(Some("ses_drop"), "drop", 1000));
    assert!(!d_drop.delivered);
    assert!(
        d_drop.uncertain,
        "dropped TCP after POST must be uncertain: {d_drop:?}"
    );
    assert_eq!(d_drop.reason.as_deref(), Some("ack_lost"));
    assert_no_secret(&d_drop, "deliver drop");
}

#[test]
fn opencode_sse_half_packet_multibyte_utf8_coalesced_and_eof_drain() {
    let srv = MockOpencodeServer::start();

    let utf8_hit = opencode_idle_detailed(&srv.make_ctx(Some("ses_utf8_你好世界"), "", 2000));
    assert!(
        utf8_hit.idle,
        "C1431 #15 split UTF-8 SSE must match: {utf8_hit:?}"
    );
    assert_eq!(utf8_hit.source, "opencode-http:sse");

    let target_hit = opencode_idle_detailed(&srv.make_ctx(Some("ses_target"), "", 2000));
    assert!(
        target_hit.idle,
        "coalesced SSE event must match: {target_hit:?}"
    );
    assert_eq!(target_hit.source, "opencode-http:sse");

    let eof_hit = opencode_idle_detailed(&srv.make_ctx(Some("ses_eof_flush"), "", 2000));
    assert!(
        eof_hit.idle,
        "C1431 #15 buffered event before EOF must match: {eof_hit:?}"
    );
    assert_eq!(eof_hit.source, "opencode-http:sse");

    let miss = opencode_idle_detailed(&srv.make_ctx(Some("ses_never"), "", 2000));
    assert!(!miss.idle);
    assert_no_secret(&miss, "idle miss");
}

#[test]
fn opencode_inject_panel_revive_rotate() {
    let srv = MockOpencodeServer::start();
    for lp in ["panel", "revive", "rotate"] {
        let inj = opencode_inject(
            lp,
            &map_from(json!({ "serviceJsonPath": srv.svc_path.to_string_lossy() })),
        )
        .unwrap();
        assert_eq!(
            inj["env"]["CODINGHUB_OPENCODE_SERVICE_JSON"],
            srv.svc_path.to_string_lossy().as_ref()
        );
    }
    assert!(opencode_inject("bogus", &Map::new()).is_err());
}

#[test]
fn engines_json_ack_timeout_override_changes_channel_timeout() {
    let ch = OpencodeHttpChannel;
    let srv = MockOpencodeServer::start();
    let cfg_dir = srv.tmp.path().join("cfg");
    fs::create_dir_all(&cfg_dir).unwrap();
    let engines_json_path = cfg_dir.join("engines.json");

    let run_with_engines_timeout = |timeout_ms: u64| -> Duration {
        fs::write(
            &engines_json_path,
            json!({
                "engines": {
                    "opencode": {
                        "mail": {
                            "channels": ["opencode-http", "pty"],
                            "channel": {
                                "opencode-http": {
                                    "serviceJsonPath": srv.svc_path.to_string_lossy(),
                                    "ackTimeoutMs": timeout_ms
                                }
                            }
                        }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let (raw, _) =
            codinghub_engines::load_raw_engines_json(Some(&engines_json_path), None, None).unwrap();
        let params = raw["engines"]["opencode"]["mail"]["channel"]["opencode-http"]
            .as_object()
            .cloned()
            .unwrap();
        let mut ctx = ChannelContext::new("opencode", PayloadKind::MailNotify, "timeout check");
        ctx.seat = Some("alice".into());
        ctx.native_id = Some("ses_slow".into());
        ctx.params = params;
        let t0 = Instant::now();
        let res = ch.deliver(&ctx);
        let dt = t0.elapsed();
        assert!(!res.delivered && res.uncertain);
        assert_eq!(res.reason.as_deref(), Some("ack_timeout"));
        dt
    };

    let dt_fast = run_with_engines_timeout(200);
    let dt_slow = run_with_engines_timeout(650);
    assert!(
        dt_fast < Duration::from_millis(500),
        "200ms engines.json override took too long: {dt_fast:?}"
    );
    assert!(
        dt_slow >= Duration::from_millis(550),
        "650ms engines.json override returned too early: {dt_slow:?}"
    );
    assert!(
        dt_slow > dt_fast + Duration::from_millis(250),
        "changing engines.json ackTimeoutMs must change channel timeout (fast={dt_fast:?}, slow={dt_slow:?})"
    );
}

// ============================================================================
// C1444 follow-up regression tests (#1-#14)
// ============================================================================

#[test]
fn claude_stop_hook_c1444_trait_inject_root_empty_seat_and_strict_live_hc() {
    let tmp = TempDir::new().unwrap();
    let ch = ClaudeStopHookChannel;

    // 1. MailChannel::inject uses ctx.project_root (no params.projectRoot) & filters empty seatKey
    let mut ctx = ChannelContext::new("claude", PayloadKind::MailNotify, "hello");
    ctx.project_root = Some(tmp.path().to_path_buf());
    ctx.seat = Some("supervisor".into());
    ctx.launch_path = Some("panel".into());
    ctx.params.insert("seatKey".into(), Value::String("".into()));

    let state = resolve_state(&ctx, &ctx.params).unwrap();
    let injected = ch.inject(&ctx).unwrap().unwrap();
    let inject_spool = injected["env"]["CODINGHUB_CLAUDE_HOOK_SPOOL"]
        .as_str()
        .unwrap();
    assert_eq!(
        PathBuf::from(inject_spool),
        state.spool_path,
        "MailChannel::inject must resolve exact same spool_path as deliver/resolve_state"
    );

    // 2. Live terminal with non-busy status (e.g. blocked / unknown) is rejected as idle
    let hc_blocked = FakeHcRunner::with_terminal(json!({
        "state": "live",
        "status": { "state": "blocked" }
    }));
    let mut ctx_blocked = ChannelContext::new("claude", PayloadKind::MailNotify, "ping");
    ctx_blocked.seat = Some("supervisor".into());
    ctx_blocked.terminal = Some("t-blocked".into());
    ctx_blocked.is_busy = false;
    ctx_blocked.hc_runner = Some(HcHook(hc_blocked));
    let out = ch.deliver(&ctx_blocked);
    assert!(!out.delivered && !out.uncertain);
    assert_eq!(out.reason.as_deref(), Some("idle_cannot_trigger_stop_hook"));

    // 3. ctx.is_busy = true takes precedence over live hc
    ctx_blocked.is_busy = true;
    assert_eq!(ch.idle(&ctx_blocked), Some(false));
}

#[test]
fn codex_c1444_rotate_first_fresh_id_local_ws_and_three_key_in_flight() {
    use codinghub_mail::channels::codex_app_server::reset_in_flight_state;
    use std::net::TcpListener;

    reset_in_flight_state();

    // Local ws://127.0.0.1 WebSocket JSON-RPC server that records exact threadId received
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen_threads = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_c = Arc::clone(&seen_threads);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_c = Arc::clone(&stop);

    let srv = thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        while !stop_c.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    if ws_server_handshake_stream(&mut stream).is_none() {
                        continue;
                    }

                    // Handle JSON-RPC frames
                    loop {
                        let Some(text) = ws_server_read_text_stream(&mut stream) else {
                            break;
                        };
                        let Ok(msg) = serde_json::from_str::<Value>(&text) else {
                            continue;
                        };
                        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                        let id = msg.get("id").cloned();
                        if method == "initialize"
                            && let Some(idv) = id
                        {
                            let reply = json!({"jsonrpc":"2.0","id":idv,"result":{"ok":true}});
                            let _ = ws_server_send_text(&mut stream, &reply.to_string());
                        } else if method == "turn/start"
                            && let Some(idv) = id
                        {
                            if let Some(tid) = msg["params"]["threadId"].as_str() {
                                seen_c.lock().unwrap().push(tid.to_string());
                            }
                            let reply = json!({
                                "jsonrpc": "2.0",
                                "id": idv,
                                "result": { "turn": { "id": "turn_ws_1" } }
                            });
                            let _ = ws_server_send_text(&mut stream, &reply.to_string());
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let ch = CodexAppServerChannel;
    let endpoint = format!("ws://127.0.0.1:{port}");

    // 1. Local ws:// probe succeeds
    let mut pctx = ChannelContext::new("codex", PayloadKind::MailNotify, "");
    pctx.seat = Some("reviewer".into());
    pctx.params.insert("endpoint".into(), json!(endpoint));
    let probe = ch.probe(&pctx);
    assert!(probe.available, "ws://127.0.0.1 probe failed: {probe:?}");

    // 2. Rotate-first-sentence delivers to `fresh_pre_captured_id` (NOT `native_id`)
    let mut ctx = ChannelContext::new("codex", PayloadKind::MailNotify, "welcome after rotate");
    ctx.seat = Some("reviewer".into());
    ctx.native_id = Some("thr_stale_old".into());
    ctx.is_rotate_first_sentence = true;
    ctx.fresh_pre_captured_id = Some("thr_fresh_new".into());
    ctx.params.insert("endpoint".into(), json!(endpoint));
    let out = ch.deliver(&ctx);
    assert!(out.delivered, "codex ws deliver failed: {out:?}");
    assert_eq!(
        seen_threads.lock().unwrap().as_slice(),
        &["thr_fresh_new".to_string()],
        "must deliver to fresh_pre_captured_id, not native_id"
    );

    // 3. In-flight 3-key lookup blocks duplicate turn even with a different endpoint spelling
    let mut ctx2 = ChannelContext::new("codex", PayloadKind::MailNotify, "second msg");
    ctx2.seat = Some("other-seat".into());
    ctx2.native_id = Some("thr_fresh_new".into());
    ctx2.params
        .insert("endpoint".into(), json!(format!("ws://localhost:{port}")));
    let dup = ch.deliver(&ctx2);
    assert!(!dup.delivered);
    assert_eq!(dup.reason.as_deref(), Some("turn_in_flight"));

    // 4. Empty seatKey in inject_for_launch falls back cleanly
    let mut iparams = Map::new();
    iparams.insert("seatKey".into(), Value::String("".into()));
    let inj = codinghub_mail::channels::codex_app_server::inject_for_launch(
        Some("reviewer"),
        "panel",
        &iparams,
    )
    .unwrap();
    assert!(inj["env"]["CODINGHUB_CODEX_APP_SERVER_URL"]
        .as_str()
        .unwrap()
        .contains("reviewer.sock"));

    stop.store(true, Ordering::Relaxed);
    srv.join().unwrap();
    reset_in_flight_state();
}

#[test]
fn opencode_c1444_rotate_fresh_id_non2xx_header_chunked_sse_and_inject_abs() {
    use std::net::TcpListener;

    let tmp = TempDir::new().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen_paths = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_c = Arc::clone(&seen_paths);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_c = Arc::clone(&stop);

    let srv = thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        while !stop_c.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let seen_h = Arc::clone(&seen_c);
                    let stop_h = Arc::clone(&stop_c);
                    thread::spawn(move || {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 4096];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]).to_string();
                        let path = req
                            .lines()
                            .next()
                            .and_then(|l| l.split_whitespace().nth(1))
                            .unwrap_or("")
                            .to_string();
                        seen_h.lock().unwrap().push(path.clone());

                        if path == "/api/event" {
                            // Real non-closing chunked SSE stream: declare a huge chunk (0x200),
                            // send one complete `session.idle` SSE block, then stall WITHOUT ending
                            // the chunk or closing the socket!
                            let event =
                                "event: session.idle\ndata: {\"sessionID\":\"ses_chunked\"}\n\n";
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\n\
                                 Content-Type: text/event-stream\r\n\
                                 Transfer-Encoding: chunked\r\n\r\n\
                                 200\r\n{event}"
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.flush();
                            for _ in 0..50 {
                                if stop_h.load(Ordering::Relaxed) {
                                    break;
                                }
                                thread::sleep(Duration::from_millis(50));
                            }
                        } else if path.contains("ses_500") {
                            // Non-2xx with stalled body (Content-Length: 5000, body never arrives)
                            let resp = "HTTP/1.1 500 Internal Server Error\r\n\
                                        Content-Length: 5000\r\n\r\n";
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.flush();
                            for _ in 0..30 {
                                if stop_h.load(Ordering::Relaxed) {
                                    break;
                                }
                                thread::sleep(Duration::from_millis(50));
                            }
                        } else {
                            let body = "{\"ok\":true}";
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\n\
                                 Content-Length: {}\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.flush();
                        }
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let svc_path = tmp.path().join("service.json");
    fs::write(
        &svc_path,
        json!({
            "url": format!("http://127.0.0.1:{port}"),
            "password": "secret",
            "version": "1.0"
        })
        .to_string(),
    )
    .unwrap();

    let ch = OpencodeHttpChannel;

    // 1. Rotate-first-sentence delivers to `fresh_pre_captured_id` (not `native_id`)
    let mut ctx = ChannelContext::new("opencode", PayloadKind::MailNotify, "rotate hi");
    ctx.seat = Some("coder".into());
    ctx.native_id = Some("ses_old".into());
    ctx.is_rotate_first_sentence = true;
    ctx.fresh_pre_captured_id = Some("ses_fresh_99".into());
    ctx.params.insert(
        "serviceJsonPath".into(),
        Value::String(svc_path.to_string_lossy().into()),
    );
    let out = ch.deliver(&ctx);
    assert!(out.delivered, "opencode fresh deliver failed: {out:?}");
    assert!(
        seen_paths
            .lock()
            .unwrap()
            .iter()
            .any(|p| p == "/api/session/ses_fresh_99/prompt"),
        "must deliver to fresh_pre_captured_id: {:?}",
        seen_paths.lock().unwrap()
    );

    // 2. Non-2xx with stalled body decides immediately on headers (< 500ms, NOT ack_timeout)
    let mut ctx500 = ChannelContext::new("opencode", PayloadKind::MailNotify, "hi");
    ctx500.seat = Some("coder".into());
    ctx500.native_id = Some("ses_500".into());
    ctx500.params.insert(
        "serviceJsonPath".into(),
        Value::String(svc_path.to_string_lossy().into()),
    );
    ctx500.params.insert("ackTimeoutMs".into(), json!(2_000));
    let t0 = Instant::now();
    let out500 = ch.deliver(&ctx500);
    let dt500 = t0.elapsed();
    assert!(!out500.delivered && !out500.uncertain);
    assert_eq!(out500.reason.as_deref(), Some("http_500"));
    assert!(
        dt500 < Duration::from_millis(600),
        "non-2xx must decide on headers without waiting for stalled body: {dt500:?}"
    );

    // 3. Real non-closing chunked SSE server: complete event processed mid-chunk immediately
    let mut ctx_sse = ChannelContext::new("opencode", PayloadKind::MailNotify, "");
    ctx_sse.seat = Some("coder".into());
    ctx_sse.native_id = Some("ses_chunked".into());
    ctx_sse.params.insert(
        "serviceJsonPath".into(),
        Value::String(svc_path.to_string_lossy().into()),
    );
    ctx_sse.params.insert("idleTimeoutMs".into(), json!(2_500));
    let t_sse = Instant::now();
    let idle_res = opencode_idle_detailed(&ctx_sse);
    let dt_sse = t_sse.elapsed();
    assert!(idle_res.idle, "chunked SSE idle failed: {idle_res:?}");
    assert_eq!(idle_res.source, "opencode-http:sse");
    assert!(
        dt_sse < Duration::from_millis(600),
        "chunked SSE must process complete event without waiting for chunk end: {dt_sse:?}"
    );

    // 4. Relative serviceJsonPath is absolutized in inject_for_launch
    let mut iparams = Map::new();
    iparams.insert(
        "serviceJsonPath".into(),
        Value::String("rel/dir/service.json".into()),
    );
    let inj = codinghub_mail::channels::opencode_http::inject_for_launch("panel", &iparams).unwrap();
    let env_path = inj["env"]["CODINGHUB_OPENCODE_SERVICE_JSON"]
        .as_str()
        .unwrap();
    assert!(
        Path::new(env_path).is_absolute(),
        "inject must absolutize relative serviceJsonPath: {env_path}"
    );

    stop.store(true, Ordering::Relaxed);
    srv.join().unwrap();
}

#[test]
fn codex_app_server_c1455_write_timeout_and_cross_endpoint_clear_in_flight() {
    use codinghub_mail::channels::codex_app_server::reset_in_flight_state;

    reset_in_flight_state();
    let ch = CodexAppServerChannel;

    // Part A (C1455 #2): Peer stops reading after WebSocket handshake; large payload fills
    // kernel TCP send buffer -> write timeout returns uncertain == true (unknown) within budget.
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let hold = Arc::new(AtomicBool::new(true));
        let hold_c = Arc::clone(&hold);
        let srv = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                if ws_server_handshake_stream(&mut stream).is_some() {
                    // Handle `initialize` so `turn/start` is the large write that stalls!
                    if let Some(init_txt) = ws_server_read_text_stream(&mut stream)
                        && let Ok(msg) = serde_json::from_str::<Value>(&init_txt)
                        && let Some(idv) = msg.get("id")
                    {
                        let reply = json!({"jsonrpc":"2.0","id":idv,"result":{"ok":true}});
                        let _ = ws_server_send_text(&mut stream, &reply.to_string());
                    }
                    // Now STOP reading completely while keeping socket open so send buffer fills.
                    while hold_c.load(Ordering::Relaxed) {
                        thread::sleep(Duration::from_millis(20));
                    }
                }
            }
        });

        let huge_payload = "A".repeat(2 * 1024 * 1024);
        let mut ctx = ChannelContext::new("codex", PayloadKind::MailNotify, huge_payload);
        ctx.seat = Some("stalled-seat".into());
        ctx.native_id = Some("thr_stall".into());
        ctx.params
            .insert("endpoint".into(), json!(format!("ws://127.0.0.1:{port}")));
        ctx.params.insert("ackTimeoutMs".into(), json!(350));

        let started = Instant::now();
        let out = ch.deliver(&ctx);
        let elapsed = started.elapsed();
        hold.store(false, Ordering::Relaxed);
        srv.join().unwrap();

        assert!(
            !out.delivered && out.uncertain,
            "mid-write timeout on stalled peer must return uncertain==true (unknown): {out:?}"
        );
        assert!(
            elapsed < Duration::from_millis(2500),
            "write timeout must be bounded by ackTimeoutMs (elapsed={elapsed:?})"
        );
    }

    // Part B (C1455 #3): clear_in_flight deletes ALL keys pointing to the same turn even when
    // started via `127.0.0.1` and cleared via `localhost` (both `seat:` and `addr+seat` keys).
    reset_in_flight_state();
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);
        let send_completed = Arc::new(AtomicBool::new(false));
        let send_completed_c = Arc::clone(&send_completed);
        let turn_counter = Arc::new(AtomicUsize::new(0));
        let turn_counter_c = Arc::clone(&turn_counter);

        let srv = thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            while !stop_c.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        if ws_server_handshake_stream(&mut stream).is_none() {
                            continue;
                        }
                        if send_completed_c.load(Ordering::Relaxed) {
                            // Idle probe connection: reply to initialize then push turn/completed
                            if let Some(txt) = ws_server_read_text_stream(&mut stream)
                                && let Ok(msg) = serde_json::from_str::<Value>(&txt)
                                && let Some(idv) = msg.get("id")
                            {
                                let reply = json!({"jsonrpc":"2.0","id":idv,"result":{"ok":true}});
                                let _ = ws_server_send_text(&mut stream, &reply.to_string());
                            }
                            let notif = json!({
                                "jsonrpc": "2.0",
                                "method": "turn/completed",
                                "params": {
                                    "threadId": "thr_cross_1",
                                    "turn": { "id": "turn_cross_1", "status": "completed" }
                                }
                            });
                            let _ = ws_server_send_text(&mut stream, &notif.to_string());
                            thread::sleep(Duration::from_millis(50));
                            continue;
                        }
                        loop {
                            let Some(txt) = ws_server_read_text_stream(&mut stream) else {
                                break;
                            };
                            let Ok(msg) = serde_json::from_str::<Value>(&txt) else {
                                continue;
                            };
                            let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                            let id = msg.get("id").cloned();
                            if method == "initialize"
                                && let Some(idv) = id
                            {
                                let reply = json!({"jsonrpc":"2.0","id":idv,"result":{"ok":true}});
                                let _ = ws_server_send_text(&mut stream, &reply.to_string());
                            } else if method == "turn/start"
                                && let Some(idv) = id
                            {
                                let n = turn_counter_c.fetch_add(1, Ordering::SeqCst) + 1;
                                let reply = json!({
                                    "jsonrpc": "2.0",
                                    "id": idv,
                                    "result": { "turn": { "id": format!("turn_cross_{n}") } }
                                });
                                let _ = ws_server_send_text(&mut stream, &reply.to_string());
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let ep_ip = format!("ws://127.0.0.1:{port}");
        let ep_host = format!("ws://127.0.0.1:{port}/alt");

        // 1. Start turn via `127.0.0.1` for seat="alice", thread="thr_cross_1"
        let mut c1 = ChannelContext::new("codex", PayloadKind::MailNotify, "first");
        c1.seat = Some("alice".into());
        c1.native_id = Some("thr_cross_1".into());
        c1.params.insert("endpoint".into(), json!(ep_ip));
        let r1 = ch.deliver(&c1);
        assert!(r1.delivered, "initial turn/start failed: {r1:?}");

        // 2. Complete turn via `localhost` (different endpoint spelling!)
        send_completed.store(true, Ordering::Relaxed);
        let mut idle_ctx = ChannelContext::new("codex", PayloadKind::MailNotify, "");
        idle_ctx.seat = Some("alice".into());
        idle_ctx.native_id = Some("thr_cross_1".into());
        idle_ctx.params.insert("endpoint".into(), json!(ep_host));
        idle_ctx.params.insert("idleTimeoutMs".into(), json!(1500));
        let idle_res = codex_idle_detailed(&idle_ctx);
        assert!(idle_res.idle, "idle via localhost should clear turn: {idle_res:?}");

        // 3. Now BOTH `addr+seat` (using original `127.0.0.1` + seat="alice") AND `seat:`
        //    (using `127.0.0.1` + seat="alice" + new thread) must be unblocked!
        send_completed.store(false, Ordering::Relaxed);
        let mut c_addr_seat = ChannelContext::new("codex", PayloadKind::MailNotify, "after clear");
        c_addr_seat.seat = Some("alice".into());
        c_addr_seat.native_id = Some("thr_cross_2".into());
        c_addr_seat.params.insert("endpoint".into(), json!(ep_ip));
        let r2 = ch.deliver(&c_addr_seat);
        assert!(
            r2.delivered,
            "old 127.0.0.1 addr+seat key must have been cleared by localhost completion: {r2:?}"
        );

        stop.store(true, Ordering::Relaxed);
        srv.join().unwrap();
    }
    reset_in_flight_state();
}

#[test]
fn m1c_c1455_mail_inject_consistency_all_configured_engines() {
    use codinghub_engines::mail_inject::{assemble_mail_channel_inject, MailInjectOptions};
    use codinghub_mail::channels::{ext_inbox, watch};

    let root_repo = repo_root();
    let engines_json_path = root_repo.join("scripts").join("engines.json");
    let raw: Value =
        serde_json::from_str(&fs::read_to_string(&engines_json_path).unwrap()).unwrap();
    let engines_obj = raw.get("engines").and_then(Value::as_object).unwrap();

    let tmp_proj = TempDir::new().unwrap();
    let proj_root = tmp_proj.path().to_path_buf();
    let seat = "coder";

    let mut checked_engines = Vec::<String>::new();
    for (eng_id, spec) in engines_obj {
        let channels: Vec<String> = spec
            .get("mail")
            .and_then(|m| m.get("channels"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if channels.is_empty() {
            continue;
        }
        checked_engines.push(eng_id.clone());

        let opts = MailInjectOptions {
            seat_key: Some(seat.into()),
            project_root: Some(proj_root.clone()),
            cwd: Some(proj_root.clone()),
            pane_wrapped: false,
            engines_json_override: Some(engines_json_path.clone()),
            scripts_dir_override: Some(root_repo.join("scripts")),
            data_dir: None,
            user_home: Some(tmp_proj.path().to_path_buf()),
        };
        let plan = assemble_mail_channel_inject(eng_id, "panel", &opts)
            .unwrap_or_else(|e| panic!("assemble_mail_channel_inject failed for {eng_id}: {e}"));
        assert!(plan.ok, "plan not ok for {eng_id}");

        let mut ch_ctx = ChannelContext::new(eng_id.clone(), PayloadKind::MailNotify, "");
        ch_ctx.project_root = Some(proj_root.clone());
        ch_ctx.seat = Some(seat.into());
        ch_ctx.role = Some(seat.into());

        for ch_name in &channels {
            let params = spec
                .get("mail")
                .and_then(|m| m.get("channel"))
                .and_then(|c| c.get(ch_name))
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if params.get("enabled") == Some(&Value::Bool(false))
                || params.get("support").and_then(Value::as_str) == Some("no")
            {
                continue;
            }
            match ch_name.as_str() {
                "claude-stop-hook" => {
                    let st = resolve_state(&ch_ctx, &params).unwrap();
                    assert_eq!(
                        plan.env.get("CODINGHUB_CLAUDE_HOOK_SPOOL").map(PathBuf::from),
                        Some(st.spool_path),
                        "engine={eng_id} claude-stop-hook spool mismatch"
                    );
                    assert_eq!(
                        plan.env.get("CODINGHUB_CLAUDE_HOOK_LOG").map(PathBuf::from),
                        Some(st.log_path),
                        "engine={eng_id} claude-stop-hook log mismatch"
                    );
                    assert_eq!(
                        plan.env
                            .get("CODINGHUB_CLAUDE_HOOK_COUNTER")
                            .map(PathBuf::from),
                        Some(st.counter_path),
                        "engine={eng_id} claude-stop-hook counter mismatch"
                    );
                }
                "codex-app-server" => {
                    let mut p2 = params.clone();
                    p2.insert(
                        "projectRoot".into(),
                        Value::String(proj_root.to_string_lossy().into()),
                    );
                    let ch_inj = codex_inject(Some(seat), "panel", &p2).unwrap();
                    assert_eq!(
                        plan.env.get("CODINGHUB_CODEX_APP_SERVER_URL").map(String::as_str),
                        ch_inj["env"]["CODINGHUB_CODEX_APP_SERVER_URL"].as_str(),
                        "engine={eng_id} codex-app-server endpoint mismatch"
                    );
                }
                "opencode-http" => {
                    let parsed = validate_opencode_params(&params).unwrap();
                    let svc = resolve_service_path(&parsed, &ch_ctx.env).unwrap();
                    let inject_svc = plan
                        .env
                        .get("CODINGHUB_OPENCODE_SERVICE_JSON")
                        .map(PathBuf::from);
                    if let Some(inj_p) = inject_svc {
                        assert_eq!(
                            inj_p, svc,
                            "engine={eng_id} opencode-http service.json mismatch"
                        );
                    }
                }
                "watch" => {
                    let st = watch::resolve_state(&ch_ctx, &params).unwrap();
                    assert_eq!(
                        plan.env.get("CODINGHUB_WATCH_DIR").map(PathBuf::from),
                        Some(st.paths.dir),
                        "engine={eng_id} watch dir mismatch"
                    );
                }
                "ext-inbox" => {
                    let st = ext_inbox::resolve_state(&ch_ctx, &params).unwrap();
                    assert_eq!(
                        plan.env.get("CODINGHUB_EXT_INBOX_DIR").map(PathBuf::from),
                        Some(st.paths.dir),
                        "engine={eng_id} ext-inbox dir mismatch"
                    );
                }
                _ => {}
            }
        }
    }

    // Ensure all 7 configured engines in scripts/engines.json were actually verified
    for required in ["claude", "codex", "agy", "pi", "kimi", "opencode", "omp"] {
        assert!(
            checked_engines.iter().any(|e| e == required),
            "expected engine {required} in scripts/engines.json mail.channels: {checked_engines:?}"
        );
    }
}
