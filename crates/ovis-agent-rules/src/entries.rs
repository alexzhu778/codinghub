use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::posix_path::{posix_dirname, posix_join};

pub const DESKTOP_OWNER_ARGUMENT: &str = "--desktop-owner-fd";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EntryName {
    #[serde(rename = "serve")]
    Serve,
    #[serde(rename = "managed")]
    Managed,
    #[serde(rename = "supervisor")]
    Supervisor,
    #[serde(rename = "launch-plan")]
    LaunchPlan,
    #[serde(rename = "remote")]
    Remote,
    #[serde(rename = "machine")]
    Machine,
    #[serde(rename = "plugin")]
    Plugin,
    #[serde(rename = "askpass")]
    Askpass,
    #[serde(rename = "windows-launch")]
    WindowsLaunch,
    #[serde(rename = "browser-cdp")]
    BrowserCdp,
    #[serde(rename = "agent-mcp")]
    AgentMcp,
    #[serde(rename = "approval-hook")]
    ApprovalHook,
    #[serde(rename = "tui")]
    Tui,
}

impl EntryName {
    pub const ALL: &'static [EntryName] = &[
        EntryName::Serve,
        EntryName::Managed,
        EntryName::Supervisor,
        EntryName::LaunchPlan,
        EntryName::Remote,
        EntryName::Machine,
        EntryName::Plugin,
        EntryName::Askpass,
        EntryName::WindowsLaunch,
        EntryName::BrowserCdp,
        EntryName::AgentMcp,
        EntryName::ApprovalHook,
        EntryName::Tui,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            EntryName::Serve => "serve",
            EntryName::Managed => "managed",
            EntryName::Supervisor => "supervisor",
            EntryName::LaunchPlan => "launch-plan",
            EntryName::Remote => "remote",
            EntryName::Machine => "machine",
            EntryName::Plugin => "plugin",
            EntryName::Askpass => "askpass",
            EntryName::WindowsLaunch => "windows-launch",
            EntryName::BrowserCdp => "browser-cdp",
            EntryName::AgentMcp => "agent-mcp",
            EntryName::ApprovalHook => "approval-hook",
            EntryName::Tui => "tui",
        }
    }

    pub const fn file_path(self) -> &'static str {
        match self {
            EntryName::Serve => "server/index.ts",
            EntryName::Managed => "server/managed.ts",
            EntryName::Supervisor => "server/supervisor.ts",
            EntryName::LaunchPlan => "server/launch-plan.ts",
            EntryName::Remote => "server/remote-entry.ts",
            EntryName::Machine => "server/herdr-core/machine-entry.ts",
            EntryName::Plugin => "scripts/plugin.ts",
            EntryName::Askpass => "server/ssh-askpass.ts",
            EntryName::WindowsLaunch => "server/windows-launch.ts",
            EntryName::BrowserCdp => "server/browser-cdp.ts",
            EntryName::AgentMcp => "server/agent-tools/mcp.ts",
            EntryName::ApprovalHook => "server/approvals/relay.ts",
            EntryName::Tui => "tui/main.ts",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|entry| entry.as_str() == name)
    }

    /// Entries that handle `-h` and `--help` themselves (or treat them as positional prompts).
    pub const fn handles_own_help(self) -> bool {
        matches!(
            self,
            EntryName::Askpass | EntryName::Plugin | EntryName::Remote | EntryName::Tui
        )
    }
}

/// Returns the ordered table of `(entry_name, relative_file_path)` matching `ENTRIES` in `entries.ts`.
pub fn entries_table() -> IndexMap<&'static str, &'static str> {
    let mut map = IndexMap::with_capacity(EntryName::ALL.len());
    for &entry in EntryName::ALL {
        map.insert(entry.as_str(), entry.file_path());
    }
    map
}

/// Checks whether a module path indicates a compiled Bun binary (`/$bunfs/` or `X:\~BUN\` / `X:/~BUN/`).
pub fn is_compiled_path(module_path: &str) -> bool {
    if module_path.starts_with("/$bunfs/") {
        return true;
    }
    let bytes = module_path.as_bytes();
    if bytes.len() >= 8
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
        && &bytes[3..7] == b"~BUN"
        && (bytes[7] == b'\\' || bytes[7] == b'/')
    {
        return true;
    }
    false
}

/// Computes `serverRoot(compiled)` given the executable path and source module directory.
pub fn server_root(compiled: bool, exec_path: &str, module_dir: &str) -> String {
    if compiled {
        posix_dirname(exec_path).to_string()
    } else {
        posix_join(&[module_dir, ".."])
    }
}

/// Computes `assetsRoot(env, root)`: returns `OVIS_ASSETS` when non-empty, otherwise `root`.
pub fn assets_root(ovis_assets: Option<&str>, root: &str) -> String {
    match ovis_assets {
        Some(value) if !value.is_empty() => value.to_string(),
        _ => root.to_string(),
    }
}

