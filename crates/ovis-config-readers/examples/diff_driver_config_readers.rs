//! NDJSON differential test driver for `ovis-config-readers`.
//!
//! Reads one JSON command per line from stdin and writes one JSON response per line to stdout.

use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::path::Path;

use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::{Value, json};

use ovis_config_readers::{
    DefaultFsOps, Machine, agent_row_tokens, agent_start_args_with_ops, claude_settings_dir,
    decided_row_tokens, herdr_config_path, pane_token_values, read_herdr_config,
    reported_token_values, settings_file, settings_file_args, sha256_hex, without_hidden_tokens,
};

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Command {
    HerdrConfigPath {
        env: HashMap<String, String>,
        platform: String,
        home: String,
    },
    ReadAndParseHerdrConfig {
        path: String,
    },
    FilterAndDecide {
        config_path: String,
        machines: Vec<Machine>,
        probe_agent: Option<String>,
        probe_tokens: Option<IndexMap<String, Value>>,
    },
    ClaudeSettingsDir {
        env: HashMap<String, String>,
        home: String,
    },
    SettingsFileArgs {
        args: Vec<String>,
    },
    SettingsFile {
        json: String,
        dir: String,
        suffix: String,
    },
    AgentStartArgs {
        kind: String,
        args: Vec<String>,
        platform: String,
        dir: String,
    },
}

fn handle(cmd: Command) -> Value {
    match cmd {
        Command::HerdrConfigPath {
            env,
            platform,
            home,
        } => json!({ "ok": true, "result": herdr_config_path(&env, &platform, &home) }),
        Command::ReadAndParseHerdrConfig { path } => {
            let layout = read_herdr_config(Path::new(&path)).and_then(|v| agent_row_tokens(&v));
            json!({ "ok": true, "result": layout })
        }
        Command::FilterAndDecide {
            config_path,
            machines,
            probe_agent,
            probe_tokens,
        } => {
            let layout =
                read_herdr_config(Path::new(&config_path)).and_then(|v| agent_row_tokens(&v));
            let shown = without_hidden_tokens(layout.as_ref(), &machines);
            let reported = reported_token_values(&shown);
            let decided = decided_row_tokens(layout.as_ref(), &[&reported]);
            let drawn_raw = pane_token_values(
                layout.as_ref(),
                probe_agent.as_deref(),
                probe_tokens.as_ref(),
            );
            let drawn_decided = pane_token_values(
                decided.as_ref(),
                probe_agent.as_deref(),
                probe_tokens.as_ref(),
            );
            json!({
                "ok": true,
                "result": {
                    "layout": layout,
                    "shown": shown,
                    "decided": decided,
                    "drawn_raw": drawn_raw,
                    "drawn_decided": drawn_decided,
                }
            })
        }
        Command::ClaudeSettingsDir { env, home } => {
            json!({ "ok": true, "result": claude_settings_dir(&env, &home) })
        }
        Command::SettingsFileArgs { args } => {
            let res = settings_file_args(&args, |j| format!("FILE:{}", sha256_hex(j)));
            json!({ "ok": true, "result": res })
        }
        Command::SettingsFile { json, dir, suffix } => {
            match settings_file(&json, Path::new(&dir), &suffix) {
                Ok(path) => json!({ "ok": true, "result": path.to_string_lossy() }),
                Err(err) => json!({ "ok": false, "error": err.to_string() }),
            }
        }
        Command::AgentStartArgs {
            kind,
            args,
            platform,
            dir,
        } => {
            let mut logged: Option<String> = None;
            let res = agent_start_args_with_ops(
                &kind,
                &args,
                &platform,
                Path::new(&dir),
                &DefaultFsOps,
                |msg| {
                    logged = Some(msg);
                },
            );
            json!({ "ok": true, "result": res, "logged": logged.is_some() })
        }
    }
}

fn main() -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());

    for line in stdin.lock().lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Command>(trimmed) {
            Ok(cmd) => handle(cmd),
            Err(err) => json!({ "ok": false, "error": format!("parse command: {err}") }),
        };
        serde_json::to_writer(&mut out, &response).map_err(io::Error::other)?;
        out.write_all(b"\n")?;
        out.flush()?;
    }
    Ok(())
}
