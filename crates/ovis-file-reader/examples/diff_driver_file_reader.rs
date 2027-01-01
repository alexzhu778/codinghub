use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;

use ovis_file_reader::file_pool::{
    ByteRange, CancelToken, FilePool, FileTask, FileTaskResult, OpenGet, PoolOptions,
};
use ovis_file_reader::fs_json::{FsJsonError, read_json_value_or_none, read_json_value_sync};
use ovis_file_reader::transcript_reader::{
    ReadOptions, SystemClock, TranscriptClock, TranscriptError, TranscriptReader, validate_window,
};
use ovis_file_reader::user_home::{environment_home, user_home};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Command {
    EnvironmentHome {
        env: HashMap<String, Option<String>>,
        platform: String,
    },
    UserHome {
        env: HashMap<String, Option<String>>,
        platform: String,
    },
    ReadJsonSync {
        path: PathBuf,
    },
    ReadJsonOrNone {
        path: PathBuf,
    },
    TranscriptRead {
        path: PathBuf,
        position: i64,
        length: i64,
        mode: String,
        follow: bool,
        cancelled: bool,
        expired: bool,
    },
    TranscriptReset,
    PoolInfo {
        path: PathBuf,
        cancelled: bool,
    },
    PoolWalk {
        cwd: PathBuf,
    },
    PoolOpen {
        path: PathBuf,
        range: Option<String>,
        if_range: bool,
        head_only: bool,
    },
    PoolWithin {
        paths: Vec<PathBuf>,
        folder: PathBuf,
    },
}