/// Returns the `BUN_ENV` overlay (`{ "BUN_BE_BUN": "1" }` when compiled, empty otherwise).
pub fn bun_env(compiled: bool) -> IndexMap<String, String> {
    let mut env = IndexMap::new();
    if compiled {
        env.insert("BUN_BE_BUN".to_string(), "1".to_string());
    }
    env
}

/// Computes `entryCommand(name, root, compiled)` as `[exec_path, target]`.
pub fn entry_command(name: EntryName, exec_path: &str, root: &str, compiled: bool) -> [String; 2] {
    let target = if compiled {
        name.as_str().to_string()
    } else {
        posix_join(&[root, name.file_path()])
    };
    [exec_path.to_string(), target]
}

/// Computes `projectSafeCommand(name, root, compiled)`.
pub fn project_safe_command(
    name: EntryName,
    exec_path: &str,
    root: &str,
    compiled: bool,
) -> Vec<String> {
    let [bun, entry] = entry_command(name, exec_path, root, compiled);
    if compiled {
        vec![bun, entry]
    } else {
        vec![
            bun,
            format!("--config={}", posix_join(&[root, "bunfig.toml"])),
            "--no-env-file".to_string(),
            entry,
        ]
    }
}

/// Pure Windows scheduled task launcher action (`windows-herdr-start.ts` `launcherAction`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LauncherAction {
    pub bun: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
}

pub fn launcher_action(exec_path: &str, root: &str, compiled: bool) -> LauncherAction {
    let [bun, entry] = entry_command(EntryName::WindowsLaunch, exec_path, root, compiled);
    if compiled {
        LauncherAction {
            bun,
            prefix: Some(format!("{entry} ")),
        }
    } else {
        LauncherAction { bun, prefix: None }
    }
}

/// Formats the `ovis-server` usage string matching `server/main.ts`.
pub fn usage_line() -> String {
    let names: Vec<&str> = EntryName::ALL.iter().map(|e| e.as_str()).collect();
    format!("usage: ovis-server <{}> [arguments]", names.join("|"))
}

/// Returns the first unknown argument passed to `ovis-server serve`, if any
/// (matching `server/account/local-confirm.ts` `unknownServeArgument`).
pub fn unknown_serve_argument(args: &[String]) -> Option<&str> {
    let mut index = 0usize;
    while index < args.len() {
        let argument = args[index].as_str();
        if argument
            .strip_prefix(DESKTOP_OWNER_ARGUMENT)
            .is_some_and(|rest| rest.starts_with('='))
        {
            index += 1;
            continue;
        }
        if argument == DESKTOP_OWNER_ARGUMENT {
            if args
                .get(index + 1)
                .is_some_and(|next| !next.is_empty() && next.bytes().all(|b| b.is_ascii_digit()))
            {
                index += 1;
            }
            index += 1;
            continue;
        }
        return Some(argument);
    }
    None
}

/// Pure representation of `server/main.ts` CLI dispatch outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EntryDispatch {
    Exit {
        code: i32,
        stdout: String,
        stderr: String,
    },
    Run {
        entry: EntryName,
        args: Vec<String>,
    },
}

fn is_help_flag(arg: &str) -> bool {
    arg == "-h" || arg == "--help"
}

/// Resolves `ovis-server <entry> [args...]` dispatch purely without spawning processes.
pub fn resolve_entry_invocation(args: &[String]) -> EntryDispatch {
    let usage = usage_line();
    let Some(name) = args.first() else {
        return EntryDispatch::Exit {
            code: 2,
            stdout: String::new(),
            stderr: format!("{usage}\n"),
        };
    };
    let Some(entry) = EntryName::from_name(name) else {
        return EntryDispatch::Exit {
            code: 2,
            stdout: String::new(),
            stderr: format!("{usage}\n"),
        };
    };
    let rest = &args[1..];
    let wants_help = if entry == EntryName::Serve {
        rest.iter().any(|arg| is_help_flag(arg))
    } else {
        rest.first().is_some_and(|arg| is_help_flag(arg))
    };
    if !entry.handles_own_help() && wants_help {
        return EntryDispatch::Exit {
            code: 0,
            stdout: format!("{usage}\n"),
            stderr: String::new(),
        };
    }
    if entry == EntryName::Serve {
        if let Some(unknown) = unknown_serve_argument(rest) {
            return EntryDispatch::Exit {
                code: 2,
                stdout: String::new(),
                stderr: format!("ovis-server serve: unknown argument {unknown}\n{usage}\n"),
            };
        }
    }
    EntryDispatch::Run {
        entry,
        args: rest.to_vec(),
    }
}
