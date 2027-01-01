//! Port of `server/approvals/omp.ts`.
//!
//! omp approval adapter: version gating (18.14.0+ on majors 18/19),
//! CLI flag refusal (`--no-tools`, `--trusted-extension`), dialog decision
//! mapping, extension JS glue, and bash call-tracking / prompt-matching helpers.

use std::sync::OnceLock;

use indexmap::IndexMap;
use regex::Regex;

use crate::extension::{ExtensionApprovalAdapter, extension_approvals};
use crate::js_blank::is_js_blank;
use crate::types::{ApprovalDecision, ApprovalRequest, meets_min_version};

/// Minimum omp version supported by the approval hook extension.
pub const OMP_HOOK_MIN_VERSION: &str = "18.14.0";

/// Dialog option labels that map to hub decisions.
pub const APPROVE_LABEL: &str = "Approve";
pub const DENY_LABEL: &str = "Deny";

/// Maximum number of pending `bash` calls remembered between `tool_call` and approval.
pub const CALLS_MAX: usize = 64;

/// Major versions measured for the omp approval hook.
pub const OMP_HOOK_MAJORS: [&str; 2] = ["18", "19"];

/// Exact JavaScript glue embedded into omp's approval extension.
///
/// Byte-for-byte identical to `GLUE` in `server/approvals/omp.ts`.
pub const OMP_GLUE: &str = r##"
const CALLS_MAX = 64;

/** The request of a call seen whose approval prompt this is, exactly, or null (see the adapter's header). */
function heldRequest(prompt, calls) {
  if (typeof prompt?.full !== "string" || prompt.grants?.length || /\[…\d+ch elided…\]$/.test(prompt.full)) return null;
  for (const command of calls.values()) {
    const details = "\nCommand: " + command;
    if (!prompt.full.endsWith(details)) continue;
    const head = /^Allow tool: bash(?:\nReason: ([^\n]*))?$/.exec(prompt.full.slice(0, -details.length));
    if (head !== null) return { tool: "bash", command, description: head[1]?.trim() ? head[1] : null };
  }
  return null;
}

export default function ovisApprovals(pi) {
  const on = createListener(pi);
  const calls = new Map();
  const wrapped = new WeakSet();
  pi.on("tool_call", (event) => {
    const command = event?.input?.command;
    if (event?.toolName !== "bash" || typeof command !== "string" || command.trim() === "") return undefined;
    calls.set(event.toolCallId, command);
    if (calls.size > CALLS_MAX) calls.delete(calls.keys().next().value);
    return undefined;
  });
  const done = (event) => { calls.delete(event?.toolCallId); };
  pi.on("tool_approval_resolved", done);
  pi.on("tool_result", done);
  // omp rebinds the extension to its subagents, including depth-zero clones, under the same launch key.
  const reportContext = (event, ctx) => { if (ctx?.agent?.kind === "main") tellContext(event, ctx); };
  on("agent_end", reportContext);
  on("session_compact", reportContext);
  on("session_switch", reportContext);
  on("session_start", (event, ctx) => {
    reportContext(event, ctx);
    const ui = ctx?.ui;
    // omp's terminal UI only: in its RPC mode the dialogs are the RPC client's
    if (ctx?.mode !== "tui" || !ctx.hasUI || typeof ui?.approve !== "function" || wrapped.has(ui)) return;
    wrapped.add(ui);
    const approve = ui.approve.bind(ui);
    // answered when every approval asked before it is, the hub's or not (each takes its place in omp's queue): the turn
    // of the next one
    let asked = Promise.resolve();
    ui.approve = async (prompt, opts) => {
      const request = heldRequest(prompt, calls);
      const before = asked;
      let answered;
      const mine = new Promise((resolve) => { answered = resolve; });
      asked = before.then(() => mine);
      if (request === null) return approve(prompt, opts).finally(answered);
      const closing = new AbortController();
      const signal = opts?.signal ? AbortSignal.any([closing.signal, opts.signal]) : closing.signal;
      try {
        return await Promise.race([
          approve(prompt, { ...opts, signal }),
          before.then(() => hubDecision(request, signal)).then((decision) => decision === "allow" ? "once" : "deny"),
        ]);
      } finally {
        closing.abort();
        answered();
      }
    };
  });
  attachDeltaStream(on, (_event, ctx) => ctx?.agent?.kind === "main" && (ctx?.mode === undefined || ctx.mode === "tui"));
}
"##;

