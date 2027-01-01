//! Codex launch helpers: `codex-fa-flags` and `codex-pre-resume`.

use crate::util;
use serde_json::{Value, json};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

pub fn run_codex_fa_flags(args: &[String]) -> i32 {
    let Some(path) = args.first().map(String::as_str).filter(|s| !s.is_empty()) else {
        return 0;
    };
    let Ok(raw) = fs::read_to_string(path) else { return 0 };
    let Ok(doc) = serde_json::from_str::<Value>(&raw) else { return 0 };
    if let Some(arr) = doc.pointer("/engines/codex/fullAccessFlags").and_then(Value::as_array) {
        let mut out = std::io::stdout().lock();
        for item in arr {
            if let Some(t) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                let _ = writeln!(out, "{t}");
            }
        }
    }
    0
}

fn b64_encode(input: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for ch in input.chunks(3) {
        let b0 = ch[0] as u32;
        let b1 = *ch.get(1).unwrap_or(&0) as u32;
        let b2 = *ch.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if ch.len() > 1 { T[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if ch.len() > 2 { T[(n & 63) as usize] as char } else { '=' });
    }
    out
}

fn send_ws_text(stream: &mut UnixStream, payload: &Value) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(payload)?;
    let mut mask = [0u8; 4];
    util::random_bytes(&mut mask);
    let mut frame = Vec::with_capacity(bytes.len() + 14);
    frame.push(0x81);
    if bytes.len() < 126 {
        frame.push(0x80 | bytes.len() as u8);
    } else if bytes.len() <= u16::MAX as usize {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
    } else {
        frame.push(0x80 | 127);
        frame.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
    }
    frame.extend_from_slice(&mask);
    for (i, b) in bytes.iter().enumerate() {
        frame.push(b ^ mask[i & 3]);
    }
    stream.write_all(&frame)?;
    stream.flush()
}

pub fn run_codex_pre_resume(args: &[String]) -> i32 {
    let sock = args.first().map(String::as_str).unwrap_or("");
    let tid = args.get(1).map(String::as_str).unwrap_or("");
    let approval = args.get(2).map(String::as_str).unwrap_or("");
    let sandbox = args.get(3).map(String::as_str).unwrap_or("");
    if sock.is_empty() || tid.is_empty() {
        return 0;
    }
    let _ = do_pre_resume(sock, tid, approval, sandbox);
    0
}

fn do_pre_resume(sock: &str, tid: &str, approval: &str, sandbox: &str) -> std::io::Result<()> {
    let deadline = Instant::now() + Duration::from_millis(1500);
    let mut stream = UnixStream::connect(sock)?;
    let mut key_raw = [0u8; 16];
    util::random_bytes(&mut key_raw);
    let key = b64_encode(&key_raw);
    let req = format!(
        "GET / HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    stream.set_write_timeout(Some(Duration::from_millis(1500)))?;
    stream.write_all(req.as_bytes())?;
    stream.flush()?;

    let mut resume_params = serde_json::Map::new();
    resume_params.insert("threadId".into(), json!(tid));
    if !approval.is_empty() {
        resume_params.insert("approvalPolicy".into(), json!(approval));
    }
    if !sandbox.is_empty() {
        resume_params.insert("sandbox".into(), json!(sandbox));
    }

    let mut buf = Vec::new();
    let mut upgraded = false;
    let mut tmp = [0u8; 4096];
    while Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        let _ = stream.set_read_timeout(Some(rem));
        let n = match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };
        buf.extend_from_slice(&tmp[..n]);
        if !upgraded {
            let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") else { continue };
            buf.drain(..pos + 4);
            upgraded = true;
            send_ws_text(
                &mut stream,
                &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"clientInfo":{"name":"codex-pane-launch","version":"1.0"}}}),
            )?;
        }
        while buf.len() >= 2 {
            let op = buf[0] & 0x0f;
            let (len, off) = match buf[1] & 0x7f {
                126 => {
                    if buf.len() < 4 { break; }
                    (u16::from_be_bytes([buf[2], buf[3]]) as usize, 4)
                }
                127 => {
                    if buf.len() < 10 { break; }
                    (u64::from_be_bytes(buf[2..10].try_into().unwrap()) as usize, 10)
                }
                l => (l as usize, 2),
            };
            if buf.len() < off + len {
                break;
            }
            let payload: Vec<u8> = buf.drain(..off + len).skip(off).collect();
            if op == 8 {
                return Ok(());
            }
            if op == 1
                && let Ok(msg) = serde_json::from_slice::<Value>(&payload)
            {
                if msg.get("id").and_then(Value::as_i64) == Some(1) {
                    send_ws_text(&mut stream, &json!({"jsonrpc":"2.0","method":"initialized"}))?;
                    send_ws_text(
                        &mut stream,
                        &json!({"jsonrpc":"2.0","id":2,"method":"thread/resume","params":Value::Object(resume_params.clone())}),
                    )?;
                } else if msg.get("id").and_then(Value::as_i64) == Some(2) {
                    return Ok(());
                }
            }
        }
    }
    Ok(())
}
