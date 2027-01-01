//! Differential test driver for `ovis-copilot-ops-and-skills`.
//!
//! Reads JSONL requests from stdin and writes JSONL responses to stdout.

use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::path::Path;

use ovis_approvals_ext::types::{ApprovalDecision, HookCommand};
use ovis_copilot_ops_and_skills::{
    ApprovalAdapter, COPILOT_APPROVALS, COPILOT_RPC_TIMEOUT_MS, CopilotActivity, CopilotRoster,
    CopilotSessionSnapshot, ForegroundClientPool, HasPid, LoopbackTcpConnector, RosterPane,
    SystemForegroundProcHost, collapse_copilot_launcher, copilot_command_source,
    discover_copilot_skills,
};
use ovis_herdr_env::env_traits::Platform;
use ovis_skills_scanner::types::AgentCommandContext;
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request {
    ApprovalsMeta,
    ApprovalsSupports {
        version: String,
    },
    ApprovalsEvent {
        event: Value,
    },
    ApprovalsLaunch {
        args: Option<Vec<String>>,
        command: String,
        hook_args: Vec<String>,
        dir: String,
    },
    SkillsCatalog,
    SkillsDiscover {
        home: String,
        cwd: Option<String>,
        env: Option<Vec<String>>,
    },
    ActivitySequence {
        steps: Vec<ActivityStep>,
    },
    ForegroundProbe {
        pid: u64,
        activity: bool,
    },
    ForegroundCollapse {
        processes: Vec<SimpleProc>,
    },
    ForegroundConstants,
}

#[derive(Clone, Deserialize)]
struct SimpleProc {
    pid: Option<u64>,
    name: String,
}