/// Maps an omp approval dialog label to a hub decision (`Approve` / `Deny`).
#[must_use]
pub fn omp_decision(label: &str) -> Option<ApprovalDecision> {
    if label == APPROVE_LABEL {
        Some(ApprovalDecision::Allow)
    } else if label == DENY_LABEL {
        Some(ApprovalDecision::Deny)
    } else {
        None
    }
}

/// Returns `true` if `version` is omp 18.14.0+ on major 18 or 19.
#[must_use]
pub fn omp_supports(version: &str) -> bool {
    let major = version.split('.').next().unwrap_or("");
    meets_min_version(version, OMP_HOOK_MIN_VERSION) && OMP_HOOK_MAJORS.contains(&major)
}

/// Returns `true` if omp's own flags (before any `--`) refuse extensions
/// (`--no-tools`, `--no-tools=...`, `--trusted-extension`, `--trusted-extension=...`).
#[must_use]
pub fn refuses_extensions(args: Option<&[String]>) -> bool {
    let Some(list) = args else {
        return false;
    };
    let end = list
        .iter()
        .position(|arg| arg == "--")
        .unwrap_or(list.len());
    list[..end].iter().any(|arg| {
        arg == "--no-tools"
            || arg.starts_with("--no-tools=")
            || arg == "--trusted-extension"
            || arg.starts_with("--trusted-extension=")
    })
}

/// Returns the omp approval adapter matching `omp.ts::ompApprovals`.
#[must_use]
pub const fn omp_approvals() -> ExtensionApprovalAdapter {
    extension_approvals("omp", omp_supports, OMP_GLUE)
        .with_refuses(refuses_extensions)
        .with_decision(omp_decision)
        .with_context()
}

/// Returns `true` when omp's delta stream gate allows forwarding events.
#[must_use]
pub fn omp_is_main_stream(agent_kind: Option<&str>, mode: Option<&str>) -> bool {
    agent_kind == Some("main") && (mode.is_none() || mode == Some("tui"))
}

/// Returns `true` when omp's context reporter should forward context usage.
#[must_use]
pub fn omp_reports_context(agent_kind: Option<&str>) -> bool {
    agent_kind == Some("main")
}

/// Pure-Rust model of omp's extension `calls` map and `heldRequest()` matcher.
#[derive(Debug, Default)]
pub struct OmpCallTracker {
    calls: IndexMap<String, String>,
}

fn elided_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"\[…\d+ch elided…\]$").expect("valid static regex")
    })
}

fn head_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"^Allow tool: bash(?:\nReason: ([^\n]*))?$").expect("valid static regex")
    })
}

impl OmpCallTracker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a `tool_call` event (`bash` calls with non-blank commands only).
    pub fn on_tool_call(&mut self, tool_name: &str, tool_call_id: &str, command: Option<&str>) {
        if tool_name != "bash" {
            return;
        }
        let Some(cmd) = command else {
            return;
        };
        if is_js_blank(cmd) {
            return;
        }
        self.calls.insert(tool_call_id.to_owned(), cmd.to_owned());
        if self.calls.len() > CALLS_MAX {
            self.calls.shift_remove_index(0);
        }
    }

    /// Removes a tracked call on `tool_approval_resolved` or `tool_result`.
    pub fn on_done(&mut self, tool_call_id: &str) {
        self.calls.shift_remove(tool_call_id);
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.calls.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.calls.is_empty()
    }

    /// Mirrors `heldRequest(prompt, calls)` from `OMP_GLUE`.
    #[must_use]
    pub fn held_request(
        &self,
        prompt_full: Option<&str>,
        has_grants: bool,
    ) -> Option<ApprovalRequest> {
        let full = prompt_full?;
        if has_grants || elided_regex().is_match(full) {
            return None;
        }
        for command in self.calls.values() {
            let details = format!("\nCommand: {command}");
            if let Some(prefix) = full.strip_suffix(&details)
                && let Some(caps) = head_regex().captures(prefix)
            {
                let description = caps
                    .get(1)
                    .map(|m| m.as_str())
                    .filter(|reason| !is_js_blank(reason))
                    .map(str::to_owned);
                return Some(ApprovalRequest {
                    command: command.clone(),
                    description,
                });
            }
        }
        None
    }
}
