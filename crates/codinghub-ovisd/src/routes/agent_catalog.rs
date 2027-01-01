//! `GET /api/agent-catalog` — read-only local agent CLI detection.
//!
//! The response shape mirrors `web/shared/agent-catalog.ts` (`AgentCatalogResponse`):
//! `{ "platform": "macos" | "linux" | "windows" | null, "agents": AgentCatalogRow[] }`.
//! Detection never executes, installs or writes anything; it only checks filesystem
//! executability under `PATH` and the installer directories (`~/.local/bin`, ...).

use crate::routes::{blocking_error_response, json_utf8_with_headers};
use crate::state::AppState;
use axum::extract::{Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::Response;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

const USAGE_PROVIDER_IDS: &[&str] = &[
    "claude",
    "codex",
    "cursor",
    "copilot",
    "grok",
    "antigravity",
    "opencode",
    "devin",
    "kimi",
];
const LEGACY_USAGE_PROVIDER_IDS: &[&str] = &[
    "claude",
    "codex",
    "cursor",
    "copilot",
    "grok",
    "antigravity",
    "opencode",
];

const VERSION_ARGS: &[&str] = &["--version"];
const NO_INSTALL_FOR_OS: &str = "CodingHub has no install commands for this operating system.";

const LOCAL_BIN_MAC_LINUX: &[(&str, &[&str])] =
    &[("macos", &["~/.local/bin"]), ("linux", &["~/.local/bin"])];

#[derive(Debug, Deserialize)]
pub struct AgentCatalogQuery {
    pub providers: Option<String>,
    #[serde(default)]
    pub recheck: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct DetectionEnv {
    path_env: String,
    home: Option<String>,
    local_appdata: Option<String>,
}

impl DetectionEnv {
    fn from_process_env() -> Self {
        Self {
            path_env: std::env::var("PATH").unwrap_or_default(),
            home: std::env::var("HOME").ok().filter(|h| !h.is_empty()),
            local_appdata: std::env::var("LOCALAPPDATA")
                .ok()
                .filter(|h| !h.is_empty()),
        }
    }
}

#[derive(Clone)]
struct DetectSpec {
    binaries: &'static [&'static str],
    needs: &'static [&'static str],
    version_args: &'static [&'static str],
    version_timeout_ms: Option<u64>,
    unreliable_on: &'static [(&'static str, &'static str)],
    install_dirs: &'static [(&'static str, &'static [&'static str])],
}

#[derive(Clone)]
struct SignInSpec {
    provider: Option<&'static str>,
    command: Option<&'static [&'static str]>,
    in_agent: Option<&'static str>,
    api_keys: &'static [&'static str],
    required: bool,
}

#[derive(Clone)]
struct EntryInstall {
    macos: Option<Value>,
    linux: Option<Value>,
    windows: Option<Value>,
}

#[derive(Clone)]
struct NoInstall {
    macos: Option<&'static str>,
    linux: Option<&'static str>,
    windows: Option<&'static str>,
}

#[derive(Clone)]
struct CatalogEntry {
    id: &'static str,
    name: &'static str,
    vendor: &'static str,
    kind: &'static str,
    description: &'static str,
    install: EntryInstall,
    no_install: NoInstall,
    url_prefixes: &'static [&'static str],
    packages: &'static [&'static str],
    sources: &'static [(&'static str, &'static str)],
    detect: DetectSpec,
    sign_in: Option<SignInSpec>,
    after_install: &'static [&'static str],
    min_version: Option<(&'static str, &'static str)>,
}

fn req(tool: &str) -> Value {
    json!({ "tool": tool })
}

fn req_min(tool: &str, min: &str) -> Value {
    json!({ "tool": tool, "min": min })
}

fn method(
    shell: &str,
    command: &str,
    requires: Vec<Value>,
    admin: bool,
    known_issues: Vec<&str>,
) -> Value {
    json!({
        "shell": shell,
        "command": command,
        "requires": requires,
        "admin": admin,
        "known_issues": known_issues,
        "tested": [],
    })
}

fn m(shell: &str, command: &str, requires: Vec<Value>) -> Value {
    method(shell, command, requires, false, vec![])
}

fn m_issues(shell: &str, command: &str, requires: Vec<Value>, known_issues: Vec<&str>) -> Value {
    method(shell, command, requires, false, known_issues)
}

fn m_admin(shell: &str, command: &str, requires: Vec<Value>, known_issues: Vec<&str>) -> Value {
    method(shell, command, requires, true, known_issues)
}

fn only(primary: Value, alternatives: Vec<Value>) -> Value {
    json!({ "primary": primary, "alternatives": alternatives })
}

fn curl_bash() -> Vec<Value> {
    vec![req("curl"), req("bash")]
}

fn curl_sh() -> Vec<Value> {
    vec![req("curl"), req("sh")]
}

fn powershell_req() -> Vec<Value> {
    vec![req("powershell")]
}

fn node_npm() -> Vec<Value> {
    vec![req("node"), req("npm")]
}

fn gemini_node() -> Vec<Value> {
    vec![req_min("node", "20.0.0"), req("npm")]
}

fn detect(
    binaries: &'static [&'static str],
    needs: &'static [&'static str],
    version_timeout_ms: Option<u64>,
    unreliable_on: &'static [(&'static str, &'static str)],
    install_dirs: &'static [(&'static str, &'static [&'static str])],
) -> DetectSpec {
    DetectSpec {
        binaries,
        needs,
        version_args: VERSION_ARGS,
        version_timeout_ms,
        unreliable_on,
        install_dirs,
    }
}

fn sign_in(
    provider: Option<&'static str>,
    command: Option<&'static [&'static str]>,
    in_agent: Option<&'static str>,
    api_keys: &'static [&'static str],
    required: bool,
) -> Option<SignInSpec> {
    Some(SignInSpec {
        provider,
        command,
        in_agent,
        api_keys,
        required,
    })
}

const DEVIN_LOGIN: &str = "Ends by starting its own sign-in (devin setup): with no browser it stops at \"Login canceled\" and exits 1, or waits until you press Ctrl+C. Devin is installed either way: sign in afterwards with devin auth login.";
const OMP_BUN: &str = "Stops when an older Bun (before 1.4.4) is on PATH, as CodingHub's own installer may have put there: run bun upgrade first.";
const PI_NODE: &str = "Needs Node.js 22.19 or later: without it, it asks in the terminal whether to install it, and without a terminal it stops.";
const PI_NODE_SUDO: &str = "Needs Node.js 22.19 or later: without it, it asks in the terminal whether to install it (which may ask for sudo), and without a terminal it stops.";
const DSH_PNPM: &str = "dsh-tui sets up its dsh profile with pnpm on its first start: without pnpm it stops there. Install it first: npm install -g pnpm.";
const DSH_WINDOWS: &str = "CodingHub cannot start DeepSeek Harness on Windows yet, so it neither installs it nor offers it there.";
const DSH_VERSIONS: &str = "dsh 0.2.1-rc.5 refuses dsh-tui 0.17.0 as an untested pair on its first start (\"nothing was installed\"). To accept that risk, run the command dsh prints, dsh plugin --profile dsh-tui allow-version @deepseek-harness-tui/dsh-tui@0.17.0 --dsh-version 0.2.1-rc.5 --accept-risk, then start dsh-tui again.";

