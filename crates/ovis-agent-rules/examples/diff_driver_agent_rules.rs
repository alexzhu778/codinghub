use std::io::{self, BufRead, BufWriter, Write};

use ovis_agent_rules::agent_identity::{
    pane_agent, pane_session, process_agent, program_name, reported_agent, reported_status,
    title_status, PaneFacts, ProgramPlatform, SessionFacts,
};
use ovis_agent_rules::agent_name::free_agent_name;
use ovis_agent_rules::capabilities::{
    herdr_capabilities, herdr_core_capabilities, runtime_identity, RuntimeState,
};
use ovis_agent_rules::claude_code_mode::{
    repl_deliveries, repl_dispatched, repl_output, virtual_call_output,
};
use ovis_agent_rules::codex_steering::{
    agy_steering_pending, codex_steering_pending, interrupt_codex_steering, CodexSteeringContext,
    SteeringError, SteeringIo,
};
use ovis_agent_rules::entries::{assets_root, entry_command, project_safe_command, EntryName};
use ovis_agent_rules::skill_activity::{
    codex_read_call, codex_read_skills, hermes_skill_prompt, invoked_skill, selected_skill,
    skill_document, skill_invocation_prompt, skill_prompt_message,
};
use ovis_agent_rules::tool_output::{trim_output, ToolPart};
use serde::Deserialize;
use serde_json::{json, Map, Value};

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Op {
    Reset,
    ProgramName {
        word: String,
    },
    ReportedAgent {
        app: Option<String>,
    },
    IsCmdProcess {
        #[allow(dead_code)]
        argv: Vec<String>,
    },
    ProcessAgent {
        argv: Vec<String>,
        platform: Option<ProgramPlatform>,
    },
    PaneAgent {
        facts: PaneFacts,
        platform: Option<ProgramPlatform>,
    },
    ReportedStatus {
        state: Option<String>,
    },
    TitleStatus {
        agent: Option<String>,
        title: Option<String>,
    },
    PaneSession {
        agent: Option<String>,
        facts: SessionFacts,
    },
    FreeAgentName {
        kind: String,
        taken: Vec<Option<String>>,
    },
    ReplDispatched {
        text: String,
    },
    ReplOutput {
        text: String,
    },
    ReplDeliveries {
        text: String,
        envelope: bool,
    },
    VirtualCallOutput {
        entry: Value,
    },
    CodexSteeringPending {
        screen: String,
        text: String,
        #[serde(rename = "beforeEnter", default)]
        before_enter: bool,
    },
    AgySteeringPending {
        screen: String,
        text: String,
    },
    InterruptCodexSteering {
        explicit: bool,
        text: String,
        submitted: CodexSteeringContext,
        contexts: Vec<CodexSteeringContext>,
        #[serde(rename = "advanceOnRead", default)]
        advance_on_read: u64,
        #[serde(rename = "advanceOnPress", default)]
        advance_on_press: u64,
        #[serde(rename = "readError", default)]
        read_error: Option<String>,
    },
    SkillDocument {
        path: String,
    },
    SelectedSkill {
        text: String,
    },
    SkillInvocationPrompt {
        text: String,
    },
    SkillPromptMessage {
        value: Value,
    },
    HermesSkillPrompt {
        text: String,
    },
    InvokedSkill {
        name: String,
        input: Map<String, Value>,
    },
    CodexReadSkills {
        value: Value,
    },
    CodexReadCall {
        name: String,
        args: Map<String, Value>,
    },
    AssetsRoot {
        ovis_assets: Option<String>,
        root: String,
    },
    EntryCommand {
        name: EntryName,
        exec_path: String,
        root: String,
        compiled: bool,
    },
    ProjectSafeCommand {
        name: EntryName,
        exec_path: String,
        root: String,
        compiled: bool,
    },
    TrimOutput {
        tool: ToolPart,
        output: String,
        #[serde(rename = "ref")]
        reference: String,
        #[serde(rename = "fullSize")]
        full_size: Option<usize>,
    },
    ServeRuntime {
        which: Option<String>,
    },
    RuntimeIdentity {
        said: Option<Value>,
    },
}

struct ScriptedIo {
    contexts: Vec<CodexSteeringContext>,
    now: u64,
    reads: usize,
    effects: Vec<String>,
    advance_on_read: u64,
    advance_on_press: u64,
    read_error: Option<String>,
}

impl SteeringIo for ScriptedIo {
    type Error = String;

    fn read(&mut self) -> Result<CodexSteeringContext, Self::Error> {
        if let Some(err) = &self.read_error {
            return Err(err.clone());
        }
        self.now += self.advance_on_read;
        let idx = self.reads.min(self.contexts.len().saturating_sub(1));
        self.reads += 1;
        Ok(self.contexts[idx].clone())
    }

    fn press(&mut self, key: &str, deadline: u64) -> Result<(), Self::Error> {
        self.now += self.advance_on_press;
        let fresh = self.now < deadline;
        self.effects.push(if fresh {
            key.to_string()
        } else {
            format!("{key} withheld")
        });
        Ok(())
    }

    fn restarting(&mut self) {
        self.effects.push("restart gate".to_string());
    }