fn to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn handle_command(
    cmd: Command,
    reader: &TranscriptReader,
    pool: &FilePool,
    clock: &SystemClock,
) -> Value {
    match cmd {
        Command::EnvironmentHome { env, platform } => {
            json!({ "ok": true, "value": environment_home(&env, &platform) })
        }
        Command::UserHome { env, platform } => {
            json!({ "ok": true, "value": user_home(&env, &platform) })
        }
        Command::ReadJsonSync { path } => {
            let val = read_json_value_sync(&path).unwrap_or(Value::Null);
            json!({ "ok": true, "value": val })
        }
        Command::ReadJsonOrNone { path } => match read_json_value_or_none(&path) {
            Ok(Some(v)) => json!({ "ok": true, "found": true, "value": v }),
            Ok(None) => json!({ "ok": true, "found": false }),
            Err(FsJsonError::Io(_)) => json!({ "ok": false, "kind": "io" }),
            Err(FsJsonError::Parse(_)) => json!({ "ok": false, "kind": "parse" }),
        },
        Command::TranscriptRead {
            path,
            position,
            length,
            mode,
            follow,
            cancelled,
            expired,
        } => {
            let options = ReadOptions {
                cancel: if cancelled {
                    Some(CancelToken::aborted())
                } else {
                    None
                },
                deadline: if expired {
                    Some(clock.now_ms().saturating_sub(10))
                } else {
                    None
                },
                budget: None,
                follow,
            };
            let res = reader.read(&path, options, move |file| {
                let (pos, len) = validate_window(position, length)?;
                let bytes = match mode.as_str() {
                    "window" => file.window(pos, len)?,
                    "ahead_window" => {
                        file.ahead(pos, len)?;
                        file.window(pos, len)?
                    }
                    _ => file.read(pos, len)?,
                };
                Ok((bytes, file.initial().size, file.initial().id.clone()))
            });
            match res {
                Ok((bytes, size, id)) => json!({
                    "ok": true,
                    "hex": to_hex(&bytes),
                    "size": size,
                    "id": id
                }),
                Err(TranscriptError::Busy(_)) => json!({ "ok": false, "kind": "busy" }),
                Err(TranscriptError::InvalidWindow) => {
                    json!({ "ok": false, "kind": "invalid_window" })
                }
                Err(_) => json!({ "ok": false, "kind": "error" }),
            }
        }
        Command::TranscriptReset => {
            reader.reset();
            let sz = reader.size();
            json!({
                "ok": true,
                "size": { "active": sz.active, "waiting": sz.waiting, "paths": sz.paths }
            })
        }
        Command::PoolInfo { path, cancelled } => {
            let cancel = if cancelled {
                Some(CancelToken::aborted())
            } else {
                None
            };
            match pool.run_task(FileTask::Info { path }, cancel.as_ref(), None) {
                Ok(FileTaskResult::Info(Some(info))) => json!({
                    "ok": true,
                    "found": true,
                    "name": info.name,
                    "size": info.size,
                    "kind": info.kind
                }),
                Ok(FileTaskResult::Info(None)) => json!({ "ok": true, "found": false }),
                Ok(_) => json!({ "ok": false, "kind": "error" }),
                Err(e) if e.is_busy() => json!({ "ok": false, "kind": "busy" }),
                Err(_) => json!({ "ok": false, "kind": "error" }),
            }
        }
        Command::PoolWalk { cwd } => match pool.run_task(FileTask::Walk { cwd }, None, None) {
            Ok(FileTaskResult::Walk(mut files)) => {
                files.sort();
                json!({ "ok": true, "files": files })
            }
            Ok(_) => json!({ "ok": false, "kind": "error" }),
            Err(e) if e.is_busy() => json!({ "ok": false, "kind": "busy" }),
            Err(_) => json!({ "ok": false, "kind": "error" }),
        },
        Command::PoolOpen {
            path,
            range,
            if_range,
            head_only,
        } => {
            let get = if head_only {
                None
            } else {
                Some(OpenGet { range, if_range })
            };
            match pool.run_task(
                FileTask::Open {
                    path,
                    get,
                    fast_disk_ms: None,
                    within: None,
                },
                None,
                None,
            ) {
                Ok(FileTaskResult::Open(Some(opened))) => {
                    let range_json = match opened.range {
                        None => Value::Null,
                        Some(ByteRange::Unsatisfiable) => json!("unsatisfiable"),
                        Some(ByteRange::Inclusive(s, e)) => json!([s, e]),
                    };
                    let hex_json = match opened.bytes {
                        Some(b) => json!(to_hex(&b)),
                        None => Value::Null,
                    };
                    json!({
                        "ok": true,
                        "found": true,
                        "size": opened.size,
                        "range": range_json,
                        "hex": hex_json
                    })
                }
                Ok(FileTaskResult::Open(None)) => json!({ "ok": true, "found": false }),
                Ok(_) => json!({ "ok": false, "kind": "error" }),
                Err(e) if e.is_busy() => json!({ "ok": false, "kind": "busy" }),
                Err(_) => json!({ "ok": false, "kind": "error" }),
            }
        }
        Command::PoolWithin { paths, folder } => {
            match pool.run_task(FileTask::Within { paths, folder }, None, None) {
                Ok(FileTaskResult::Bool(v)) => json!({ "ok": true, "value": v }),
                Ok(_) => json!({ "ok": false, "kind": "error" }),
                Err(e) if e.is_busy() => json!({ "ok": false, "kind": "busy" }),
                Err(_) => json!({ "ok": false, "kind": "error" }),
            }
        }
    }
}

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    let reader = TranscriptReader::default();
    let pool = FilePool::new(PoolOptions {
        workers: 2,
        waiting: 16,
        deadline_ms: 5_000,
        ..PoolOptions::default()
    });
    let clock = SystemClock::new();

    for line_res in stdin.lock().lines() {
        let Ok(line) = line_res else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Command>(trimmed) {
            Ok(cmd) => handle_command(cmd, &reader, &pool, &clock),
            Err(e) => json!({ "ok": false, "kind": "bad_request", "error": e.to_string() }),
        };
        if serde_json::to_writer(&mut out, &resp).is_err() {
            break;
        }
        if writeln!(&mut out).is_err() || out.flush().is_err() {
            break;
        }
    }
}