fn catalog_entries() -> Vec<CatalogEntry> {
    vec![
        CatalogEntry {
            id: "claude",
            name: "Claude Code",
            vendor: "Anthropic",
            kind: "harness",
            description: "Anthropic's coding agent: reads your code, edits files and runs commands.",
            install: EntryInstall {
                macos: Some(only(
                    m("posix", "curl -fsSL https://claude.ai/install.sh | bash", curl_bash()),
                    vec![m("posix", "brew install --cask claude-code", vec![req("brew")])],
                )),
                linux: Some(only(
                    m("posix", "curl -fsSL https://claude.ai/install.sh | bash", curl_bash()),
                    vec![m("posix", "brew install --cask claude-code", vec![req("brew")])],
                )),
                windows: Some(only(
                    m_issues(
                        "powershell",
                        "irm https://claude.ai/install.ps1 | iex",
                        powershell_req(),
                        vec!["Without Git for Windows, Claude Code uses PowerShell instead of Bash for its commands."],
                    ),
                    vec![
                        m(
                            "cmd",
                            "curl -fsSL https://claude.ai/install.cmd -o install.cmd && install.cmd && del install.cmd",
                            vec![req("curl")],
                        ),
                        m(
                            "powershell",
                            "winget install Anthropic.ClaudeCode",
                            vec![req("winget")],
                        ),
                    ],
                )),
            },
            no_install: NoInstall { macos: None, linux: None, windows: None },
            url_prefixes: &[
                "https://claude.ai/install.sh",
                "https://claude.ai/install.ps1",
                "https://claude.ai/install.cmd",
            ],
            packages: &["brew:claude-code", "winget:Anthropic.ClaudeCode"],
            sources: &[("https://code.claude.com/docs/en/quickstart", "2026-10-29")],
            detect: detect(
                &["claude"],
                &[],
                None,
                &[],
                &[
                    ("macos", &["~/.local/bin"]),
                    ("linux", &["~/.local/bin"]),
                    ("windows", &["%USERPROFILE%/.local/bin"]),
                ],
            ),
            sign_in: sign_in(
                Some("claude"),
                Some(&["claude", "auth", "login"]),
                Some("/login"),
                &["ANTHROPIC_API_KEY"],
                true,
            ),
            after_install: &["Open a new terminal before running it: the installer adds it to PATH for new shells."],
            min_version: Some(("2.1.284", "Ultracode in New workspace")),
        },
        CatalogEntry {
            id: "codex",
            name: "Codex",
            vendor: "OpenAI",
            kind: "harness",
            description: "OpenAI's coding agent for the terminal.",
            install: EntryInstall {
                macos: Some(only(
                    m("posix", "curl -fsSL https://chatgpt.com/codex/install.sh | sh", curl_sh()),
                    vec![
                        m("posix", "npm install -g @openai/codex", node_npm()),
                        m("posix", "brew install --cask codex", vec![req("brew")]),
                    ],
                )),
                linux: Some(only(
                    m("posix", "curl -fsSL https://chatgpt.com/codex/install.sh | sh", curl_sh()),
                    vec![m("posix", "npm install -g @openai/codex", node_npm())],
                )),
                windows: Some(only(
                    m(
                        "powershell",
                        "powershell -ExecutionPolicy ByPass -c \"irm https://chatgpt.com/codex/install.ps1 | iex\"",
                        powershell_req(),
                    ),
                    vec![m("powershell", "npm install -g @openai/codex", node_npm())],
                )),
            },
            no_install: NoInstall { macos: None, linux: None, windows: None },
            url_prefixes: &[
                "https://chatgpt.com/codex/install.sh",
                "https://chatgpt.com/codex/install.ps1",
            ],
            packages: &["npm:@openai/codex", "brew:codex"],
            sources: &[("https://developers.openai.com/codex/cli", "2026-10-29")],
            detect: detect(
                &["codex"],
                &[],
                None,
                &[],
                &[
                    ("macos", &["~/.local/bin"]),
                    ("linux", &["~/.local/bin"]),
                    ("windows", &["%LOCALAPPDATA%/Programs/OpenAI/Codex/bin"]),
                ],
            ),
            sign_in: sign_in(Some("codex"), Some(&["codex", "login"]), None, &[], true),
            after_install: &[],
            min_version: Some(("0.157.0", "skills in the composer menu, read from Codex's app-server")),
        },
        CatalogEntry {
            id: "copilot",
            name: "GitHub Copilot",
            vendor: "GitHub",
            kind: "harness",
            description: "GitHub Copilot's coding agent in the terminal, with your Copilot plan.",
            install: EntryInstall {
                macos: Some(only(
                    m_issues(
                        "posix",
                        "curl -fsSL https://gh.io/copilot-install | bash",
                        curl_bash(),
                        vec!["Run as root it installs to /usr/local/bin; otherwise to ~/.local/bin, which must be on PATH."],
                    ),
                    vec![
                        m("posix", "brew install copilot-cli", vec![req("brew")]),
                        m("posix", "npm install -g @github/copilot", node_npm()),
                    ],
                )),
                linux: Some(only(
                    m_issues(
                        "posix",
                        "curl -fsSL https://gh.io/copilot-install | bash",
                        curl_bash(),
                        vec!["Run as root it installs to /usr/local/bin; otherwise to ~/.local/bin, which must be on PATH."],
                    ),
                    vec![
                        m("posix", "brew install copilot-cli", vec![req("brew")]),
                        m("posix", "npm install -g @github/copilot", node_npm()),
                    ],
                )),
                windows: Some(only(
                    m(
                        "powershell",
                        "winget install GitHub.Copilot",
                        vec![req("winget"), req_min("powershell", "6")],
                    ),
                    vec![m("powershell", "npm install -g @github/copilot", node_npm())],
                )),
            },
            no_install: NoInstall { macos: None, linux: None, windows: None },
            url_prefixes: &["https://gh.io/copilot-install"],
            packages: &[
                "brew:copilot-cli",
                "npm:@github/copilot",
                "winget:GitHub.Copilot",
            ],
            sources: &[(
                "https://github.com/github/copilot-cli/blob/84ee80ea6490ce02d6000439356a609fcefbb9ae/README.md",
                "2026-10-29",
            )],
            detect: detect(&["copilot"], &[], None, &[], LOCAL_BIN_MAC_LINUX),
            sign_in: sign_in(
                Some("copilot"),
                Some(&["copilot", "login"]),
                Some("/login"),
                &["GH_TOKEN", "GITHUB_TOKEN"],
                true,
            ),
            after_install: &["Needs an active GitHub Copilot plan."],
            min_version: None,
        },
        CatalogEntry {
            id: "opencode",
            name: "OpenCode",
            vendor: "Anomaly (SST)",
            kind: "harness",
            description: "Open-source coding agent that works with many model providers.",
            install: EntryInstall {
                macos: Some(only(
                    m("posix", "curl -fsSL https://opencode.ai/v2/install | bash", curl_bash()),
                    vec![
                        m("posix", "brew install anomalyco/tap/opencode-v2", vec![req("brew")]),
                        m("posix", "npm i -g @opencode/cli@latest", node_npm()),
                    ],
                )),
                linux: Some(only(
                    m("posix", "curl -fsSL https://opencode.ai/v2/install | bash", curl_bash()),
                    vec![
                        m("posix", "brew install anomalyco/tap/opencode-v2", vec![req("brew")]),
                        m("posix", "npm i -g @opencode/cli@latest", node_npm()),
                    ],
                )),
                windows: Some(only(
                    m("powershell", "npm i -g @opencode/cli@latest", node_npm()),
                    vec![],
                )),
            },
            no_install: NoInstall { macos: None, linux: None, windows: None },
            url_prefixes: &["https://opencode.ai/v2/install"],
            packages: &["brew:anomalyco/tap/opencode-v2", "npm:@opencode/cli"],
            sources: &[
                (
                    "https://github.com/anomalyco/opencode/blob/f023f7c36c090260a49c6e4da0ff69cbbd10c168/README.md",
                    "2026-10-29",
                ),
                ("https://opencode.ai/docs/cli/", "2026-10-29"),
            ],
            detect: detect(
                &["opencode"],
                &[],
                None,
                &[],
                &[("macos", &["~/.opencode/bin"]), ("linux", &["~/.opencode/bin"])],
            ),
            sign_in: sign_in(
                Some("opencode"),
                Some(&["opencode", "auth", "login"]),
                None,
                &[],
                false,
            ),
            after_install: &[
                "OpenCode 1 and 2 are both run as opencode: installing 2 replaces 1.",
                "Its installer for macOS and Linux puts ~/.opencode/bin first on PATH in your shell's startup file (~/.bashrc, ~/.zshrc): an opencode command of your own elsewhere (a wrapper in ~/.local/bin) is no longer the one that runs.",
            ],
            min_version: Some(("2.0.0", "answering its questions from Chat")),
        },
        CatalogEntry {
            id: "devin",
            name: "Devin CLI",
            vendor: "Cognition",
            kind: "harness",
            description: "Cognition's Devin, working in your local terminal.",
            install: EntryInstall {
                macos: Some(only(
                    m_issues(
                        "posix",
                        "curl -fsSL https://cli.devin.ai/install.sh | bash",
                        curl_bash(),
                        vec![DEVIN_LOGIN],
                    ),
                    vec![m("posix", "brew install --cask devin-cli", vec![req("brew")])],
                )),
                linux: Some(only(
                    m_issues(
                        "posix",
                        "curl -fsSL https://cli.devin.ai/install.sh | bash",
                        curl_bash(),
                        vec![DEVIN_LOGIN],
                    ),
                    vec![],
                )),
                windows: Some(only(
                    m(
                        "powershell",
                        "irm https://static.devin.ai/cli/setup.ps1 | iex",
                        powershell_req(),
                    ),
                    vec![],
                )),
            },
            no_install: NoInstall { macos: None, linux: None, windows: None },
            url_prefixes: &[
                "https://cli.devin.ai/install.sh",
                "https://static.devin.ai/cli/setup.ps1",
            ],
            packages: &["brew:devin-cli"],
            sources: &[
                ("https://docs.devin.ai/cli/index", "2026-10-29"),
                ("https://docs.devin.ai/cli/reference/commands", "2026-10-29"),
            ],
            detect: detect(&["devin"], &[], None, &[], LOCAL_BIN_MAC_LINUX),
            sign_in: sign_in(
                Some("devin"),
                Some(&["devin", "auth", "login"]),
                None,
                &[],
                true,
            ),
            after_install: &[],
            min_version: None,
        },
        CatalogEntry {
            id: "grok",
            name: "Grok Build",
            vendor: "xAI",
            kind: "harness",
            description: "xAI's coding agent for the terminal.",
            install: EntryInstall {
                macos: Some(only(
                    m("posix", "curl -fsSL https://x.ai/cli/install.sh | bash", curl_bash()),
                    vec![],
                )),
                linux: Some(only(
                    m("posix", "curl -fsSL https://x.ai/cli/install.sh | bash", curl_bash()),
                    vec![],
                )),
                windows: Some(only(
                    m(
                        "powershell",
                        "irm https://x.ai/cli/install.ps1 | iex",
                        powershell_req(),
                    ),
                    vec![],
                )),
            },
            no_install: NoInstall { macos: None, linux: None, windows: None },
            url_prefixes: &["https://x.ai/cli/install.sh", "https://x.ai/cli/install.ps1"],
            packages: &[],
            sources: &[
                ("https://docs.x.ai/build/overview", "2026-10-29"),
                ("https://github.com/xai-org/grok-build", "2026-10-29"),
            ],
            detect: detect(
                &["grok"],
                &[],
                None,
                &[],
                &[
                    ("macos", &["~/.grok/bin", "~/.local/bin"]),
                    ("linux", &["~/.grok/bin", "~/.local/bin"]),
                    ("windows", &["%USERPROFILE%/.grok/bin"]),
                ],
            ),
            sign_in: sign_in(
                Some("grok"),
                Some(&["grok", "login"]),
                None,
                &["XAI_API_KEY"],
                true,
            ),
            after_install: &[],
            min_version: None,
        },
        CatalogEntry {
            id: "agy",
            name: "Antigravity",
            vendor: "Google",
            kind: "harness",
            description: "Google Antigravity's agent, from the terminal.",
            install: EntryInstall {
                macos: Some(only(
                    m(
                        "posix",
                        "curl -fsSL https://antigravity.google/cli/install.sh | bash",
                        curl_bash(),
                    ),
                    vec![],
                )),
                linux: Some(only(
                    m(
                        "posix",
                        "curl -fsSL https://antigravity.google/cli/install.sh | bash",
                        curl_bash(),
                    ),
                    vec![],
                )),
                windows: Some(only(
                    m(
                        "powershell",
                        "irm https://antigravity.google/cli/install.ps1 | iex",
                        powershell_req(),
                    ),
                    vec![m(
                        "cmd",
                        "curl -fsSL https://antigravity.google/cli/install.cmd -o install.cmd && install.cmd && del install.cmd",
                        vec![req("curl")],
                    )],
                )),
            },
            no_install: NoInstall { macos: None, linux: None, windows: None },
            url_prefixes: &[
                "https://antigravity.google/cli/install.sh",
                "https://antigravity.google/cli/install.ps1",
                "https://antigravity.google/cli/install.cmd",
            ],
            packages: &[],
            sources: &[
                ("https://antigravity.google/docs/getting-started?tab=cli", "2026-10-29"),
                ("https://github.com/google-antigravity/antigravity-cli", "2026-10-29"),
            ],
            detect: detect(
                &["agy"],
                &[],
                None,
                &[],
                &[
                    ("macos", &["~/.local/bin"]),
                    ("linux", &["~/.local/bin"]),
                    ("windows", &["%LOCALAPPDATA%/agy/bin"]),
                ],
            ),
            sign_in: sign_in(
                Some("antigravity"),
                None,
                Some("Google sign-in on first start"),
                &["GEMINI_API_KEY"],
                true,
            ),
            after_install: &[],
            min_version: None,
        },
        CatalogEntry {
            id: "gemini",
            name: "Gemini CLI",
            vendor: "Google",
            kind: "harness",
            description: "Google's open-source coding agent for the terminal.",
            install: EntryInstall {
                macos: Some(only(
                    m("posix", "npm install -g @google/gemini-cli", gemini_node()),
                    vec![m("posix", "brew install gemini-cli", vec![req("brew")])],
                )),
                linux: Some(only(
                    m("posix", "npm install -g @google/gemini-cli", gemini_node()),
                    vec![m("posix", "brew install gemini-cli", vec![req("brew")])],
                )),
                windows: Some(only(
                    m("powershell", "npm install -g @google/gemini-cli", gemini_node()),
                    vec![],
                )),
            },
            no_install: NoInstall { macos: None, linux: None, windows: None },
            url_prefixes: &[],
            packages: &["npm:@google/gemini-cli", "brew:gemini-cli"],
            sources: &[
                ("https://geminicli.com/docs/get-started/installation", "2026-11-27"),
                ("https://github.com/google-gemini/gemini-cli/blob/main/README.md", "2026-11-27"),
            ],
            detect: detect(&["gemini"], &[], None, &[], &[]),
            sign_in: sign_in(
                None,
                None,
                Some("/auth"),
                &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
                true,
            ),
            after_install: &[],
            min_version: None,
        },
        CatalogEntry {
            id: "kiro",
            name: "Kiro CLI",
            vendor: "Amazon Web Services",
            kind: "harness",
            description: "Kiro's coding agent for the terminal.",
            install: EntryInstall {
                macos: Some(only(
                    m("posix", "curl -fsSL https://cli.kiro.dev/install | bash", curl_bash()),
                    vec![],
                )),
                linux: Some(only(
                    m_issues(
                        "posix",
                        "curl -fsSL https://cli.kiro.dev/install | bash",
                        curl_bash(),
                        vec!["Needs glibc 2.34 or later; on an older or musl-based Linux the vendor's page offers a musl build instead."],
                    ),
                    vec![],
                )),
                windows: Some(only(
                    m_issues(
                        "powershell",
                        "irm 'https://cli.kiro.dev/install.ps1' | iex",
                        powershell_req(),
                        vec!["Windows 11 only, in PowerShell or Windows Terminal, not cmd."],
                    ),
                    vec![],
                )),
            },
            no_install: NoInstall { macos: None, linux: None, windows: None },
            url_prefixes: &["https://cli.kiro.dev/install", "https://cli.kiro.dev/install.ps1"],
            packages: &[],
            sources: &[
                ("https://kiro.dev/docs/getting-started/installation/", "2026-11-27"),
                ("https://kiro.dev/docs/cli/v3/acp-migration/", "2026-11-27"),
            ],
            detect: detect(&["kiro-cli"], &[], None, &[], LOCAL_BIN_MAC_LINUX),
            sign_in: sign_in(
                None,
                Some(&["kiro-cli", "login"]),
                None,
                &["KIRO_API_KEY"],
                true,
            ),
            after_install: &[],
            min_version: None,
        },
        CatalogEntry {
            id: "omp",
            name: "Oh My Pi",
            vendor: "can1357",
            kind: "harness",
            description: "A coding agent with IDE features and built-in tools.",
            install: EntryInstall {
                macos: Some(only(
                    m_issues(
                        "posix",
                        "curl -fsSL https://omp.sh/install | sh",
                        curl_sh(),
                        vec![OMP_BUN],
                    ),
                    vec![],
                )),
                linux: Some(only(
                    m_issues(
                        "posix",
                        "curl -fsSL https://omp.sh/install | sh",
                        curl_sh(),
                        vec![OMP_BUN],
                    ),
                    vec![],
                )),
                windows: Some(only(
                    m_issues(
                        "powershell",
                        "irm https://omp.sh/install.ps1 | iex",
                        powershell_req(),
                        vec![OMP_BUN],
                    ),
                    vec![],
                )),
            },
            no_install: NoInstall { macos: None, linux: None, windows: None },
            url_prefixes: &["https://omp.sh/install"],
            packages: &[],
            sources: &[
                (
                    "https://github.com/can1357/oh-my-pi/blob/b0756921ed231869ea92feef0056629a429d3fe1/README.md",
                    "2026-10-29",
                ),
                ("https://omp.sh", "2026-10-29"),
            ],
            detect: detect(&["omp"], &[], None, &[], LOCAL_BIN_MAC_LINUX),
            sign_in: sign_in(None, None, Some("/login"), &[], true),
            after_install: &[],
            min_version: None,
        },
        CatalogEntry {
            id: "omo",
            name: "OmO",
            vendor: "Yeongyu Kim",
            kind: "harness",
            description: "A coding agent that plans, delegates to sub-agents and checks its own work.",
            install: EntryInstall {
                macos: Some(only(
                    m_issues(
                        "posix",
                        "curl -fsSL https://get.omo.dev/install.sh | bash",
                        curl_bash(),
                        vec!["Refuses to run as root: run it as your own user, without sudo."],
                    ),
                    vec![],
                )),
                linux: Some(only(
                    m_issues(
                        "posix",
                        "curl -fsSL https://get.omo.dev/install.sh | bash",
                        curl_bash(),
                        vec!["Refuses to run as root: run it as your own user, without sudo."],
                    ),
                    vec![],
                )),
                windows: Some(only(
                    m_issues(
                        "powershell",
                        "irm https://get.omo.dev/install.ps1 | iex",
                        powershell_req(),
                        vec!["Refuses to run as Administrator: use a normal PowerShell window."],
                    ),
                    vec![],
                )),
            },
            no_install: NoInstall { macos: None, linux: None, windows: None },
            url_prefixes: &["https://get.omo.dev/install.sh", "https://get.omo.dev/install.ps1"],
            packages: &[],
            sources: &[
                ("https://omo.dev/docs/install", "2026-10-29"),
                (
                    "https://github.com/code-yeongyu/oh-my-openagent/blob/f6060b50fdaea42e709abadeb482ec32a12edb63/README.md",
                    "2026-10-29",
                ),
            ],
            detect: detect(&["omo"], &[], None, &[], LOCAL_BIN_MAC_LINUX),
            sign_in: sign_in(None, None, Some("/login"), &[], true),
            after_install: &[],
            min_version: None,
        },
        CatalogEntry {
            id: "gjc",
            name: "Gajae Code",
            vendor: "Yeachan Heo",
            kind: "harness",
            description: "A coding agent that uses your coding-plan subscriptions or API keys.",
            install: EntryInstall {
                macos: Some(only(
                    m(
                        "posix",
                        "curl -fsSL https://raw.githubusercontent.com/Yeachan-Heo/gajae-code/v0.15.3/scripts/install.sh -o gjc-install.sh && sh gjc-install.sh",
                        curl_sh(),
                    ),
                    vec![],
                )),
                linux: Some(only(
                    m_issues(
                        "posix",
                        "curl -fsSL https://raw.githubusercontent.com/Yeachan-Heo/gajae-code/v0.15.3/scripts/install.sh -o gjc-install.sh && sh gjc-install.sh",
                        curl_sh(),
                        vec!["Prebuilt for glibc Linux only (x64, arm64): Alpine and other musl systems are not supported."],
                    ),
                    vec![],
                )),
                windows: Some(only(
                    m_issues(
                        "powershell",
                        "Invoke-WebRequest -UseBasicParsing https://raw.githubusercontent.com/Yeachan-Heo/gajae-code/v0.15.3/scripts/install.ps1 -OutFile gjc-install.ps1; powershell -File gjc-install.ps1",
                        powershell_req(),
                        vec!["Its shell tools need a bash: Git Bash, WSL, Cygwin or MSYS2."],
                    ),
                    vec![],
                )),
            },
            no_install: NoInstall { macos: None, linux: None, windows: None },
            url_prefixes: &[
                "https://raw.githubusercontent.com/Yeachan-Heo/gajae-code/v0.15.3/scripts/install.sh",
                "https://raw.githubusercontent.com/Yeachan-Heo/gajae-code/v0.15.3/scripts/install.ps1",
            ],
            packages: &[],
            sources: &[
                (
                    "https://github.com/Yeachan-Heo/gajae-code/blob/main/docs/install.md",
                    "2026-10-29",
                ),
                (
                    "https://github.com/Yeachan-Heo/gajae-code/blob/86cbbabff39336ccc67adccc76936cb5d951fe01/README.md",
                    "2026-10-29",
                ),
            ],
            detect: detect(&["gjc"], &[], None, &[], LOCAL_BIN_MAC_LINUX),
            sign_in: sign_in(None, None, Some("/login"), &[], true),
            after_install: &["For Chat and done alerts, install CodingHub's GJC extension and restart GJC (Supported agents in the guide)."],
            min_version: None,
        },
        CatalogEntry {
            id: "pi",
            name: "pi",
            vendor: "Mario Zechner",
            kind: "harness",
            description: "A minimal, extensible coding agent.",
            install: EntryInstall {
                macos: Some(only(
                    m_admin(
                        "posix",
                        "curl -fsSL https://pi.dev/install.sh | sh",
                        curl_sh(),
                        vec![PI_NODE_SUDO],
                    ),
                    vec![],
                )),
                linux: Some(only(
                    m_admin(
                        "posix",
                        "curl -fsSL https://pi.dev/install.sh | sh",
                        curl_sh(),
                        vec![PI_NODE_SUDO],
                    ),
                    vec![],
                )),
                windows: Some(only(
                    m_issues(
                        "powershell",
                        "powershell -c \"irm https://pi.dev/install.ps1 | iex\"",
                        powershell_req(),
                        vec![PI_NODE],
                    ),
                    vec![],
                )),
            },
            no_install: NoInstall { macos: None, linux: None, windows: None },
            url_prefixes: &["https://pi.dev/install.sh", "https://pi.dev/install.ps1"],
            packages: &[],
            sources: &[(
                "https://github.com/badlogic/pi-mono/blob/e65b3b88c08412bb8ffbd21fb5dc5756064a6e5a/README.md",
                "2026-10-29",
            )],
            detect: detect(
                &["pi"],
                &[],
                None,
                &[],
                &[("macos", &["~/.pi/agent/bin"]), ("linux", &["~/.pi/agent/bin"])],
            ),
            sign_in: sign_in(None, None, Some("/login"), &[], true),
            after_install: &[],
            min_version: None,
        },
        CatalogEntry {
            id: "letta",
            name: "Letta Code",
            vendor: "Letta",
            kind: "harness",
            description: "A coding agent with long-term memory.",
            install: EntryInstall {
                macos: Some(only(
                    m_issues(
                        "posix",
                        "npm install -g @letta-ai/letta-code",
                        vec![req_min("node", "22.19"), req("npm")],
                        vec!["Do not use sudo: a root-owned install cannot update itself."],
                    ),
                    vec![
                        m_issues(
                            "posix",
                            "uv tool install letta",
                            vec![req("uv"), req_min("python", "3.9")],
                            vec!["The PyPI package can lag the npm one by a few releases."],
                        ),
                        m(
                            "posix",
                            "pipx install letta",
                            vec![req("pipx"), req_min("python", "3.9")],
                        ),
                    ],
                )),
                linux: Some(only(
                    m_issues(
                        "posix",
                        "npm install -g @letta-ai/letta-code",
                        vec![
                            req_min("node", "22.19"),
                            req("npm"),
                            req_min("python", "3"),
                            req("make"),
                            req("c++"),
                        ],
                        vec![
                            "Fails on Linux without build tools: its node-pty 1.1.0 has no Linux prebuild, so npm compiles it and needs Python 3, make and a C++ compiler (--omit=optional does not help). Install them first, or use uv below.",
                            "Do not use sudo: a root-owned install cannot update itself.",
                        ],
                    ),
                    vec![
                        m_issues(
                            "posix",
                            "uv tool install letta",
                            vec![req("uv"), req_min("python", "3.9")],
                            vec!["The PyPI package can lag the npm one by a few releases."],
                        ),
                        m(
                            "posix",
                            "pipx install letta",
                            vec![req("pipx"), req_min("python", "3.9")],
                        ),
                    ],
                )),
                windows: Some(only(
                    m(
                        "powershell",
                        "npm install -g @letta-ai/letta-code",
                        vec![req_min("node", "22.19"), req("npm")],
                    ),
                    vec![m(
                        "powershell",
                        "uv tool install letta",
                        vec![req("uv"), req_min("python", "3.9")],
                    )],
                )),
            },
            no_install: NoInstall { macos: None, linux: None, windows: None },
            url_prefixes: &[],
            packages: &["npm:@letta-ai/letta-code", "uv:letta", "pipx:letta"],
            sources: &[
                ("https://docs.letta.com/platform/cli", "2026-10-29"),
                ("https://github.com/letta-ai/letta-code", "2026-10-29"),
            ],
            detect: detect(&["letta"], &[], None, &[], LOCAL_BIN_MAC_LINUX),
            sign_in: sign_in(
                None,
                None,
                Some("/login (Letta Cloud, optional); /connect for model keys"),
                &[],
                false,
            ),
            after_install: &["Start Letta once before `herdr integration install letta`: the integration needs ~/.letta."],
            min_version: None,
        },
        CatalogEntry {
            id: "cmd",
            name: "Command Code",
            vendor: "Command Code",
            kind: "harness",
            description: "A coding agent that learns how you like code written.",
            install: EntryInstall {
                macos: Some(only(
                    m("posix", "npm i -g command-code", node_npm()),
                    vec![],
                )),
                linux: Some(only(
                    m("posix", "npm i -g command-code", node_npm()),
                    vec![],
                )),
                windows: Some(only(
                    m_issues(
                        "powershell",
                        "npm i -g command-code",
                        node_npm(),
                        vec!["Its command is cmd, the name of Windows' own command prompt: CodingHub cannot tell on Windows whether it is installed."],
                    ),
                    vec![],
                )),
            },
            no_install: NoInstall { macos: None, linux: None, windows: None },
            url_prefixes: &[],
            packages: &["npm:command-code"],
            sources: &[
                ("https://github.com/CommandCodeAI/command-code", "2026-10-29"),
                ("https://commandcode.ai/docs/quickstart", "2026-10-29"),
            ],
            detect: detect(
                &["cmd"],
                &[],
                None,
                &[("windows", "cmd is Windows' own command prompt")],
                &[],
            ),
            sign_in: sign_in(None, None, Some("sign-in on first start"), &[], true),
            after_install: &[],
            min_version: None,
        },
        CatalogEntry {
            id: "droid",
            name: "Droid",
            vendor: "Factory",
            kind: "harness",
            description: "Factory's coding agent for the terminal.",
            install: EntryInstall {
                macos: Some(only(
                    m(
                        "posix",
                        "curl -fsSL https://app.factory.ai/cli | sh",
                        vec![req("curl")],
                    ),
                    vec![],
                )),
                linux: Some(only(
                    m(
                        "posix",
                        "curl -fsSL https://app.factory.ai/cli | sh",
                        vec![req("curl")],
                    ),
                    vec![],
                )),
                windows: Some(only(
                    m(
                        "powershell",
                        "irm https://app.factory.ai/cli/windows | iex",
                        vec![],
                    ),
                    vec![],
                )),
            },
            no_install: NoInstall { macos: None, linux: None, windows: None },
            url_prefixes: &["https://app.factory.ai/cli"],
            packages: &[],
            sources: &[(
                "https://docs.factory.ai/cli/getting-started/quickstart",
                "2026-10-29",
            )],
            detect: detect(&["droid"], &[], None, &[], LOCAL_BIN_MAC_LINUX),
            sign_in: sign_in(None, None, Some("/login"), &["FACTORY_API_KEY"], true),
            after_install: &[],
            min_version: None,
        },
        CatalogEntry {
            id: "muse",
            name: "Muse Code",
            vendor: "Meta",
            kind: "harness",
            description: "Meta's coding agent for the terminal.",
            install: EntryInstall { macos: None, linux: None, windows: None },
            no_install: NoInstall {
                macos: Some("Meta publishes no public install command for Muse Code."),
                linux: Some("Meta publishes no public install command for Muse Code."),
                windows: Some("Meta publishes no public install command for Muse Code."),
            },
            url_prefixes: &[],
            packages: &[],
            sources: &[],
            detect: detect(&["muse"], &[], None, &[], &[]),
            sign_in: sign_in(
                None,
                None,
                Some("Meta account sign-in on first start"),
                &[],
                true,
            ),
            after_install: &[],
            min_version: None,
        },
        CatalogEntry {
            id: "dsh-tui",
            name: "DeepSeek Harness",
            vendor: "DeepSeek",
            kind: "harness",
            description: "DeepSeek's agent harness in a terminal UI. Needs a DeepSeek API key or another provider.",
            install: EntryInstall {
                macos: Some(only(
                    m_issues(
                        "posix",
                        "npm install -g @deepseek-ai/dsh @deepseek-harness-tui/dsh-tui",
                        node_npm(),
                        vec![DSH_PNPM, DSH_VERSIONS],
                    ),
                    vec![],
                )),
                linux: Some(only(
                    m_issues(
                        "posix",
                        "npm install -g @deepseek-ai/dsh @deepseek-harness-tui/dsh-tui",
                        node_npm(),
                        vec![DSH_PNPM, DSH_VERSIONS],
                    ),
                    vec![],
                )),
                windows: None,
            },
            no_install: NoInstall { macos: None, linux: None, windows: Some(DSH_WINDOWS) },
            url_prefixes: &[],
            packages: &[
                "npm:@deepseek-ai/dsh",
                "npm:@deepseek-harness-tui/dsh-tui",
            ],
            sources: &[
                (
                    "https://github.com/deepseek-ai/deepseek-harness/blob/31ba15da2b7c07408caaa31e30b755acc297234f/README.md",
                    "2026-11-01",
                ),
                (
                    "https://github.com/ccch1mneyyy/dsh-TUI/blob/acfe80f10170292a7aa93808b214b5a7b12bc609/README.md",
                    "2026-11-01",
                ),
            ],
            detect: detect(
                &["dsh-tui"],
                &["dsh"],
                None,
                &[("windows", DSH_WINDOWS)],
                &[],
            ),
            sign_in: sign_in(
                None,
                None,
                Some("on its first start: a DeepSeek API key from https://platform.deepseek.com/api_keys typed into its own prompt, or an OpenAI- or Anthropic-compatible provider"),
                &["DEEPSEEK_API_KEY"],
                true,
            ),
            after_install: &["It needs a model before it can work: a DeepSeek API key (https://platform.deepseek.com/api_keys) or an OpenAI- or Anthropic-compatible provider, entered in dsh-tui's own first-run prompt: Ovis does not ask for the key."],
            min_version: None,
        },
        CatalogEntry {
            id: "kimi",
            name: "Kimi Code",
            vendor: "Moonshot AI",
            kind: "harness",
            description: "Moonshot AI's terminal coding agent for Kimi models and compatible providers.",
            install: EntryInstall {
                macos: Some(only(
                    m(
                        "posix",
                        "curl -fsSL https://code.kimi.com/kimi-code/install.sh | bash",
                        curl_bash(),
                    ),
                    vec![m(
                        "posix",
                        "npm install -g @moonshot-ai/kimi-code",
                        vec![req_min("node", "22.19.0"), req("npm")],
                    )],
                )),
                linux: Some(only(
                    m(
                        "posix",
                        "curl -fsSL https://code.kimi.com/kimi-code/install.sh | bash",
                        curl_bash(),
                    ),
                    vec![m(
                        "posix",
                        "npm install -g @moonshot-ai/kimi-code",
                        vec![req_min("node", "22.19.0"), req("npm")],
                    )],
                )),
                windows: Some(only(
                    m(
                        "powershell",
                        "irm https://code.kimi.com/kimi-code/install.ps1 | iex",
                        powershell_req(),
                    ),
                    vec![m(
                        "powershell",
                        "npm install -g @moonshot-ai/kimi-code",
                        vec![req_min("node", "22.19.0"), req("npm")],
                    )],
                )),
            },
            no_install: NoInstall { macos: None, linux: None, windows: None },
            url_prefixes: &[
                "https://code.kimi.com/kimi-code/install.sh",
                "https://code.kimi.com/kimi-code/install.ps1",
            ],
            packages: &["npm:@moonshot-ai/kimi-code"],
            sources: &[
                ("https://github.com/MoonshotAI/kimi-code#install", "2026-11-19"),
                (
                    "https://moonshotai.github.io/kimi-code/en/guides/getting-started",
                    "2026-11-19",
                ),
            ],
            detect: detect(
                &["kimi"],
                &[],
                None,
                &[],
                &[
                    ("macos", &["~/.kimi-code/bin"]),
                    ("linux", &["~/.kimi-code/bin"]),
                    ("windows", &["%USERPROFILE%/.kimi-code/bin"]),
                ],
            ),
            sign_in: sign_in(
                Some("kimi"),
                Some(&["kimi", "login"]),
                Some("/login"),
                &[],
                true,
            ),
            after_install: &["On Windows, install Git for Windows before starting Kimi Code so it can use Git Bash."],
            min_version: None,
        },
        CatalogEntry {
            id: "qwen",
            name: "Qwen Code",
            vendor: "Qwen",
            kind: "harness",
            description: "Qwen's terminal coding agent for Qwen models and other model providers.",
            install: EntryInstall {
                macos: Some(only(
                    m(
                        "posix",
                        "curl -fsSL https://qwen-code-assets.oss-cn-hangzhou.aliyuncs.com/installation/install-qwen-standalone.sh | bash",
                        curl_bash(),
                    ),
                    vec![
                        m(
                            "posix",
                            "npm install -g @qwen-code/qwen-code@latest",
                            vec![req_min("node", "22"), req("npm")],
                        ),
                        m("posix", "brew install qwen-code", vec![req("brew")]),
                    ],
                )),
                linux: Some(only(
                    m(
                        "posix",
                        "curl -fsSL https://qwen-code-assets.oss-cn-hangzhou.aliyuncs.com/installation/install-qwen-standalone.sh | bash",
                        curl_bash(),
                    ),
                    vec![
                        m(
                            "posix",
                            "npm install -g @qwen-code/qwen-code@latest",
                            vec![req_min("node", "22"), req("npm")],
                        ),
                        m("posix", "brew install qwen-code", vec![req("brew")]),
                    ],
                )),
                windows: Some(only(
                    m(
                        "powershell",
                        "irm https://qwen-code-assets.oss-cn-hangzhou.aliyuncs.com/installation/install-qwen-standalone.ps1 | iex",
                        powershell_req(),
                    ),
                    vec![m(
                        "powershell",
                        "npm install -g @qwen-code/qwen-code@latest",
                        vec![req_min("node", "22"), req("npm")],
                    )],
                )),
            },
            no_install: NoInstall { macos: None, linux: None, windows: None },
            url_prefixes: &[
                "https://qwen-code-assets.oss-cn-hangzhou.aliyuncs.com/installation/install-qwen-standalone.sh",
                "https://qwen-code-assets.oss-cn-hangzhou.aliyuncs.com/installation/install-qwen-standalone.ps1",
            ],
            packages: &["npm:@qwen-code/qwen-code", "brew:qwen-code"],
            sources: &[(
                "https://github.com/QwenLM/qwen-code#installation",
                "2026-11-19",
            )],
            detect: detect(
                &["qwen"],
                &[],
                None,
                &[],
                &[
                    ("macos", &["~/.local/bin"]),
                    ("linux", &["~/.local/bin"]),
                    ("windows", &["%LOCALAPPDATA%/qwen-code/bin"]),
                ],
            ),
            sign_in: sign_in(
                None,
                None,
                Some("/auth"),
                &[
                    "OPENAI_API_KEY",
                    "BAILIAN_CODING_PLAN_API_KEY",
                    "BAILIAN_TOKEN_PLAN_API_KEY",
                ],
                true,
            ),
            after_install: &["Open a new terminal after installing Qwen Code so it picks up any PATH changes."],
            min_version: None,
        },
        CatalogEntry {
            id: "prime-agent",
            name: "Prime Agent",
            vendor: "Prime Intellect",
            kind: "harness",
            description: "Prime Intellect's coding and research agent, which works through a Python REPL.",
            install: EntryInstall {
                macos: Some(only(
                    m(
                        "posix",
                        "curl -fsSL https://app.primeintellect.ai/prime-agent/install.sh | sh",
                        curl_sh(),
                    ),
                    vec![],
                )),
                linux: Some(only(
                    m(
                        "posix",
                        "curl -fsSL https://app.primeintellect.ai/prime-agent/install.sh | sh",
                        curl_sh(),
                    ),
                    vec![],
                )),
                windows: Some(only(
                    m(
                        "powershell",
                        "irm https://app.primeintellect.ai/prime-agent/install.ps1 | iex",
                        powershell_req(),
                    ),
                    vec![],
                )),
            },
            no_install: NoInstall { macos: None, linux: None, windows: None },
            url_prefixes: &[
                "https://app.primeintellect.ai/prime-agent/install.sh",
                "https://app.primeintellect.ai/prime-agent/install.ps1",
            ],
            packages: &[],
            sources: &[(
                "https://github.com/PrimeIntellect-ai/prime-agent#install",
                "2026-11-28",
            )],
            detect: detect(
                &["prime-agent"],
                &[],
                None,
                &[],
                &[
                    ("macos", &["~/.local/bin"]),
                    ("linux", &["~/.local/bin"]),
                    ("windows", &["~/.local/bin"]),
                ],
            ),
            sign_in: sign_in(None, None, Some("/login"), &[], true),
            after_install: &["Prime Agent downloads its Python runtime with uv the first time it starts, so that start needs the internet."],
            min_version: None,
        },
        CatalogEntry {
            id: "hermes",
            name: "Hermes",
            vendor: "Nous Research",
            kind: "assistant",
            description: "An always-on assistant you message from Telegram, Discord and more.",
            install: EntryInstall {
                macos: Some(only(
                    m(
                        "posix",
                        "curl -fsSL https://hermes-agent.nousresearch.com/install.sh | bash",
                        vec![req("curl"), req("bash"), req("git"), req("tar")],
                    ),
                    vec![],
                )),
                linux: Some(only(
                    m_admin(
                        "posix",
                        "curl -fsSL https://hermes-agent.nousresearch.com/install.sh | bash",
                        vec![req("curl"), req("bash"), req("git"), req("tar")],
                        vec!["On a minimal Linux the Node it downloads needs libatomic1: install it first (sudo apt-get install -y libatomic1), or the installer asks for sudo to add it."],
                    ),
                    vec![],
                )),
                windows: Some(only(
                    m(
                        "powershell",
                        "iex (irm https://hermes-agent.nousresearch.com/install.ps1)",
                        powershell_req(),
                    ),
                    vec![],
                )),
            },
            no_install: NoInstall { macos: None, linux: None, windows: None },
            url_prefixes: &[
                "https://hermes-agent.nousresearch.com/install.sh",
                "https://hermes-agent.nousresearch.com/install.ps1",
            ],
            packages: &[],
            sources: &[
                (
                    "https://hermes-agent.nousresearch.com/docs/getting-started/installation",
                    "2026-10-29",
                ),
                (
                    "https://hermes-agent.nousresearch.com/docs/user-guide/messaging/",
                    "2026-10-29",
                ),
            ],
            detect: detect(
                &["hermes"],
                &[],
                Some(15_000),
                &[],
                LOCAL_BIN_MAC_LINUX,
            ),
            sign_in: sign_in(
                None,
                Some(&["hermes", "setup"]),
                None,
                &[
                    "OPENROUTER_API_KEY",
                    "ANTHROPIC_API_KEY",
                    "OPENAI_API_KEY",
                    "XAI_API_KEY",
                    "GOOGLE_API_KEY",
                ],
                true,
            ),
            after_install: &[
                "A messenger needs its own bot token too (Telegram: TELEGRAM_BOT_TOKEN and TELEGRAM_ALLOWED_USERS).",
                "To keep it running after you close the terminal: hermes gateway install, then hermes gateway start.",
            ],
            min_version: None,
        },
    ]
}