    fn now(&mut self) -> u64 {
        self.now
    }

    fn wait(&mut self, ms: u64) {
        self.now += ms;
    }
}

fn handle(op: Op, runtime_state: &mut RuntimeState) -> Value {
    match op {
        Op::Reset => {
            runtime_state.serve_runtime(None);
            json!({ "ok": true })
        }
        Op::ProgramName { word } => json!(program_name(&word)),
        Op::ReportedAgent { app } => json!(reported_agent(app.as_deref())),
        Op::IsCmdProcess { argv: _ } => json!(false),
        Op::ProcessAgent { argv, platform } => json!(process_agent(&argv, platform)),
        Op::PaneAgent { facts, platform } => json!(pane_agent(&facts, platform)),
        Op::ReportedStatus { state } => json!(reported_status(state.as_deref())),
        Op::TitleStatus { agent, title } => {
            json!(title_status(agent.as_deref(), title.as_deref()))
        }
        Op::PaneSession { agent, facts } => json!(pane_session(agent.as_deref(), &facts)),
        Op::FreeAgentName { kind, taken } => {
            let refs: Vec<Option<&str>> = taken.iter().map(|s| s.as_deref()).collect();
            json!(free_agent_name(&kind, refs))
        }
        Op::ReplDispatched { text } => json!(repl_dispatched(&text)),
        Op::ReplOutput { text } => json!(repl_output(&text)),
        Op::ReplDeliveries { text, envelope } => json!(repl_deliveries(&text, envelope)),
        Op::VirtualCallOutput { entry } => json!(virtual_call_output(&entry)),
        Op::CodexSteeringPending {
            screen,
            text,
            before_enter,
        } => json!(codex_steering_pending(&screen, &text, before_enter)),
        Op::AgySteeringPending { screen, text } => json!(agy_steering_pending(&screen, &text)),
        Op::InterruptCodexSteering {
            explicit,
            text,
            submitted,
            contexts,
            advance_on_read,
            advance_on_press,
            read_error,
        } => {
            let mut io = ScriptedIo {
                contexts,
                now: 0,
                reads: 0,
                effects: Vec::new(),
                advance_on_read,
                advance_on_press,
                read_error,
            };
            match interrupt_codex_steering(explicit, &text, &submitted, &mut io) {
                Ok(outcome) => json!({
                    "outcome": outcome,
                    "error": Value::Null,
                    "effects": io.effects,
                    "reads": io.reads,
                    "elapsed": io.now,
                }),
                Err(SteeringError::Unconfirmed) => json!({
                    "outcome": Value::Null,
                    "error": "unconfirmed",
                    "effects": io.effects,
                    "reads": io.reads,
                    "elapsed": io.now,
                }),
                Err(SteeringError::Io(err)) => json!({
                    "outcome": Value::Null,
                    "error": err,
                    "effects": io.effects,
                    "reads": io.reads,
                    "elapsed": io.now,
                }),
            }
        }
        Op::SkillDocument { path } => json!(skill_document(&path)),
        Op::SelectedSkill { text } => json!(selected_skill(&text)),
        Op::SkillInvocationPrompt { text } => json!(skill_invocation_prompt(&text)),
        Op::SkillPromptMessage { value } => json!(skill_prompt_message(&value)),
        Op::HermesSkillPrompt { text } => json!(hermes_skill_prompt(&text)),
        Op::InvokedSkill { name, input } => json!(invoked_skill(&name, &input)),
        Op::CodexReadSkills { value } => json!(codex_read_skills(&value)),
        Op::CodexReadCall { name, args } => json!(codex_read_call(&name, &args)),
        Op::AssetsRoot { ovis_assets, root } => json!(assets_root(ovis_assets.as_deref(), &root)),
        Op::EntryCommand {
            name,
            exec_path,
            root,
            compiled,
        } => json!(entry_command(name, &exec_path, &root, compiled)),
        Op::ProjectSafeCommand {
            name,
            exec_path,
            root,
            compiled,
        } => json!(project_safe_command(name, &exec_path, &root, compiled)),
        Op::TrimOutput {
            mut tool,
            output,
            reference,
            full_size,
        } => {
            trim_output(&mut tool, &output, &reference, full_size);
            json!(tool)
        }
        Op::ServeRuntime { which } => {
            match which.as_deref() {
                Some("herdr") => runtime_state.serve_runtime(Some(herdr_capabilities())),
                Some("herdr-core") => runtime_state.serve_runtime(Some(herdr_core_capabilities())),
                _ => runtime_state.serve_runtime(None),
            }
            json!(runtime_state.capabilities())
        }
        Op::RuntimeIdentity { said } => json!(runtime_identity(said.as_ref())),
    }
}

fn main() -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());
    let mut runtime_state = RuntimeState::new();

    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let op: Op = match serde_json::from_str(&line) {
            Ok(op) => op,
            Err(err) => {
                writeln!(out, "{}", json!({ "parse_error": err.to_string() }))?;
                out.flush()?;
                continue;
            }
        };
        let result = handle(op, &mut runtime_state);
        writeln!(out, "{result}")?;
        out.flush()?;
    }
    Ok(())
}