impl HasPid for SimpleProc {
    fn pid(&self) -> Option<u64> {
        self.pid
    }
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ActivityStep {
    Tick {
        panes: Vec<RosterPane>,
        lifetimes: HashMap<String, u64>,
        herdr_lifetime: Option<String>,
        watched: bool,
        reads: HashMap<String, Option<bool>>,
    },
    Apply {
        snapshot: CopilotSessionSnapshot,
    },
    Forget {
        id: String,
    },
    Stop,
}

struct DriverRoster {
    panes: Vec<RosterPane>,
    lifetimes: HashMap<String, u64>,
    herdr: Option<String>,
}

impl CopilotRoster for DriverRoster {
    fn all(&self) -> Vec<RosterPane> {
        self.panes.clone()
    }
    fn pane(&self, id: &str) -> Option<RosterPane> {
        self.panes.iter().find(|p| p.pane_id == id).cloned()
    }
    fn lifetime(&self, id: &str) -> Option<u64> {
        self.lifetimes.get(id).copied()
    }
    fn herdr_lifetime(&self) -> Option<String> {
        self.herdr.clone()
    }
}

fn handle(req: Request, pool: &mut ForegroundClientPool) -> Value {
    match req {
        Request::ApprovalsMeta => json!({
            "kind": COPILOT_APPROVALS.kind(),
            "toldOnly": COPILOT_APPROVALS.told_only(),
            "decisionAllow": COPILOT_APPROVALS.decision("Allow once"),
            "toAnswerNull": COPILOT_APPROVALS.to_answer(None),
            "toAnswerAllow": COPILOT_APPROVALS.to_answer(Some(ApprovalDecision::Allow)),
            "toAnswerDeny": COPILOT_APPROVALS.to_answer(Some(ApprovalDecision::Deny)),
        }),
        Request::ApprovalsSupports { version } => json!({
            "supported": COPILOT_APPROVALS.supports(&version),
        }),
        Request::ApprovalsEvent { event } => json!({
            "toCard": COPILOT_APPROVALS.to_card(&event),
            "turn": COPILOT_APPROVALS.turn(&event),
            "session": COPILOT_APPROVALS.session(&event),
        }),
        Request::ApprovalsLaunch {
            args,
            command,
            hook_args,
            dir,
        } => {
            let hook = HookCommand {
                command,
                args: hook_args,
            };
            match COPILOT_APPROVALS.launch_args(args.as_deref(), &hook, Path::new(&dir)) {
                Ok(out_args) => {
                    let plugin_dir = out_args.get(1).cloned().unwrap_or_default();
                    let plugin_json =
                        std::fs::read_to_string(Path::new(&plugin_dir).join("plugin.json"))
                            .ok()
                            .and_then(|s| serde_json::from_str::<Value>(&s).ok());
                    let hooks_json =
                        std::fs::read_to_string(Path::new(&plugin_dir).join("hooks.json"))
                            .ok()
                            .and_then(|s| serde_json::from_str::<Value>(&s).ok());
                    json!({
                        "ok": true,
                        "flag": out_args.first(),
                        "tail": out_args.get(2..).unwrap_or(&[]),
                        "pluginJson": plugin_json,
                        "hooksJson": hooks_json,
                    })
                }
                Err(e) => json!({
                    "ok": false,
                    "error": e.to_string(),
                }),
            }
        }
        Request::SkillsCatalog => {
            let src = copilot_command_source();
            json!({
                "builtins": src.builtins,
                "descriptions": src.descriptions,
                "agentHidden": src.agent_hidden,
                "chatPaletteHidden": src.chat_palette_hidden,
                "pin": src.pin.map(|p| p.as_slice()),
                "forms": src.forms,
            })
        }
        Request::SkillsDiscover { home, cwd, env } => {
            let mut ctx = AgentCommandContext::new(home);
            ctx.cwd = cwd;
            ctx.env = env;
            let commands = discover_copilot_skills(&ctx);
            json!({ "commands": commands })
        }
        Request::ActivitySequence { steps } => {
            let mut act = CopilotActivity::new(Platform::current());
            let mut outputs = Vec::with_capacity(steps.len());
            for step in steps {
                match step {
                    ActivityStep::Tick {
                        panes,
                        lifetimes,
                        herdr_lifetime,
                        watched,
                        reads,
                    } => {
                        let roster = DriverRoster {
                            panes,
                            lifetimes,
                            herdr: herdr_lifetime,
                        };
                        let mut changed_count = 0u64;
                        let mut read_order = Vec::new();
                        act.tick(
                            &roster,
                            |id| {
                                read_order.push(id.to_string());
                                reads.get(id).copied().flatten()
                            },
                            || changed_count += 1,
                            watched,
                        );
                        outputs.push(json!({
                            "changed": changed_count,
                            "readOrder": read_order,
                        }));
                    }
                    ActivityStep::Apply { snapshot } => {
                        let applied = act.apply(snapshot);
                        outputs.push(json!({ "snapshot": applied }));
                    }
                    ActivityStep::Forget { id } => {
                        act.forget(&id);
                        outputs.push(json!({ "forgot": id }));
                    }
                    ActivityStep::Stop => {
                        act.stop();
                        outputs.push(json!({ "stopped": true }));
                    }
                }
            }
            json!({ "outputs": outputs })
        }
        Request::ForegroundProbe { pid, activity } => {
            let host = SystemForegroundProcHost::new();
            let connector = LoopbackTcpConnector;
            match pool.read_copilot_foreground(pid, activity, &host, &connector) {
                Ok(res) => json!({ "result": res }),
                Err(e) => json!({ "error": e.to_string() }),
            }
        }
        Request::ForegroundCollapse { processes } => {
            let host = SystemForegroundProcHost::new();
            match collapse_copilot_launcher(&processes, &host) {
                Ok(out) => {
                    let names: Vec<Value> = out
                        .into_iter()
                        .map(|p| json!({ "pid": p.pid, "name": p.name }))
                        .collect();
                    json!({ "processes": names })
                }
                Err(e) => json!({ "error": e.to_string() }),
            }
        }
        Request::ForegroundConstants => json!({
            "timeoutMs": COPILOT_RPC_TIMEOUT_MS,
            "unchangedMissing": pool.copilot_selection_unchanged(999_999, "42eec6eb-dbb8-403b-a959-bad5a446e598", "gen:0"),
        }),
    }
}

fn main() -> io::Result<()> {
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();
    let mut pool = ForegroundClientPool::new();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Request>(&line) {
            Ok(req) => handle(req, &mut pool),
            Err(err) => json!({ "parseError": err.to_string() }),
        };
        serde_json::to_writer(&mut stdout, &resp)?;
        stdout.write_all(b"\n")?;
        stdout.flush()?;
    }
    pool.forget_copilot_foreground();
    Ok(())
}
