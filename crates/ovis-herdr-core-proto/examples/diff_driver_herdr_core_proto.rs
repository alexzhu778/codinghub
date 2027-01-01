//! NDJSON differential test driver for `ovis-herdr-core-proto`.

use std::io::{self, BufRead, Write};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use ovis_herdr_core_proto::connection::{FrameReader, encode_frame, parse_hello};
use ovis_herdr_core_proto::core_socket::{
    CoreSocketOptions, UserRuntimeDir, core_socket, plain_session,
};
use ovis_herdr_core_proto::errors::{AdapterError, HcError, HcReplyError};
use ovis_herdr_core_proto::line_reader::LineReader;
use ovis_herdr_core_proto::pipe::{
    Platform, adapter_address_with_cwd, is_core_adapter_socket, is_named_pipe, pipe_identity,
};
use ovis_herdr_core_proto::restore_screen::{
    EnvMap, hc_config_path, restore_screen_supported, with_restore_screen,
};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request {
    LineReaderReset {
        limit: usize,
    },
    LineReaderFeed {
        b64: String,
    },
    FrameEncode {
        channel: u32,
        kind: u8,
        b64: String,
    },
    FrameReaderReset,
    FrameReaderFeed {
        b64: String,
    },
    ParseHello {
        text: String,
    },
    PipeOps {
        path: String,
        state_dir: String,
        platform: String,
        cwd: String,
    },
    ErrorOps {
        code: String,
        kind: String,
        message: String,
    },
    RestoreScreenOps {
        version: String,
        text: String,
        on: bool,
        env: EnvMap,
        fallback_home: String,
    },
    CoreSocketOps {
        env: EnvMap,
        home: Option<String>,
        platform: String,
        user_runtime_dir: Option<String>,
        session_check: String,
    },
}

fn main() -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());

    let mut line_reader = LineReader::new(1024);
    let mut frame_reader = FrameReader::new();

    for line_res in stdin.lock().lines() {
        let line = line_res?;
        if line.trim().is_empty() {
            continue;
        }
        let req: Request = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(err) => {
                let resp = json!({ "error": format!("bad request: {err}") });
                writeln!(out, "{resp}")?;
                out.flush()?;
                continue;
            }
        };

        let resp: Value = match req {
            Request::LineReaderReset { limit } => {
                line_reader = LineReader::new(limit);
                json!({ "ok": true })
            }
            Request::LineReaderFeed { b64 } => {
                let bytes = B64.decode(b64).unwrap_or_default();
                let res = line_reader.feed(&bytes);
                json!({
                    "lines": res.lines,
                    "oversize": res.oversize,
                })
            }
            Request::FrameEncode { channel, kind, b64 } => {
                let payload = B64.decode(b64).unwrap_or_default();
                let encoded = encode_frame(channel, kind, &payload);
                json!({ "b64": B64.encode(encoded) })
            }
            Request::FrameReaderReset => {
                frame_reader = FrameReader::new();
                json!({ "ok": true })
            }
            Request::FrameReaderFeed { b64 } => {
                let chunk = B64.decode(b64).unwrap_or_default();
                let res = frame_reader.feed(&chunk);
                let frames: Vec<Value> = res
                    .frames
                    .into_iter()
                    .map(|f| {
                        json!({
                            "channel": f.channel,
                            "kind": f.kind,
                            "b64": B64.encode(&f.payload),
                        })
                    })
                    .collect();
                json!({
                    "frames": frames,
                    "invalid": res.invalid,
                })
            }
            Request::ParseHello { text } => match parse_hello(&text) {
                Ok(info) => json!({ "ok": true, "info": info }),
                Err(error) => json!({ "ok": false, "error": error }),
            },
            Request::PipeOps {
                path,
                state_dir,
                platform,
                cwd,
            } => {
                let plat = Platform::from_node_name(&platform);
                json!({
                    "is_core_adapter_socket": is_core_adapter_socket(&path),
                    "adapter_address": adapter_address_with_cwd(&state_dir, plat, &cwd),
                    "is_named_pipe": is_named_pipe(&path),
                    "pipe_identity": pipe_identity(&path),
                })
            }
            Request::ErrorOps {
                code,
                kind,
                message,
            } => {
                let ae = AdapterError::new(&code, &message);
                let hc = HcError::new(&kind, &message);
                let reply: HcError = HcReplyError::new(&kind, &message).into();
                json!({
                    "adapter_code": ae.code,
                    "adapter_msg": ae.message,
                    "hc_kind": hc.kind,
                    "hc_msg": hc.message,
                    "hc_is_reply": hc.is_reply(),
                    "reply_kind": reply.kind,
                    "reply_msg": reply.message,
                    "reply_is_reply": reply.is_reply(),
                })
            }
            Request::RestoreScreenOps {
                version,
                text,
                on,
                env,
                fallback_home,
            } => {
                json!({
                    "supported": restore_screen_supported(&version),
                    "config_path": hc_config_path(&env, &fallback_home),
                    "updated": with_restore_screen(&text, on),
                })
            }
            Request::CoreSocketOps {
                env,
                home,
                platform,
                user_runtime_dir,
                session_check,
            } => {
                let plat = Platform::from_node_name(&platform);
                let urd = match user_runtime_dir {
                    Some(p) => UserRuntimeDir::Path(p),
                    None => UserRuntimeDir::None,
                };
                let sock = core_socket(&CoreSocketOptions {
                    env,
                    home,
                    platform: Some(plat),
                    user_runtime_dir: urd,
                    os_homedir: None,
                });
                json!({
                    "session": sock.session,
                    "path": sock.path,
                    "running": sock.running,
                    "plain_session": plain_session(&session_check),
                })
            }
        };

        writeln!(out, "{resp}")?;
        out.flush()?;
    }
    Ok(())
}