fn catalog_platform(os: &str) -> Option<&'static str> {
    match os {
        "macos" | "darwin" => Some("macos"),
        "linux" => Some("linux"),
        "windows" | "win32" => Some("windows"),
        _ => None,
    }
}

fn known_providers(providers: Option<&str>) -> HashSet<&'static str> {
    match providers {
        Some(raw) => raw
            .split(',')
            .map(str::trim)
            .filter_map(|asked| {
                USAGE_PROVIDER_IDS
                    .iter()
                    .copied()
                    .find(|known| *known == asked)
            })
            .collect(),
        None => LEGACY_USAGE_PROVIDER_IDS.iter().copied().collect(),
    }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn find_in_dir(dir: &Path, binary: &str, platform: &str) -> Option<String> {
    if binary.is_empty() {
        return None;
    }
    let candidate = dir.join(binary);
    if is_executable_file(&candidate) {
        return Some(candidate.to_string_lossy().into_owned());
    }
    if platform == "windows" {
        for ext in [".exe", ".cmd", ".bat"] {
            let with_ext = dir.join(format!("{binary}{ext}"));
            if is_executable_file(&with_ext) {
                return Some(with_ext.to_string_lossy().into_owned());
            }
        }
    }
    None
}

fn which_in_path(binary: &str, platform: &str, path_env: &str) -> Option<String> {
    let sep = if platform == "windows" { ';' } else { ':' };
    for dir in path_env.split(sep) {
        if dir.is_empty() {
            continue;
        }
        if let Some(found) = find_in_dir(Path::new(dir), binary, platform) {
            return Some(found);
        }
    }
    None
}

