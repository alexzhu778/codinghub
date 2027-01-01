//! NDJSON stdin/stdout differential test driver for `ovis-conv-dispatcher`.

use std::io::{self, BufRead, Write};
use std::path::Path;

use base64::Engine as _;
use ovis_conv_dispatcher::{
    StreamSource, TranscriptPicture, agent_processes_checked, codex_prompt_image, codex_tool_image,
    omp_session_store, omp_transcript_image, pi_transcript_image, transcript_image,
    transcript_tool_output,
};
use ovis_herdr_client::PaneProcessInfoProcess;
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request {
    OmpSessionStore {
        value: String,
        home: String,
        windows: bool,
    },
    AgentProcesses {
        agent: String,
        processes: Vec<ProcInput>,
    },
    TranscriptToolOutput {
        source: String,
        path: String,
        #[serde(rename = "ref")]
        ref_id: String,
        codex_home: Option<String>,
    },
    TranscriptImage {
        path: String,
        #[serde(rename = "ref")]
        ref_id: String,
    },
    PiTranscriptImage {
        path: String,
        #[serde(rename = "ref")]
        ref_id: String,
    },
    OmpTranscriptImage {
        path: String,
        #[serde(rename = "ref")]
        ref_id: String,
    },
    CodexToolImage {
        path: String,
        #[serde(rename = "ref")]
        ref_id: String,
        codex_home: Option<String>,
    },
    CodexPromptImage {
        path: String,
        #[serde(rename = "ref")]
        ref_id: String,
        cwd: String,
        codex_home: Option<String>,
    },
}

#[derive(Deserialize)]
struct ProcInput {
    pid: u64,
    #[serde(default)]
    name: String,
    argv0: Option<String>,
    argv: Option<Vec<String>>,
    cwd: Option<String>,
}

#[derive(Serialize)]
struct PictureJson {
    media_type: String,
    bytes_b64: String,
}

fn encode_picture(pic: Option<TranscriptPicture>) -> Option<PictureJson> {
    pic.map(|p| PictureJson {
        media_type: p.media_type,
        bytes_b64: base64::engine::general_purpose::STANDARD.encode(&p.bytes),
    })
}

fn parse_stream_source(s: &str) -> Option<StreamSource> {
    match s {
        "claude-transcript" => Some(StreamSource::ClaudeTranscript),
        "codex-transcript" => Some(StreamSource::CodexTranscript),
        "pi-transcript" => Some(StreamSource::PiTranscript),
        "omp-transcript" => Some(StreamSource::OmpTranscript),
        "grok-transcript" => Some(StreamSource::GrokTranscript),
        "kimi-transcript" => Some(StreamSource::KimiTranscript),
        "agy-transcript" => Some(StreamSource::AgyTranscript),
        _ => None,
    }
}

fn handle(req: Request) -> serde_json::Value {
    match req {
        Request::OmpSessionStore {
            value,
            home,
            windows,
        } => serde_json::json!({
            "result": omp_session_store(&value, &home, windows),
        }),
        Request::AgentProcesses { agent, processes } => {
            let entries: Vec<PaneProcessInfoProcess> = processes
                .into_iter()
                .map(|p| PaneProcessInfoProcess {
                    pid: p.pid,
                    name: p.name,
                    argv0: p.argv0,
                    argv: p.argv,
                    cmdline: None,
                    cwd: p.cwd,
                })
                .collect();
            match agent_processes_checked(&entries, &agent) {
                Ok(matched) => {
                    let pids: Vec<u64> = matched.into_iter().map(|m| m.pid).collect();
                    serde_json::json!({ "pids": pids })
                }
                Err(e) => serde_json::json!({ "error": e.to_string() }),
            }
        }
        Request::TranscriptToolOutput {
            source,
            path,
            ref_id,
            codex_home,
        } => {
            let out = parse_stream_source(&source).and_then(|src| {
                transcript_tool_output(
                    src,
                    Path::new(&path),
                    &ref_id,
                    codex_home.as_deref().map(Path::new),
                )
            });
            serde_json::json!({ "result": out })
        }
        Request::TranscriptImage { path, ref_id } => {
            let pic = encode_picture(transcript_image(Path::new(&path), &ref_id));
            serde_json::json!({ "result": pic })
        }
        Request::PiTranscriptImage { path, ref_id } => {
            let pic = encode_picture(pi_transcript_image(Path::new(&path), &ref_id));
            serde_json::json!({ "result": pic })
        }
        Request::OmpTranscriptImage { path, ref_id } => {
            let pic = encode_picture(omp_transcript_image(Path::new(&path), &ref_id, None));
            serde_json::json!({ "result": pic })
        }
        Request::CodexToolImage {
            path,
            ref_id,
            codex_home,
        } => {
            let pic = encode_picture(codex_tool_image(
                Path::new(&path),
                &ref_id,
                codex_home.as_deref().map(Path::new),
            ));
            serde_json::json!({ "result": pic })
        }
        Request::CodexPromptImage {
            path,
            ref_id,
            cwd,
            codex_home,
        } => {
            let pic = encode_picture(codex_prompt_image(
                Path::new(&path),
                &ref_id,
                Path::new(&cwd),
                codex_home.as_deref().map(Path::new),
            ));
            serde_json::json!({ "result": pic })
        }
    }
}

fn main() -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());

    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Request>(&line) {
            Ok(req) => handle(req),
            Err(err) => serde_json::json!({ "error": format!("bad request: {err}") }),
        };
        let encoded = serde_json::to_string(&resp).unwrap_or_else(|_| "{}".to_string());
        writeln!(out, "{encoded}")?;
        out.flush()?;
    }
    Ok(())
}
