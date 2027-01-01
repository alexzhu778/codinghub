//! Direct Codex executable/script detection and CLI argument inspection
//! (1:1 port of `server/codex-executable.ts`).

use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

/// Interpreter options that run code or load a module: whatever follows is not the script.
const CODE_OPTIONS: &[&str] = &[
    "eval",
    "print",
    "require",
    "import",
    "loader",
    "experimental-loader",
    "input-type",
];

/// Interpreter and shell options that take no value, so the script may follow them directly.
const VALUELESS_OPTIONS: &[&str] = &[
    "",
    "no-warnings",
    "no-deprecation",
    "trace-warnings",
    "trace-deprecation",
    "pending-deprecation",
    "throw-deprecation",
    "enable-source-maps",
    "preserve-symlinks",
    "preserve-symlinks-main",
    "expose-gc",
    "abort-on-uncaught-exception",
    "experimental-strip-types",
    "experimental-transform-types",
    "experimental-vm-modules",
    "experimental-require-module",
    "no-experimental-fetch",
    "harmony",
    "bun",
    "smol",
    "hot",
    "watch",
    "noprofile",
    "norc",
    "posix",
    "login",
];

fn codex_interpreter_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"(?:^|[\\/])(?:node|bun|sh|bash|dash|zsh)(?:\.exe)?$")
            .expect("static codex interpreter regex")
    })
}

fn codex_executable_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"(?i)(?:^|[\\/])codex(?:-(?:x86_64|aarch64)-[a-z0-9_-]+)?(?:\.js|\.exe|\.opencodex-real)?$")
            .expect("static codex executable regex")
    })
}

/// Returns `true` if `executable` is a supported interpreter or shell (`node`, `bun`, `sh`, `bash`, `dash`, `zsh`).
#[must_use]
pub fn is_codex_interpreter(executable: &str) -> bool {
    codex_interpreter_re().is_match(executable)
}

/// Returns `true` if `argv` invokes Codex directly or via a supported interpreter.
#[must_use]
pub fn is_codex_executable(argv: &[String]) -> bool {
    codex_args_at(argv).is_some()
}

/// Returns the index where Codex's own arguments start in `argv`, or `None` if `argv` does not run Codex.
#[must_use]
pub fn codex_args_at(argv: &[String]) -> Option<usize> {
    let executable = argv.first().map(String::as_str).unwrap_or("");
    if codex_executable_re().is_match(executable) {
        return Some(1);
    }
    if !is_codex_interpreter(executable) {
        return None;
    }
    let mut script = 1usize;
    while let Some(option) = argv.get(script) {
        if !option.starts_with("--") {
            break;
        }
        let rest = &option[2..];
        let (name, has_eq) = match rest.find('=') {
            Some(eq) => (&rest[..eq], true),
            None => (rest, false),
        };
        if CODE_OPTIONS.contains(&name) {
            return None;
        }
        if !has_eq && !VALUELESS_OPTIONS.contains(&name) {
            return None;
        }
        script += 1;
    }
    let target = argv.get(script).map(String::as_str).unwrap_or("");
    if codex_executable_re().is_match(target) {
        Some(script + 1)
    } else {
        None
    }
}

/// Returns the value of a long option `name` before `--`, or `None` if absent.
#[must_use]
pub fn option_value(argv: &[String], name: &str) -> Option<String> {
    let prefix = format!("{name}=");
    for (index, arg) in argv.iter().enumerate() {
        if arg == "--" {
            return None;
        }
        if arg == name {
            return argv.get(index + 1).cloned();
        }
        if let Some(val) = arg.strip_prefix(&prefix) {
            return Some(val.to_string());
        }
    }
    None
}

/// Returns the `--listen` socket address if `argv` runs `codex app-server`.
#[must_use]
pub fn codex_app_server_socket(argv: &[String]) -> Option<String> {
    let exe = argv.first().map(String::as_str).unwrap_or("");
    if !codex_executable_re().is_match(exe) {
        return None;
    }
    let end = argv.iter().position(|a| a == "--").unwrap_or(argv.len());
    if argv[..end].iter().any(|a| a == "app-server") {
        option_value(argv, "--listen")
    } else {
        None
    }
}

/// Conversation mode inferred from a Codex process's `argv`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CodexConversationMode {
    Local,
    Remote,
    Rejected,
    Unavailable,
}

/// Classifies a Codex process's conversation mode from `argv`.
#[must_use]
pub fn codex_conversation_mode(argv: Option<&[String]>) -> CodexConversationMode {
    let Some(args) = argv else {
        return CodexConversationMode::Unavailable;
    };
    if args.is_empty() {
        return CodexConversationMode::Unavailable;
    }
    if !is_codex_executable(args) {
        return CodexConversationMode::Rejected;
    }
    let end = args.iter().position(|a| a == "--");
    let has_remote = args.iter().enumerate().any(|(index, word)| {
        end.is_none_or(|e| index < e) && (word == "--remote" || word.starts_with("--remote="))
    });
    if has_remote {
        CodexConversationMode::Remote
    } else {
        CodexConversationMode::Local
    }
}