fn expand_dir(raw: &str, env: &DetectionEnv) -> Option<PathBuf> {
    if raw == "~" {
        return env.home.as_ref().map(PathBuf::from);
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return env.home.as_ref().map(|h| Path::new(h).join(rest));
    }
    if let Some(rest) = raw.strip_prefix("%USERPROFILE%/") {
        return env.home.as_ref().map(|h| Path::new(h).join(rest));
    }
    if let Some(rest) = raw.strip_prefix("%LOCALAPPDATA%/") {
        return env
            .local_appdata
            .as_ref()
            .map(|h| Path::new(h).join(rest));
    }
    Some(PathBuf::from(raw))
}

fn find_executable(
    binary: &str,
    entry: &CatalogEntry,
    platform: &str,
    env: &DetectionEnv,
) -> Option<(String, bool)> {
    if let Some(found) = which_in_path(binary, platform, &env.path_env) {
        return Some((found, true));
    }
    for (dir_platform, dirs) in entry.detect.install_dirs {
        if *dir_platform != platform {
            continue;
        }
        for raw in *dirs {
            if let Some(dir) = expand_dir(raw, env) {
                if let Some(found) = find_in_dir(&dir, binary, platform) {
                    return Some((found, false));
                }
            }
        }
    }
    // Task contract: also look in `$HOME/.local/bin` (a common vendor install target).
    if let Some(home) = env.home.as_deref() {
        let dir = Path::new(home).join(".local").join("bin");
        if let Some(found) = find_in_dir(&dir, binary, platform) {
            return Some((found, false));
        }
    }
    None
}

