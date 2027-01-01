#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, Write};
use std::path::Path;

use ovis_codex_session_store::{
    Candidate, CodexSessionStoreError, FirstExchangeCandidate, Said, ShortCandidate,
    StoreSnapshotGuard, as_codex_title, footed_short_transcript, footed_tail_transcript,
    match_codex_first_exchange, match_codex_transcript, match_short_codex_answers, resumed_thread,
    titled_thread,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Command {
    MatchCodexTranscript {
        screen: String,
        candidates: Vec<Candidate>,
        #[serde(default)]
        scrutinized: Vec<String>,
        #[serde(default)]
        said: HashMap<String, Said>,
        #[serde(default)]
        blocks: bool,
        #[serde(default)]
        footer_owners: Option<Vec<String>>,
    },
    FootedTailTranscript {
        screen: String,
        candidates: Vec<Candidate>,
        owners: Vec<String>,
        #[serde(default)]
        whole_paths: Vec<String>,
        #[serde(default)]
        leads: Vec<Candidate>,
    },
    FootedShortTranscript {
        screen: String,
        candidates: Vec<Candidate>,
        owners: Vec<String>,
        #[serde(default)]
        whole_paths: Vec<String>,
    },
    MatchShortCodexAnswers {
        screen: String,
        candidates: Vec<ShortCandidate>,
    },
    MatchCodexFirstExchange {
        screen: String,
        candidates: Vec<FirstExchangeCandidate>,
        started_at_ms: f64,
        #[serde(default)]
        excluded: Vec<String>,
    },
    TitledThread {
        title: Option<String>,
    },
    AsCodexTitle {
        text: String,
        #[serde(default)]
        screen: bool,
    },
    ResumedThread {
        argvs: Vec<Vec<String>>,
    },
    StoreOpen {
        id: String,
        home: String,
    },
    StoreSettled {
        id: String,
    },
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum Response {
    OptString { result: Option<String> },
    Str { result: String },
    StoreStatus { status: String },
}

fn main() -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    let mut guards: HashMap<String, StoreSnapshotGuard> = HashMap::new();

    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let cmd: Command = match serde_json::from_str(&line) {
            Ok(c) => c,
            Err(err) => {
                writeln!(out, "{{\"error\":{}}}", serde_json::json!(err.to_string()))?;
                out.flush()?;
                continue;
            }
        };

        let resp = match cmd {
            Command::MatchCodexTranscript {
                screen,
                candidates,
                scrutinized,
                said,
                blocks,
                footer_owners,
            } => {
                let scrut: HashSet<String> = scrutinized.into_iter().collect();
                let owners: Option<HashSet<String>> =
                    footer_owners.map(|v| v.into_iter().collect());
                let res = match_codex_transcript(
                    &screen,
                    &candidates,
                    &scrut,
                    &said,
                    blocks,
                    owners.as_ref(),
                );
                Response::OptString { result: res }
            }
            Command::FootedTailTranscript {
                screen,
                candidates,
                owners,
                whole_paths,
                leads,
            } => {
                let owner_set: HashSet<String> = owners.into_iter().collect();
                let whole_set: HashSet<String> = whole_paths.into_iter().collect();
                let res = footed_tail_transcript(
                    &screen,
                    &candidates,
                    &owner_set,
                    |p| whole_set.contains(p),
                    || leads.clone(),
                );
                Response::OptString { result: res }
            }
            Command::FootedShortTranscript {
                screen,
                candidates,
                owners,
                whole_paths,
            } => {
                let owner_set: HashSet<String> = owners.into_iter().collect();
                let whole_set: HashSet<String> = whole_paths.into_iter().collect();
                let res = footed_short_transcript(&screen, &candidates, &owner_set, |p| {
                    whole_set.contains(p)
                });
                Response::OptString { result: res }
            }
            Command::MatchShortCodexAnswers { screen, candidates } => {
                let res = match_short_codex_answers(&screen, &candidates);
                Response::OptString { result: res }
            }
            Command::MatchCodexFirstExchange {
                screen,
                candidates,
                started_at_ms,
                excluded,
            } => {
                let ex_set: HashSet<String> = excluded.into_iter().collect();
                let res = match_codex_first_exchange(&screen, &candidates, started_at_ms, &ex_set);
                Response::OptString { result: res }
            }
            Command::TitledThread { title } => Response::OptString {
                result: titled_thread(title.as_deref()),
            },
            Command::AsCodexTitle { text, screen } => Response::Str {
                result: as_codex_title(&text, screen),
            },
            Command::ResumedThread { argvs } => Response::OptString {
                result: resumed_thread(&argvs),
            },
            Command::StoreOpen { id, home } => match StoreSnapshotGuard::open(Path::new(&home)) {
                Ok(guard) => {
                    guards.insert(id, guard);
                    Response::StoreStatus {
                        status: "ok".to_string(),
                    }
                }
                Err(CodexSessionStoreError::StoreChanged(_)) => Response::StoreStatus {
                    status: "changed".to_string(),
                },
                Err(_) => Response::StoreStatus {
                    status: "error".to_string(),
                },
            },
            Command::StoreSettled { id } => match guards.get(&id) {
                Some(guard) => match guard.settled() {
                    Ok(()) => Response::StoreStatus {
                        status: "ok".to_string(),
                    },
                    Err(CodexSessionStoreError::StoreChanged(_)) => Response::StoreStatus {
                        status: "changed".to_string(),
                    },
                    Err(_) => Response::StoreStatus {
                        status: "error".to_string(),
                    },
                },
                None => Response::StoreStatus {
                    status: "missing".to_string(),
                },
            },
        };

        serde_json::to_writer(&mut out, &resp)?;
        writeln!(out)?;
        out.flush()?;
    }
    Ok(())
}