fn detect_state(entry: &CatalogEntry, platform: Option<&str>, env: &DetectionEnv) -> Value {
    let Some(platform) = platform else {
        return json!({
            "installed": false,
            "binary": null,
            "on_path": null,
            "version": null,
            "version_error": null,
            "meets_min_version": null,
        });
    };
    if entry
        .detect
        .unreliable_on
        .iter()
        .any(|(p, _)| *p == platform)
    {
        return json!({
            "installed": null,
            "binary": null,
            "on_path": null,
            "version": null,
            "version_error": null,
            "meets_min_version": null,
        });
    }
    let mut found: Option<(String, bool)> = None;
    for binary in entry.detect.binaries {
        if let Some(location) = find_executable(binary, entry, platform, env) {
            let needs_met = entry
                .detect
                .needs
                .iter()
                .all(|need| find_executable(need, entry, platform, env).is_some());
            if needs_met {
                found = Some(location);
                break;
            }
        }
    }
    match found {
        Some((binary, on_path)) => json!({
            "installed": true,
            "binary": binary,
            "on_path": on_path,
            "version": null,
            "version_error": null,
            "meets_min_version": null,
        }),
        None => json!({
            "installed": false,
            "binary": null,
            "on_path": null,
            "version": null,
            "version_error": null,
            "meets_min_version": null,
        }),
    }
}

fn platform_install<'a>(
    install: &'a EntryInstall,
    platform: Option<&str>,
) -> Option<&'a Value> {
    match platform {
        Some("macos") => install.macos.as_ref(),
        Some("linux") => install.linux.as_ref(),
        Some("windows") => install.windows.as_ref(),
        _ => None,
    }
}

fn platform_no_install(entry: &CatalogEntry, platform: Option<&str>) -> Option<&'static str> {
    match platform {
        Some("macos") => entry.no_install.macos,
        Some("linux") => entry.no_install.linux,
        Some("windows") => entry.no_install.windows,
        _ => None,
    }
}

fn detect_value(spec: &DetectSpec) -> Value {
    let mut map = Map::new();
    map.insert("binaries".into(), json!(spec.binaries));
    if !spec.needs.is_empty() {
        map.insert("needs".into(), json!(spec.needs));
    }
    map.insert("version_args".into(), json!(spec.version_args));
    if let Some(ms) = spec.version_timeout_ms {
        map.insert("version_timeout_ms".into(), json!(ms));
    }
    if !spec.unreliable_on.is_empty() {
        let mut unreliable = Map::new();
        for (platform, why) in spec.unreliable_on {
            unreliable.insert((*platform).into(), json!(why));
        }
        map.insert("unreliable_on".into(), Value::Object(unreliable));
    }
    if !spec.install_dirs.is_empty() {
        let mut dirs = Map::new();
        for (platform, list) in spec.install_dirs {
            dirs.insert((*platform).into(), json!(list));
        }
        map.insert("install_dirs".into(), Value::Object(dirs));
    }
    Value::Object(map)
}

fn sign_in_value(spec: &SignInSpec, providers: &HashSet<&'static str>) -> Value {
    let provider = spec
        .provider
        .filter(|provider| providers.contains(*provider));
    json!({
        "provider": provider,
        "command": spec.command,
        "in_agent": spec.in_agent,
        "api_keys": spec.api_keys,
        "required": spec.required,
    })
}

fn build_entry_row(
    entry: &CatalogEntry,
    platform: Option<&str>,
    env: &DetectionEnv,
    providers: &HashSet<&'static str>,
) -> Value {
    let install = match platform_install(&entry.install, platform) {
        Some(install) => install.clone(),
        None => Value::Null,
    };
    let no_install = if platform.is_none() {
        Value::String(NO_INSTALL_FOR_OS.to_string())
    } else if install.is_null() {
        platform_no_install(entry, platform)
            .map(|why| Value::String(why.to_string()))
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let sources: Vec<Value> = entry
        .sources
        .iter()
        .map(|(url, checked)| json!({ "url": url, "checked": checked }))
        .collect();
    let sign_in_json = entry
        .sign_in
        .as_ref()
        .map(|spec| sign_in_value(spec, providers))
        .unwrap_or(Value::Null);
    let min_version = entry
        .min_version
        .map(|(version, reason)| json!({ "version": version, "reason": reason }))
        .unwrap_or(Value::Null);

    json!({
        "id": entry.id,
        "name": entry.name,
        "vendor": entry.vendor,
        "kind": entry.kind,
        "description": entry.description,
        "install": install,
        "no_install": no_install,
        "url_prefixes": entry.url_prefixes,
        "packages": entry.packages,
        "sources": sources,
        "detect": detect_value(&entry.detect),
        "sign_in": sign_in_json,
        "after_install": entry.after_install,
        "min_version": min_version,
        "state": detect_state(entry, platform, env),
    })
}

fn build_agent_catalog_response(
    platform: Option<&str>,
    env: &DetectionEnv,
    providers_query: Option<&str>,
) -> Value {
    let providers = known_providers(providers_query);
    let agents: Vec<Value> = catalog_entries()
        .iter()
        .map(|entry| build_entry_row(entry, platform, env, &providers))
        .collect();
    json!({
        "platform": platform,
        "agents": agents,
    })
}

/// `GET /api/agent-catalog` — read-only catalog plus local executable detection.
pub async fn get_agent_catalog(
    State(state): State<AppState>,
    Query(query): Query<AgentCatalogQuery>,
) -> Response {
    let _ = query.recheck;
    let providers_query = query.providers.clone();
    match state
        .blocking
        .run(move || {
            let platform = catalog_platform(std::env::consts::OS);
            let env = DetectionEnv::from_process_env();
            build_agent_catalog_response(platform, &env, providers_query.as_deref())
        })
        .await
    {
        Ok(body) => json_utf8_with_headers(
            StatusCode::OK,
            &[(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            &body,
        ),
        Err(err) => blocking_error_response(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{
        AppState, BackendConfig, BoxFuture, HerdrEventStream, HerdrTransport, PtyAttachOpts,
        PtyStreamHandle,
    };
    use std::sync::Arc;

    struct FakeHerdr;

    impl HerdrTransport for FakeHerdr {
        fn call(&self, _method: &str, _params: Value) -> BoxFuture<'_, anyhow::Result<Value>> {
            Box::pin(async { Ok(json!({ "terminals": [] })) })
        }
        fn socket_path(&self) -> Option<PathBuf> {
            None
        }
        fn subscribe_events(&self) -> BoxFuture<'_, anyhow::Result<HerdrEventStream>> {
            let (_tx, rx) = tokio::sync::mpsc::channel(1);
            Box::pin(async move { Ok(HerdrEventStream { rx }) })
        }
        fn attach_pane(
            &self,
            _pane_id: &str,
            _opts: PtyAttachOpts,
        ) -> BoxFuture<'_, anyhow::Result<PtyStreamHandle>> {
            Box::pin(async { anyhow::bail!("unused in agent catalog tests") })
        }
    }

    fn test_state(dir: &Path) -> AppState {
        let cfg = BackendConfig {
            version: "0.1.0-test".into(),
            boot_id: "boot-agent-catalog".into(),
            unix_socket: dir.join("ovisd.sock"),
            runtime_dir: dir.join("rt"),
            state_dir: dir.join("state"),
            approvals_dir: dir.join("approvals"),
            ovis_seed_dir: None,
            herdr_socket: None,
            herdr_config_path: None,
        };
        AppState::new(cfg, Arc::new(FakeHerdr))
    }

    fn write_executable(dir: &Path, name: &str) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, b"#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&path, perms).unwrap();
        }
        path
    }

    #[test]
    fn catalog_platform_matches_contract_enum() {
        assert_eq!(catalog_platform("linux"), Some("linux"));
        assert_eq!(catalog_platform("darwin"), Some("macos"));
        assert_eq!(catalog_platform("macos"), Some("macos"));
        assert_eq!(catalog_platform("win32"), Some("windows"));
        assert_eq!(catalog_platform("windows"), Some("windows"));
        assert_eq!(catalog_platform("freebsd"), None);
        for os in ["linux", "macos", "windows"] {
            let value = build_agent_catalog_response(Some(os), &DetectionEnv::default(), None);
            let platform = value["platform"].as_str().unwrap();
            assert!(matches!(platform, "macos" | "linux" | "windows"));
        }
        let none = build_agent_catalog_response(None, &DetectionEnv::default(), None);
        assert!(none["platform"].is_null());
    }

    #[test]
    fn agent_rows_have_complete_catalog_schema() {
        let value = build_agent_catalog_response(Some("linux"), &DetectionEnv::default(), None);
        let agents = value["agents"].as_array().expect("agents array");
        assert_eq!(agents.len(), 22);
        for row in agents {
            for key in [
                "id",
                "name",
                "vendor",
                "kind",
                "description",
                "install",
                "no_install",
                "url_prefixes",
                "packages",
                "sources",
                "detect",
                "sign_in",
                "after_install",
                "min_version",
                "state",
            ] {
                assert!(row.get(key).is_some(), "missing field {key} on {row}");
            }
            assert!(matches!(row["kind"].as_str(), Some("harness" | "assistant")));
            assert!(row["url_prefixes"].is_array());
            assert!(row["packages"].is_array());
            assert!(row["sources"].is_array());
            assert!(row["after_install"].is_array());
            assert!(row["detect"].is_object());
            assert!(row["detect"]["binaries"].is_array());
            assert!(row["detect"]["version_args"].is_array());
            let state = row["state"].as_object().expect("state object");
            for key in [
                "installed",
                "binary",
                "on_path",
                "version",
                "version_error",
                "meets_min_version",
            ] {
                assert!(state.contains_key(key), "missing state.{key}");
            }
            if let Some(install) = row["install"].as_object() {
                assert!(install.contains_key("primary"));
                assert!(install["alternatives"].is_array());
                let primary = &install["primary"];
                for key in ["shell", "command", "requires", "admin", "known_issues", "tested"] {
                    assert!(primary.get(key).is_some(), "missing install.primary.{key}");
                }
            }
        }
        // Muse has no install command on any platform.
        let muse = agents
            .iter()
            .find(|row| row["id"] == "muse")
            .expect("muse row");
        assert!(muse["install"].is_null());
        assert!(muse["no_install"].is_string());
    }

    #[test]
    fn providers_query_filters_sign_in_providers() {
        let legacy = build_agent_catalog_response(Some("linux"), &DetectionEnv::default(), None);
        let agents = legacy["agents"].as_array().unwrap();
        let provider_of = |value: &Value, id: &str| -> Value {
            value["agents"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["id"] == id)
                .unwrap()["sign_in"]["provider"]
                .clone()
        };
        assert_eq!(provider_of(&legacy, "claude"), json!("claude"));
        assert_eq!(provider_of(&legacy, "codex"), json!("codex"));
        // Legacy clients do not know devin/kimi: provider is null, sign_in stays an object.
        assert_eq!(provider_of(&legacy, "devin"), Value::Null);
        assert_eq!(provider_of(&legacy, "kimi"), Value::Null);
        assert!(agents
            .iter()
            .find(|row| row["id"] == "devin")
            .unwrap()["sign_in"]
            .is_object());

        let asked = build_agent_catalog_response(
            Some("linux"),
            &DetectionEnv::default(),
            Some("claude,devin,kimi,unknown"),
        );
        assert_eq!(provider_of(&asked, "claude"), json!("claude"));
        assert_eq!(provider_of(&asked, "codex"), Value::Null);
        assert_eq!(provider_of(&asked, "devin"), json!("devin"));
        assert_eq!(provider_of(&asked, "kimi"), json!("kimi"));
        assert_eq!(provider_of(&asked, "opencode"), Value::Null);
    }

    #[test]
    fn executable_detection_checks_path_and_home_local_bin() {
        let tmp = tempfile::tempdir().unwrap();
        let path_dir = tmp.path().join("path-bin");
        let home = tmp.path().join("home");
        let local_bin = home.join(".local").join("bin");
        std::fs::create_dir_all(&local_bin).unwrap();
        write_executable(&local_bin, "claude");

        let env = DetectionEnv {
            path_env: path_dir.to_string_lossy().into_owned(),
            home: Some(home.to_string_lossy().into_owned()),
            local_appdata: None,
        };
        let rows = build_agent_catalog_response(Some("linux"), &env, None);
        let claude = rows["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == "claude")
            .unwrap();
        assert_eq!(claude["state"]["installed"], json!(true));
        assert_eq!(claude["state"]["on_path"], json!(false));
        assert!(claude["state"]["binary"]
            .as_str()
            .unwrap()
            .ends_with("/.local/bin/claude"));
        assert!(claude["state"]["version"].is_null());
        assert!(claude["state"]["version_error"].is_null());

        write_executable(&path_dir, "codex");
        let env = DetectionEnv {
            path_env: path_dir.to_string_lossy().into_owned(),
            home: Some(home.to_string_lossy().into_owned()),
            local_appdata: None,
        };
        let rows = build_agent_catalog_response(Some("linux"), &env, None);
        let codex = rows["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == "codex")
            .unwrap();
        assert_eq!(codex["state"]["installed"], json!(true));
        assert_eq!(codex["state"]["on_path"], json!(true));
        let gemini = rows["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == "gemini")
            .unwrap();
        assert_eq!(gemini["state"]["installed"], json!(false));
        assert!(gemini["state"]["binary"].is_null());
        assert!(gemini["state"]["on_path"].is_null());
    }

    #[test]
    fn dsh_tui_needs_dsh_launcher() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        write_executable(&bin, "dsh-tui");
        let env = DetectionEnv {
            path_env: bin.to_string_lossy().into_owned(),
            home: None,
            local_appdata: None,
        };
        fn dsh_installed(rows: &Value) -> Value {
            rows["agents"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["id"] == "dsh-tui")
                .unwrap()["state"]["installed"]
                .clone()
        }
        let rows = build_agent_catalog_response(Some("linux"), &env, None);
        assert_eq!(dsh_installed(&rows), json!(false));
        write_executable(&bin, "dsh");
        let rows = build_agent_catalog_response(Some("linux"), &env, None);
        assert_eq!(dsh_installed(&rows), json!(true));
    }

    #[test]
    fn platform_without_install_command_reports_no_install() {
        let rows = build_agent_catalog_response(Some("windows"), &DetectionEnv::default(), None);
        let dsh = rows["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == "dsh-tui")
            .unwrap();
        assert!(dsh["install"].is_null());
        assert!(dsh["no_install"].is_string());
        assert!(dsh["state"]["installed"].is_null());
    }

    #[tokio::test]
    async fn get_agent_catalog_returns_200_and_contract_json() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path());
        let response = get_agent_catalog(
            State(state),
            Query(AgentCatalogQuery {
                providers: Some("claude,codex".to_string()),
                recheck: None,
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        let platform = value["platform"].as_str().unwrap();
        assert!(matches!(platform, "macos" | "linux" | "windows"));
        let agents = value["agents"].as_array().unwrap();
        assert_eq!(agents.len(), 22);
        let claude = agents.iter().find(|row| row["id"] == "claude").unwrap();
        assert_eq!(claude["sign_in"]["provider"], json!("claude"));
        let devin = agents.iter().find(|row| row["id"] == "devin").unwrap();
        assert!(devin["sign_in"]["provider"].is_null());
    }
}
