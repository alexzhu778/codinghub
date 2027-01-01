use crate::models::{AgentKind, EngineLaunchMeta};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

const BUNDLED_ENGINES_JSON: &str = codinghub_engines::BUNDLED_ENGINES_JSON;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionArgSpec {
    pub kind: String,
    #[serde(default)]
    pub flag: Option<String>,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub word: Option<String>,
    #[serde(default)]
    pub value_flags: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CmdTemplatesRaw {
    #[serde(default)]
    standard: Option<String>,
    #[serde(default)]
    full_access: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EngineSpecRaw {
    /// `[engine].seat` copied verbatim from `config/agents/*.toml` by
    /// `gen-engines.mjs`: whether the engine may serve as a project seat
    /// (initializer binding + rotate target). Absent → not a seat.
    #[serde(default)]
    seat: bool,
    #[serde(default)]
    hc_agent: Option<String>,
    #[serde(default)]
    hc_agent_aliases: Vec<String>,
    #[serde(default)]
    aliases: Vec<String>,
    #[serde(default)]
    pane_launcher: Option<String>,
    #[serde(default)]
    binary: Option<String>,
    #[serde(default)]
    model_flag: Option<String>,
    #[serde(default)]
    effort_flag: Option<String>,
    #[serde(default)]
    full_access_flags: Option<Vec<String>>,
    #[serde(default)]
    session_arg: Option<SessionArgSpec>,
    #[serde(default)]
    launch_cmd: Option<CmdTemplatesRaw>,
    #[serde(default)]
    resume_cmd: Option<CmdTemplatesRaw>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EngineRegistryRaw {
    #[serde(default)]
    engines: BTreeMap<String, EngineSpecRaw>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineSpec {
    pub id: String,
    /// Seat capability from `[engine].seat` (configuration-driven roster of
    /// seat engines; never a hard-coded platform list).
    pub seat: bool,
    pub hc_agent: Option<String>,
    pub hc_agent_aliases: Vec<String>,
    pub aliases: Vec<String>,
    pub pane_launcher: Option<String>,
    pub binary: String,
    pub model_flag: Option<String>,
    pub effort_flag: Option<String>,
    pub full_access_flags: Vec<String>,
    pub full_access_hint: String,
    pub session_arg: Option<SessionArgSpec>,
    pub launch_standard: Vec<String>,
    pub launch_full_access: Vec<String>,
    pub resume_standard: Option<Vec<String>>,
    pub resume_full_access: Option<Vec<String>>,
    pub supports_resume: bool,
}

#[derive(Debug, Clone)]
pub struct EngineTable {
    engines: BTreeMap<String, EngineSpec>,
}

fn non_empty_env_path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key).and_then(|val| {
        let s = val.to_string_lossy();
        let trimmed = s.trim();
        (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
    })
}

/// Resolve the active `engines.json` path at runtime.
///
/// Order:
/// 1. `CODINGHUB_ENGINES_JSON` or `AGENT_PANEL_ENGINES_JSON` env var if non-empty
/// 2. `<data_dir>/engines.json` if it exists (enables per-instance/test overrides without env races)
/// 3. Runtime `CARGO_MANIFEST_DIR` -> `../scripts/engines.json` (when running via `cargo test` / `cargo run`)
/// 4. Ancestors of `current_exe()` (and its `canonicalize()`) checking `scripts/engines.json` & `share/codinghub/scripts/engines.json`
/// 5. `$XDG_DATA_HOME/codinghub/scripts/engines.json` and `<user_home>/.local/share/codinghub/scripts/engines.json`
pub fn resolve_engines_json_path(data_dir: &Path, user_home: &Path) -> Option<PathBuf> {
    resolve_engines_json_path_with(data_dir, user_home, |k| std::env::var_os(k))
}

fn resolve_engines_json_path_with<F>(
    data_dir: &Path,
    user_home: &Path,
    get_env: F,
) -> Option<PathBuf>
where
    F: Fn(&str) -> Option<std::ffi::OsString>,
{
    let non_empty_from = |key: &str| {
        get_env(key).and_then(|val| {
            let s = val.to_string_lossy();
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
        })
    };

    if let Some(p) = non_empty_from("CODINGHUB_ENGINES_JSON")
        .or_else(|| non_empty_from("AGENT_PANEL_ENGINES_JSON"))
    {
        return Some(p);
    }

    if !data_dir.as_os_str().is_empty() {
        let data_override = data_dir.join("engines.json");
        if data_override.is_file() {
            return Some(data_override);
        }
    }

    if let Some(manifest_dir) = non_empty_from("CARGO_MANIFEST_DIR") {
        let repo_engines = manifest_dir.join("../scripts/engines.json");
        if repo_engines.is_file() {
            return Some(repo_engines);
        }
    }

    if let Ok(exe) = std::env::current_exe() {
        let mut roots = vec![exe.clone()];
        if let Ok(canon) = std::fs::canonicalize(&exe) {
            if canon != exe {
                roots.push(canon);
            }
        }
        for root in roots {
            for anc in root.ancestors() {
                let direct = anc.join("scripts/engines.json");
                if direct.is_file() {
                    return Some(direct);
                }
                let shared = anc.join("share/codinghub/scripts/engines.json");
                if shared.is_file() {
                    return Some(shared);
                }
            }
        }
    }

    if let Some(xdg) = non_empty_from("XDG_DATA_HOME") {
        let cand = xdg.join("codinghub/scripts/engines.json");
        if cand.is_file() {
            return Some(cand);
        }
    }

    if !user_home.as_os_str().is_empty() {
        let local_share = user_home.join(".local/share/codinghub/scripts/engines.json");
        if local_share.is_file() {
            return Some(local_share);
        }
    }

    None
}

/// Resolve the runtime path of an engine's configured `paneLauncher` (e.g.
/// `codex-pane-launch.sh`), checking the directory alongside the active
/// `engines.json` first and falling back to `<data_dir>/scripts`,
/// `<data_dir>/../scripts`, `CARGO_MANIFEST_DIR/../scripts`, `current_exe()`
/// ancestors, `$XDG_DATA_HOME/codinghub/scripts`, and `<user_home>/.local/share/codinghub/scripts`.
pub fn resolve_pane_launcher_from_paths(
    data_dir: &Path,
    user_home: &Path,
    agent: AgentKind,
) -> Option<PathBuf> {
    let table = load_for_paths(data_dir, user_home)
        .ok()
        .unwrap_or_else(load_default);
    let launcher = table
        .spec_for(agent)
        .and_then(|s| s.pane_launcher.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    if launcher.contains("..") {
        return None;
    }
    let launcher_path = Path::new(launcher);
    if launcher_path.is_absolute() {
        return launcher_path.is_file().then(|| launcher_path.to_path_buf());
    }

    if let Some(engines_path) = resolve_engines_json_path(data_dir, user_home) {
        if let Some(parent) = engines_path.parent() {
            let sibling = parent.join(launcher);
            if sibling.is_file() {
                return Some(sibling);
            }
        }
    }

    if !data_dir.as_os_str().is_empty() {
        for cand in [
            data_dir.join("scripts").join(launcher),
            data_dir.join("../scripts").join(launcher),
        ] {
            if cand.is_file() {
                return Some(cand);
            }
        }
    }

    if let Some(manifest_dir) = non_empty_env_path("CARGO_MANIFEST_DIR") {
        let cand = manifest_dir.join("../scripts").join(launcher);
        if cand.is_file() {
            return Some(cand);
        }
    }

    if let Ok(exe) = std::env::current_exe() {
        let mut roots = vec![exe.clone()];
        if let Ok(canon) = std::fs::canonicalize(&exe) {
            if canon != exe {
                roots.push(canon);
            }
        }
        for root in roots {
            for anc in root.ancestors() {
                let direct = anc.join("scripts").join(launcher);
                if direct.is_file() {
                    return Some(direct);
                }
                let shared = anc.join("share/codinghub/scripts").join(launcher);
                if shared.is_file() {
                    return Some(shared);
                }
            }
        }
    }

    if let Some(xdg) = non_empty_env_path("XDG_DATA_HOME") {
        let cand = xdg.join("codinghub/scripts").join(launcher);
        if cand.is_file() {
            return Some(cand);
        }
    }

    if !user_home.as_os_str().is_empty() {
        let cand = user_home
            .join(".local/share/codinghub/scripts")
            .join(launcher);
        if cand.is_file() {
            return Some(cand);
        }
    }

    None
}

fn infer_binary(id: &str, raw: &EngineSpecRaw) -> String {
    if let Some(bin) = raw
        .binary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return bin.to_string();
    }
    let candidates = [
        raw.launch_cmd
            .as_ref()
            .and_then(|c| c.standard.as_deref()),
        raw.resume_cmd
            .as_ref()
            .and_then(|c| c.standard.as_deref()),
        raw.launch_cmd
            .as_ref()
            .and_then(|c| c.full_access.as_deref()),
        raw.resume_cmd
            .as_ref()
            .and_then(|c| c.full_access.as_deref()),
    ];
    for tpl in candidates.into_iter().flatten() {
        if let Some(first) = tpl.split_whitespace().next() {
            if !first.starts_with('{') {
                return first.to_string();
            }
        }
    }
    id.to_string()
}

fn expand_template_tokens(
    tpl: Option<&str>,
    binary: &str,
    full_access_flags: &[String],
) -> Option<Vec<String>> {
    let raw = tpl?.trim();
    if raw.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    for tok in raw.split_whitespace() {
        if tok == "{binary}" {
            out.push(binary.to_string());
        } else if tok == "{fullAccessFlags}" {
            out.extend(full_access_flags.iter().cloned());
        } else if tok.contains("{binary}") || tok.contains("{fullAccessFlags}") {
            let replaced = tok
                .replace("{binary}", binary)
                .replace("{fullAccessFlags}", &full_access_flags.join(" "));
            for part in replaced.split_whitespace() {
                out.push(part.to_string());
            }
        } else {
            out.push(tok.to_string());
        }
    }
    (!out.is_empty()).then_some(out)
}

fn normalize_session_arg_spec(
    raw: Option<SessionArgSpec>,
    resume_std: Option<&[String]>,
) -> Option<SessionArgSpec> {
    if let Some(mut spec) = raw {
        if spec.kind == "subcommand" {
            let word = spec
                .word
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("resume")
                .to_string();
            let value_flags = spec
                .value_flags
                .into_iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            return Some(SessionArgSpec {
                kind: "subcommand".to_string(),
                flag: None,
                aliases: Vec::new(),
                word: Some(word),
                value_flags,
            });
        }
        if spec.kind == "flag" || spec.flag.is_some() {
            let flag = spec
                .flag
                .take()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())?;
            let aliases = spec
                .aliases
                .into_iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            return Some(SessionArgSpec {
                kind: "flag".to_string(),
                flag: Some(flag),
                aliases,
                word: None,
                value_flags: Vec::new(),
            });
        }
    }

    if let Some(tokens) = resume_std {
        if let Some(id_idx) = tokens.iter().position(|t| t.contains("{id}")) {
            if id_idx >= 1 {
                let prev = &tokens[id_idx - 1];
                if prev.starts_with('-') {
                    return Some(SessionArgSpec {
                        kind: "flag".to_string(),
                        flag: Some(prev.clone()),
                        aliases: Vec::new(),
                        word: None,
                        value_flags: Vec::new(),
                    });
                }
                return Some(SessionArgSpec {
                    kind: "subcommand".to_string(),
                    flag: None,
                    aliases: Vec::new(),
                    word: Some(prev.clone()),
                    value_flags: Vec::new(),
                });
            }
        }
    }

    None
}

fn strip_placeholder_session_tokens(
    tokens: &[String],
    session_arg: Option<&SessionArgSpec>,
) -> Vec<String> {
    let mut flags: Vec<&str> = Vec::new();
    let mut sub_word: Option<&str> = None;
    if let Some(sa) = session_arg {
        if sa.kind == "flag" {
            if let Some(ref f) = sa.flag {
                flags.push(f.as_str());
            }
            for a in &sa.aliases {
                flags.push(a.as_str());
            }
        } else if sa.kind == "subcommand" {
            sub_word = Some(sa.word.as_deref().unwrap_or("resume"));
        }
    }
    let mut out = Vec::with_capacity(tokens.len());
    let mut i = 0;
    while i < tokens.len() {
        let tok = &tokens[i];
        if tok.contains("{id}") {
            i += 1;
            continue;
        }
        if sub_word.is_some_and(|w| tok == w) {
            i += 1;
            continue;
        }
        if let Some(&hit) = flags
            .iter()
            .find(|&&f| tok == f || tok.starts_with(&format!("{f}=")))
        {
            if tok == hit && i + 1 < tokens.len() && tokens[i + 1].contains("{id}") {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        out.push(tok.clone());
        i += 1;
    }
    out
}

fn diff_flag_tokens(std_toks: &[String], fa_toks: &[String]) -> Vec<String> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for t in std_toks {
        *counts.entry(t.as_str()).or_insert(0) += 1;
    }
    let mut diff = Vec::new();
    for t in fa_toks {
        if let Some(c) = counts.get_mut(t.as_str()) {
            if *c > 0 {
                *c -= 1;
                continue;
            }
        }
        diff.push(t.clone());
    }
    diff
}

fn compile_engine(id: String, raw: EngineSpecRaw) -> EngineSpec {
    let binary = infer_binary(&id, &raw);
    let seat = raw.seat;
    let has_explicit_fa = raw.full_access_flags.is_some();
    let mut fa_flags: Vec<String> = raw
        .full_access_flags
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    let resume_standard = expand_template_tokens(
        raw.resume_cmd.as_ref().and_then(|c| c.standard.as_deref()),
        &binary,
        &fa_flags,
    );
    let resume_full_access = expand_template_tokens(
        raw.resume_cmd
            .as_ref()
            .and_then(|c| c.full_access.as_deref()),
        &binary,
        &fa_flags,
    );
    let session_arg = normalize_session_arg_spec(raw.session_arg, resume_standard.as_deref());

    let raw_launch_std = expand_template_tokens(
        raw.launch_cmd.as_ref().and_then(|c| c.standard.as_deref()),
        &binary,
        &fa_flags,
    );
    let raw_launch_fa = expand_template_tokens(
        raw.launch_cmd
            .as_ref()
            .and_then(|c| c.full_access.as_deref()),
        &binary,
        &fa_flags,
    );

    let mut launch_standard = raw_launch_std.unwrap_or_else(|| {
        resume_standard
            .as_deref()
            .map(|toks| strip_placeholder_session_tokens(toks, session_arg.as_ref()))
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| vec![binary.clone()])
    });
    if launch_standard.is_empty() {
        launch_standard = vec![binary.clone()];
    }

    let mut launch_full_access = raw_launch_fa.unwrap_or_else(|| {
        resume_full_access
            .as_deref()
            .map(|toks| strip_placeholder_session_tokens(toks, session_arg.as_ref()))
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| {
                let mut v = vec![binary.clone()];
                v.extend(fa_flags.iter().cloned());
                v
            })
    });
    if launch_full_access.is_empty() {
        launch_full_access = vec![binary.clone()];
        launch_full_access.extend(fa_flags.iter().cloned());
    }

    if !has_explicit_fa {
        fa_flags = diff_flag_tokens(&launch_standard, &launch_full_access);
    }

    let full_access_hint = fa_flags.join(" ");
    let supports_resume = resume_standard.is_some() || resume_full_access.is_some();

    let aliases = raw
        .aliases
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let hc_agent = raw
        .hc_agent
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let hc_agent_aliases = raw
        .hc_agent_aliases
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let pane_launcher = raw
        .pane_launcher
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let model_flag = raw
        .model_flag
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let effort_flag = raw
        .effort_flag
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    EngineSpec {
        id,
        seat,
        hc_agent,
        hc_agent_aliases,
        aliases,
        pane_launcher,
        binary,
        model_flag,
        effort_flag,
        full_access_flags: fa_flags,
        full_access_hint,
        session_arg,
        launch_standard,
        launch_full_access,
        resume_standard,
        resume_full_access,
        supports_resume,
    }
}

pub fn parse_registry_str(json_str: &str) -> Result<EngineTable> {
    let raw: EngineRegistryRaw =
        serde_json::from_str(json_str).context("failed to parse engines.json")?;
    let mut engines = BTreeMap::new();
    for (id, spec_raw) in raw.engines {
        let compiled = compile_engine(id.clone(), spec_raw);
        engines.insert(id, compiled);
    }
    Ok(EngineTable { engines })
}

pub fn load_from_path(path: &Path) -> Result<EngineTable> {
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read engines.json at {}", path.display()))?;
    parse_registry_str(&content)
        .with_context(|| format!("failed to parse engines.json at {}", path.display()))
}

pub fn load_for_paths(data_dir: &Path, user_home: &Path) -> Result<EngineTable> {
    if let Some(path) = resolve_engines_json_path(data_dir, user_home) {
        load_from_path(&path)
    } else {
        parse_registry_str(BUNDLED_ENGINES_JSON)
    }
}

pub fn load_default() -> EngineTable {
    let home = crate::config::resolve_user_home().unwrap_or_else(|_| PathBuf::new());
    if let Ok(table) = load_for_paths(Path::new(""), &home) {
        return table;
    }
    parse_registry_str(BUNDLED_ENGINES_JSON)
        .expect("bundled scripts/engines.json must be valid JSON")
}

fn push_flag_value_tokens(out: &mut Vec<String>, flag: &str, val: &str) {
    let tokens: Vec<&str> = flag.split_ascii_whitespace().collect();
    let Some((last, head)) = tokens.split_last() else {
        return;
    };
    if last.ends_with('=') {
        for tok in head {
            out.push((*tok).to_string());
        }
        out.push(format!("{last}{val}"));
    } else {
        for tok in tokens {
            out.push(tok.to_string());
        }
        out.push(val.to_string());
    }
}

impl EngineTable {
    pub fn spec_for(&self, agent: AgentKind) -> Option<&EngineSpec> {
        let key = agent.as_str();
        if let Some(spec) = self.engines.get(key) {
            return Some(spec);
        }
        if let Some(spec) = self
            .engines
            .values()
            .find(|s| s.aliases.iter().any(|a| a == key))
        {
            return Some(spec);
        }
        if let Some(spec) = self
            .engines
            .values()
            .find(|s| s.hc_agent.as_deref() == Some(key))
        {
            return Some(spec);
        }
        self.engines
            .values()
            .find(|s| s.hc_agent_aliases.iter().any(|a| a == key))
    }

    pub fn supports_session_resume(&self, agent: AgentKind) -> bool {
        self.spec_for(agent).is_some_and(|s| s.supports_resume)
    }

    /// Seat-capable engines declared by the configuration (`[engine].seat`,
    /// generated from `config/agents/*.toml` into `scripts/engines.json`).
    /// Returned in registry-map (id) order; callers that need the definition
    /// files' `registry_order` re-sort the result themselves.
    pub fn seat_specs(&self) -> Vec<&EngineSpec> {
        self.engines.values().filter(|spec| spec.seat).collect()
    }

    pub fn build_launch_argv(
        &self,
        agent: AgentKind,
        full_access: bool,
        extra_args: &[String],
    ) -> Vec<String> {
        let mut argv = if let Some(spec) = self.spec_for(agent) {
            let base = if full_access {
                &spec.launch_full_access
            } else {
                &spec.launch_standard
            };
            if !base.is_empty() {
                base.clone()
            } else {
                let mut v = vec![spec.binary.clone()];
                if full_access {
                    v.extend(spec.full_access_flags.iter().cloned());
                }
                v
            }
        } else {
            vec![agent.default_binary().to_string()]
        };
        argv.extend(extra_args.iter().cloned());
        argv
    }

    /// Build clean CLI flags for model and reasoning effort according to this
    /// engine's `modelFlag` / `effortFlag` specification, skipping flags already
    /// overridden by `existing_extra_args`.
    pub fn build_runtime_flag_args(
        &self,
        agent: AgentKind,
        model: Option<&str>,
        effort: Option<&str>,
        existing_extra_args: &[String],
    ) -> Vec<String> {
        let mut out = Vec::new();
        let spec = self.spec_for(agent);

        let has_model_override = existing_extra_args.iter().any(|arg| {
            let trimmed = arg.trim();
            trimmed == "--model"
                || trimmed == "-m"
                || trimmed.starts_with("--model=")
                || trimmed.starts_with("-m=")
        });
        if !has_model_override {
            if let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) {
                let flag = spec
                    .and_then(|s| s.model_flag.as_deref())
                    .unwrap_or("--model");
                push_flag_value_tokens(&mut out, flag, m);
            }
        }

        let has_effort_override = existing_extra_args.iter().any(|arg| {
            let trimmed = arg.trim();
            trimmed == "--effort"
                || trimmed == "--thinking"
                || trimmed.starts_with("--effort=")
                || trimmed.starts_with("--thinking=")
                || trimmed.contains("model_reasoning_effort")
                || (trimmed.starts_with('{') && trimmed.contains("effortLevel"))
        });
        if !has_effort_override {
            if let Some(eff) = effort
                .map(str::trim)
                .filter(|s| !s.is_empty() && !matches!(*s, "auto" | "default"))
            {
                if agent == AgentKind::Claude {
                    // I-403（C943 实测）：settings.json 的 env.CLAUDE_CODE_EFFORT_LEVEL
                    // 压过 --effort 旗标与进程 env；唯一实测生效通道是 --settings
                    // 内嵌 env 块（设置优先级高于用户 settings.json）。
                    out.push("--settings".to_string());
                    out.push(
                        serde_json::json!({
                            "env": { "CLAUDE_CODE_EFFORT_LEVEL": eff },
                            "effortLevel": eff
                        })
                        .to_string(),
                    );
                } else if let Some(flag) = spec.and_then(|s| s.effort_flag.as_deref()) {
                    push_flag_value_tokens(&mut out, flag, eff);
                }
            }
        }

        out
    }

    /// 阶段 134 S4：统一单源翻译单次启动的 `model` / `effort` 参数，并返回被忽略的字段清单
    /// （如 `["effort"]`）。
    /// - `claude`：`--model` / `--effort`
    /// - `codex`：`--model` / `-c model_reasoning_effort=`
    /// - `antigravity`：档位并入模型名（`"<model> (<Effort>)"`，不带 `--effort`）；仅有 `effort` 无 `model` 时忽略 `effort`
    /// - `pi` / `omp`：`--model` / `--thinking`
    /// - 其余按 `engines.json`（源自 `config/agents/*.toml`）声明；无对应 flag 的字段忽略并列入 `ignored`。
    pub fn translate_launch_model_effort(
        &self,
        agent: AgentKind,
        model: Option<&str>,
        effort: Option<&str>,
        existing_extra_args: &[String],
    ) -> (Vec<String>, Vec<String>) {
        let mut out = Vec::new();
        let mut ignored = Vec::new();
        let spec = self.spec_for(agent);

        let clean_model = model.map(str::trim).filter(|s| !s.is_empty());
        let clean_effort = effort.map(str::trim).filter(|s| {
            !s.is_empty() && !matches!(s.to_ascii_lowercase().as_str(), "auto" | "default")
        });

        let has_model_override = existing_extra_args.iter().any(|arg| {
            let trimmed = arg.trim();
            trimmed == "--model"
                || trimmed == "-m"
                || trimmed.starts_with("--model=")
                || trimmed.starts_with("-m=")
        });
        let has_effort_override = existing_extra_args.iter().any(|arg| {
            let trimmed = arg.trim();
            trimmed == "--effort"
                || trimmed == "--thinking"
                || trimmed.starts_with("--effort=")
                || trimmed.starts_with("--thinking=")
                || trimmed.contains("model_reasoning_effort")
                || (trimmed.starts_with('{') && trimmed.contains("effortLevel"))
        });

        if agent == AgentKind::Antigravity {
            if let Some(m) = clean_model {
                if has_model_override {
                    ignored.push("model:overridden".to_string());
                    if clean_effort.is_some() {
                        ignored.push("effort:overridden".to_string());
                    }
                } else {
                    let final_model = if let Some(eff) = clean_effort {
                        if m.ends_with(')') {
                            // C551: 模型名已带档位后缀（如 `… (High)`）时保留模型名原档位，
                            // 并把额外传入的 effort 记入 ignored 提示用户未生效。
                            ignored.push("effort".to_string());
                            m.to_string()
                        } else {
                            let eff_label = match eff.to_ascii_lowercase().as_str() {
                                "none" => "None".to_string(),
                                "low" => "Low".to_string(),
                                "medium" => "Medium".to_string(),
                                "high" => "High".to_string(),
                                "xhigh" => "XHigh".to_string(),
                                "max" => "Max".to_string(),
                                _ => {
                                    let mut chars = eff.chars();
                                    match chars.next() {
                                        Some(first) => {
                                            format!("{}{}", first.to_uppercase(), chars.as_str())
                                        }
                                        None => eff.to_string(),
                                    }
                                }
                            };
                            format!("{m} ({eff_label})")
                        }
                    } else {
                        m.to_string()
                    };
                    let flag = spec
                        .and_then(|s| s.model_flag.as_deref())
                        .unwrap_or("--model");
                    push_flag_value_tokens(&mut out, flag, &final_model);
                }
            } else if clean_effort.is_some() {
                ignored.push(if has_model_override {
                    "effort:overridden".to_string()
                } else {
                    "effort".to_string()
                });
            }
            return (out, ignored);
        }

        if let Some(m) = clean_model {
            if let Some(flag) = spec.and_then(|s| s.model_flag.as_deref()) {
                if has_model_override {
                    ignored.push("model:overridden".to_string());
                } else {
                    push_flag_value_tokens(&mut out, flag, m);
                }
            } else {
                ignored.push("model".to_string());
            }
        }

        if let Some(eff) = clean_effort {
            if agent == AgentKind::Claude {
                // I-403（C943 实测）：见 build_runtime_flag_args——走 --settings env 通道。
                if has_effort_override {
                    ignored.push("effort:overridden".to_string());
                } else {
                    out.push("--settings".to_string());
                    out.push(
                        serde_json::json!({
                            "env": { "CLAUDE_CODE_EFFORT_LEVEL": eff },
                            "effortLevel": eff
                        })
                        .to_string(),
                    );
                }
            } else if let Some(flag) = spec.and_then(|s| s.effort_flag.as_deref()) {
                if has_effort_override {
                    ignored.push("effort:overridden".to_string());
                } else {
                    push_flag_value_tokens(&mut out, flag, eff);
                }
            } else {
                ignored.push("effort".to_string());
            }
        }

        (out, ignored)
    }

    pub fn build_resume_argv(
        &self,
        agent: AgentKind,
        session_id: &str,
        full_access: bool,
        extra_args: &[String],
    ) -> Result<Vec<String>> {
        let Some(spec) = self.spec_for(agent).filter(|s| s.supports_resume) else {
            bail!("平台 {agent} 暂不支持原生会话恢复");
        };
        let sid = crate::sessions::validate_session_id(session_id)?;
        let template = if full_access {
            spec.resume_full_access
                .as_ref()
                .or(spec.resume_standard.as_ref())
        } else {
            spec.resume_standard.as_ref()
        };
        let Some(tpl_tokens) = template else {
            bail!("平台 {agent} 暂不支持原生会话恢复");
        };
        let mut argv: Vec<String> = tpl_tokens
            .iter()
            .map(|tok| tok.replace("{id}", &sid))
            .collect();
        argv.extend(extra_args.iter().cloned());
        Ok(argv)
    }

    pub fn extract_session_id_from_argv(
        &self,
        agent: AgentKind,
        argv: &[String],
    ) -> Option<String> {
        if argv.is_empty() {
            return None;
        }
        let spec = self.spec_for(agent)?;
        let sa = spec.session_arg.as_ref()?;
        if sa.kind == "flag" {
            let mut flags: Vec<&str> = Vec::new();
            if let Some(ref f) = sa.flag {
                flags.push(f.as_str());
            }
            for alias in &sa.aliases {
                flags.push(alias.as_str());
            }
            for (idx, arg) in argv.iter().enumerate() {
                for &flag in &flags {
                    if let Some(val) = arg.strip_prefix(&format!("{flag}=")) {
                        if let Ok(sid) = crate::sessions::validate_session_id(val) {
                            return Some(sid);
                        }
                    }
                    if arg == flag {
                        if let Some(next) = argv.get(idx + 1) {
                            if let Ok(sid) = crate::sessions::validate_session_id(next) {
                                return Some(sid);
                            }
                        }
                    }
                }
            }
            return None;
        }
        if sa.kind == "subcommand" {
            let word = sa.word.as_deref().unwrap_or("resume");
            let mut pos = None;
            let mut idx = 0;
            while idx < argv.len() {
                let tok = argv[idx].as_str();
                if tok == "--" {
                    if argv.get(idx + 1).is_some_and(|n| n == word) {
                        pos = Some(idx + 1);
                    }
                    break;
                }
                if tok.starts_with('-') {
                    if !tok.contains('=') && sa.value_flags.iter().any(|vf| vf == tok) {
                        idx += 2;
                    } else {
                        idx += 1;
                    }
                    continue;
                }
                if tok == word {
                    pos = Some(idx);
                    break;
                }
                idx += 1;
            }
            if let Some(pos) = pos {
                let mut i = pos + 1;
                while i < argv.len() {
                    let tok = argv[i].as_str();
                    if tok == "--" {
                        if let Some(next) = argv.get(i + 1) {
                            if let Ok(sid) = crate::sessions::validate_session_id(next) {
                                return Some(sid);
                            }
                        }
                        break;
                    }
                    if tok.starts_with('-') {
                        if !tok.contains('=') && sa.value_flags.iter().any(|vf| vf == tok) {
                            i += 2;
                        } else {
                            i += 1;
                        }
                        continue;
                    }
                    if let Ok(sid) = crate::sessions::validate_session_id(tok) {
                        return Some(sid);
                    }
                    break;
                }
            }
        }
        None
    }

    pub fn wrap_pane_launch_argv(
        &self,
        agent: AgentKind,
        argv: Vec<String>,
        launcher_path: Option<&Path>,
    ) -> Vec<String> {
        if argv.is_empty() {
            return argv;
        }
        let Some(spec) = self.spec_for(agent) else {
            return argv;
        };
        let Some(launcher_name) = spec.pane_launcher.as_deref() else {
            return argv;
        };
        let Some(path) = launcher_path else {
            return argv;
        };
        let first = argv[0].as_str();
        let first_base = Path::new(first)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(first);
        let target_base = Path::new(launcher_name)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(launcher_name);
        if first == path.to_string_lossy().as_ref()
            || first_base == target_base
            || first.ends_with(launcher_name)
        {
            return argv;
        }
        let mut out = Vec::with_capacity(argv.len() + 1);
        out.push(path.display().to_string());
        out.extend(argv);
        out
    }

    pub fn pane_full_access_flags_env(&self, agent: AgentKind) -> Option<String> {
        let spec = self.spec_for(agent)?;
        spec.pane_launcher
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        let flags: Vec<&str> = spec
            .full_access_flags
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        (!flags.is_empty()).then(|| flags.join(" "))
    }

    pub fn launch_meta_map(&self) -> HashMap<AgentKind, EngineLaunchMeta> {
        let mut map = HashMap::with_capacity(AgentKind::ALL.len());
        for agent in AgentKind::ALL {
            let meta = if let Some(spec) = self.spec_for(agent) {
                EngineLaunchMeta {
                    binary: spec.binary.clone(),
                    full_access_flags: spec.full_access_flags.clone(),
                    full_access_hint: spec.full_access_hint.clone(),
                    supports_resume: spec.supports_resume,
                }
            } else {
                EngineLaunchMeta {
                    binary: agent.default_binary().to_string(),
                    full_access_flags: Vec::new(),
                    full_access_hint: String::new(),
                    supports_resume: false,
                }
            };
            map.insert(agent, meta);
        }
        map
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;

    #[test]
    fn bundled_and_repo_engines_json_build_launch_and_resume_for_all_eight_engines() {
        let table = load_default();

        // claude
        assert_eq!(
            table.build_launch_argv(AgentKind::Claude, true, &["--model".into(), "opus".into()]),
            vec!["claude", "--dangerously-skip-permissions", "--model", "opus"]
        );
        assert_eq!(
            table.build_launch_argv(AgentKind::Claude, false, &[]),
            vec!["claude"]
        );
        assert_eq!(
            table
                .build_resume_argv(AgentKind::Claude, "s1", true, &[])
                .unwrap(),
            vec!["claude", "--dangerously-skip-permissions", "--resume", "s1"]
        );
        assert_eq!(
            table
                .build_resume_argv(AgentKind::Claude, "s1", false, &[])
                .unwrap(),
            vec!["claude", "--resume", "s1"]
        );

        // codex
        assert_eq!(
            table.build_launch_argv(AgentKind::Codex, true, &[]),
            vec!["codex", "--dangerously-bypass-approvals-and-sandbox"]
        );
        assert_eq!(
            table.build_launch_argv(AgentKind::Codex, false, &[]),
            vec!["codex"]
        );
        assert_eq!(
            table
                .build_resume_argv(AgentKind::Codex, "c1", true, &[])
                .unwrap(),
            vec![
                "codex",
                "resume",
                "--dangerously-bypass-approvals-and-sandbox",
                "c1"
            ]
        );
        assert_eq!(
            table
                .build_resume_argv(AgentKind::Codex, "c1", false, &[])
                .unwrap(),
            vec!["codex", "resume", "c1"]
        );

        // antigravity -> agy
        assert_eq!(
            table.build_launch_argv(AgentKind::Antigravity, true, &[]),
            vec!["agy", "--dangerously-skip-permissions"]
        );
        assert_eq!(
            table.build_launch_argv(AgentKind::Antigravity, false, &[]),
            vec!["agy"]
        );
        assert_eq!(
            table
                .build_resume_argv(AgentKind::Antigravity, "a1", true, &[])
                .unwrap(),
            vec!["agy", "--dangerously-skip-permissions", "--conversation", "a1"]
        );
        assert_eq!(
            table
                .build_resume_argv(AgentKind::Antigravity, "a1", false, &[])
                .unwrap(),
            vec!["agy", "--conversation", "a1"]
        );

        // zcode
        assert_eq!(
            table.build_launch_argv(AgentKind::Zcode, true, &[]),
            vec!["zcode", "--mode", "yolo"]
        );
        assert_eq!(
            table.build_launch_argv(AgentKind::Zcode, false, &[]),
            vec!["zcode"]
        );
        assert_eq!(
            table
                .build_resume_argv(AgentKind::Zcode, "z1", true, &[])
                .unwrap(),
            vec!["zcode", "--mode", "yolo", "--resume", "z1"]
        );
        assert_eq!(
            table
                .build_resume_argv(AgentKind::Zcode, "z1", false, &[])
                .unwrap(),
            vec!["zcode", "--resume", "z1"]
        );

        // pi
        assert_eq!(
            table.build_launch_argv(AgentKind::Pi, true, &[]),
            vec!["pi"]
        );
        assert_eq!(
            table.build_launch_argv(AgentKind::Pi, false, &[]),
            vec!["pi"]
        );
        assert_eq!(
            table
                .build_resume_argv(AgentKind::Pi, "p1", true, &[])
                .unwrap(),
            vec!["pi", "--session", "p1"]
        );
        assert_eq!(
            table
                .build_resume_argv(AgentKind::Pi, "p1", false, &[])
                .unwrap(),
            vec!["pi", "--session", "p1"]
        );

        // kimi
        assert_eq!(
            table.build_launch_argv(AgentKind::Kimi, true, &[]),
            vec!["kimi", "--auto"]
        );
        assert_eq!(
            table.build_launch_argv(AgentKind::Kimi, false, &[]),
            vec!["kimi"]
        );
        assert_eq!(
            table
                .build_resume_argv(AgentKind::Kimi, "k1", true, &[])
                .unwrap(),
            vec!["kimi", "--auto", "--session", "k1"]
        );
        assert_eq!(
            table
                .build_resume_argv(AgentKind::Kimi, "k1", false, &[])
                .unwrap(),
            vec!["kimi", "--session", "k1"]
        );

        // opencode
        assert_eq!(
            table.build_launch_argv(AgentKind::Opencode, true, &[]),
            vec!["opencode", "--auto"]
        );
        assert_eq!(
            table.build_launch_argv(AgentKind::Opencode, false, &[]),
            vec!["opencode"]
        );
        assert_eq!(
            table
                .build_resume_argv(AgentKind::Opencode, "oc1", true, &[])
                .unwrap(),
            vec!["opencode", "--auto", "--session", "oc1"]
        );
        assert_eq!(
            table
                .build_resume_argv(AgentKind::Opencode, "oc1", false, &[])
                .unwrap(),
            vec!["opencode", "--session", "oc1"]
        );

        // omp
        assert_eq!(
            table.build_launch_argv(AgentKind::Omp, true, &[]),
            vec!["omp", "--auto-approve"]
        );
        assert_eq!(
            table.build_launch_argv(AgentKind::Omp, false, &[]),
            vec!["omp"]
        );
        assert_eq!(
            table
                .build_resume_argv(AgentKind::Omp, "om1", true, &[])
                .unwrap(),
            vec!["omp", "--auto-approve", "--resume", "om1"]
        );
        assert_eq!(
            table
                .build_resume_argv(AgentKind::Omp, "om1", false, &[])
                .unwrap(),
            vec!["omp", "--resume", "om1"]
        );

        // Unregistered engine fallback (gemini)
        assert_eq!(
            table.build_launch_argv(AgentKind::Gemini, true, &["--foo".into()]),
            vec!["gemini", "--foo"]
        );
        assert!(!table.supports_session_resume(AgentKind::Gemini));

        // Meta map covers all AgentKind::ALL
        let meta = table.launch_meta_map();
        assert_eq!(meta.len(), AgentKind::ALL.len());
        assert_eq!(meta[&AgentKind::Antigravity].binary, "agy");
        assert_eq!(
            meta[&AgentKind::Antigravity].full_access_hint,
            "--dangerously-skip-permissions"
        );
        assert_eq!(meta[&AgentKind::Opencode].full_access_hint, "--auto");
        assert_eq!(meta[&AgentKind::Omp].full_access_hint, "--auto-approve");
        assert_eq!(meta[&AgentKind::Gemini].full_access_hint, "");
        assert!(!meta[&AgentKind::Gemini].supports_resume);
    }

    #[test]
    fn custom_temp_engines_json_via_data_dir_dynamically_changes_launch_resume_and_meta() {
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&home).unwrap();

        let custom = json!({
            "schemaVersion": 1,
            "engines": {
                "claude": {
                    "kind": "herdrNative",
                    "hcAgent": "claude-code",
                    "binary": "claude-custom",
                    "fullAccessFlags": ["--custom-fast", "yes"],
                    "sessionArg": { "kind": "flag", "flag": "--continue-id", "aliases": ["-C"] },
                    "launchCmd": {
                        "standard": "{binary}",
                        "fullAccess": "{binary} {fullAccessFlags}"
                    },
                    "resumeCmd": {
                        "standard": "{binary} --continue-id {id}",
                        "fullAccess": "{binary} {fullAccessFlags} --continue-id {id}"
                    }
                }
            }
        });
        std::fs::write(
            data_dir.join("engines.json"),
            serde_json::to_string_pretty(&custom).unwrap(),
        )
        .unwrap();

        let table = load_for_paths(&data_dir, &home).unwrap();
        assert_eq!(
            table.build_launch_argv(AgentKind::Claude, true, &["--extra".into()]),
            vec!["claude-custom", "--custom-fast", "yes", "--extra"]
        );
        assert_eq!(
            table.build_launch_argv(AgentKind::Claude, false, &[]),
            vec!["claude-custom"]
        );
        assert_eq!(
            table
                .build_resume_argv(AgentKind::Claude, "ses-9", true, &[])
                .unwrap(),
            vec![
                "claude-custom",
                "--custom-fast",
                "yes",
                "--continue-id",
                "ses-9"
            ]
        );
        assert_eq!(
            table.extract_session_id_from_argv(
                AgentKind::Claude,
                &["claude-custom".into(), "-C".into(), "ses-9".into()]
            ),
            Some("ses-9".into())
        );
        let meta = table.launch_meta_map();
        assert_eq!(meta[&AgentKind::Claude].binary, "claude-custom");
        assert_eq!(
            meta[&AgentKind::Claude].full_access_flags,
            vec!["--custom-fast", "yes"]
        );
        assert_eq!(meta[&AgentKind::Claude].full_access_hint, "--custom-fast yes");
        assert!(meta[&AgentKind::Claude].supports_resume);
    }

    #[test]
    fn legacy_engines_json_without_launch_cmd_or_full_access_flags_gracefully_derives() {
        let legacy = json!({
            "schemaVersion": 1,
            "engines": {
                "zcode": {
                    "kind": "customShell",
                    "resumeCmd": {
                        "standard": "zcode --resume {id}",
                        "fullAccess": "zcode --test-mode fast --resume {id}"
                    }
                }
            }
        });
        let table = parse_registry_str(&legacy.to_string()).unwrap();
        assert_eq!(
            table.build_launch_argv(AgentKind::Zcode, true, &[]),
            vec!["zcode", "--test-mode", "fast"]
        );
        assert_eq!(
            table.build_launch_argv(AgentKind::Zcode, false, &[]),
            vec!["zcode"]
        );
        assert_eq!(
            table
                .build_resume_argv(AgentKind::Zcode, "z-1", true, &[])
                .unwrap(),
            vec!["zcode", "--test-mode", "fast", "--resume", "z-1"]
        );
        let meta = table.launch_meta_map();
        assert_eq!(
            meta[&AgentKind::Zcode].full_access_flags,
            vec!["--test-mode", "fast"]
        );
        assert_eq!(meta[&AgentKind::Zcode].full_access_hint, "--test-mode fast");
    }

    #[test]
    fn seat_specs_come_from_engines_json_seat_flags_not_a_hardcoded_list() {
        let table = load_default();
        let ids: Vec<&str> = table.seat_specs().iter().map(|s| s.id.as_str()).collect();
        for expected in ["claude", "codex", "agy", "pi", "opencode", "omp"] {
            assert!(
                ids.contains(&expected),
                "seat engine {expected} missing from {ids:?}"
            );
        }
        assert!(!ids.contains(&"zcode"), "zcode is seat = false: {ids:?}");
        assert!(!ids.contains(&"kimi"), "kimi is seat = false (D-141): {ids:?}");
        assert!(table.spec_for(AgentKind::Claude).unwrap().seat);
        assert!(!table.spec_for(AgentKind::Zcode).unwrap().seat);
        assert!(!table.spec_for(AgentKind::Kimi).unwrap().seat);
        // `effort_flag` passthrough is preserved (#[derive(PartialEq)] on EngineSpec
        // means these must stay stable for launch/rotate consumers).
        assert_eq!(
            table.spec_for(AgentKind::Claude).unwrap().effort_flag.as_deref(),
            Some("--effort")
        );
        assert_eq!(table.spec_for(AgentKind::Kimi).unwrap().effort_flag, None);

        // Custom registries: explicit seat wins, omitted `seat` defaults to false.
        let custom = json!({
            "schemaVersion": 1,
            "engines": {
                "claude": { "seat": true, "binary": "claude", "effortFlag": "--effort" },
                "zcode": { "seat": false, "binary": "zcode" },
                "pi": { "binary": "pi" }
            }
        });
        let parsed = parse_registry_str(&custom.to_string()).unwrap();
        let ids: Vec<&str> = parsed.seat_specs().iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, vec!["claude"]);
        let claude = parsed.spec_for(AgentKind::Claude).unwrap();
        assert!(claude.seat);
        assert_eq!(claude.effort_flag.as_deref(), Some("--effort"));
        assert!(!parsed.spec_for(AgentKind::Pi).unwrap().seat);
    }

    #[test]
    fn codex_pane_launcher_wraps_idempotently_and_extract_handles_remote_before_and_after_resume() {
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let home = tmp.path().join("home");
        fs_create_dirs(&data_dir, &home);

        let table = load_default();
        let codex_spec = table.spec_for(AgentKind::Codex).unwrap();
        assert_eq!(
            codex_spec.pane_launcher.as_deref(),
            Some("codex-pane-launch.sh")
        );
        assert_eq!(
            table.spec_for(AgentKind::Claude).unwrap().pane_launcher,
            None
        );

        let resolved = resolve_pane_launcher_from_paths(&data_dir, &home, AgentKind::Codex)
            .expect("should resolve scripts/codex-pane-launch.sh");
        assert!(resolved.ends_with("codex-pane-launch.sh"));
        assert!(resolved.is_file());
        assert_eq!(
            resolve_pane_launcher_from_paths(&data_dir, &home, AgentKind::Claude),
            None
        );

        // S1 / AT4 invariant: build_launch_argv / build_resume_argv stay pure
        let raw_launch = table.build_launch_argv(AgentKind::Codex, true, &[]);
        assert_eq!(
            raw_launch,
            vec!["codex", "--dangerously-bypass-approvals-and-sandbox"]
        );
        let wrapped =
            table.wrap_pane_launch_argv(AgentKind::Codex, raw_launch.clone(), Some(&resolved));
        assert_eq!(
            wrapped,
            vec![
                resolved.display().to_string(),
                "codex".into(),
                "--dangerously-bypass-approvals-and-sandbox".into()
            ]
        );
        // Idempotent re-wrap
        assert_eq!(
            table.wrap_pane_launch_argv(AgentKind::Codex, wrapped.clone(), Some(&resolved)),
            wrapped
        );
        // Non-codex untouched
        assert_eq!(
            table.wrap_pane_launch_argv(
                AgentKind::Claude,
                vec!["claude".into()],
                Some(&resolved)
            ),
            vec!["claude"]
        );

        let sid = "11111111-2222-3333-4444-555555555555";
        assert_eq!(
            table.extract_session_id_from_argv(
                AgentKind::Codex,
                &[
                    "codex".into(),
                    "--remote".into(),
                    "unix:///tmp/codex-pane-x/codex.sock".into(),
                    "-c".into(),
                    "model_reasoning_effort=high".into(),
                    "resume".into(),
                    sid.into(),
                ]
            ),
            Some(sid.into())
        );
        assert_eq!(
            table.extract_session_id_from_argv(
                AgentKind::Codex,
                &[
                    "codex".into(),
                    "resume".into(),
                    "--remote".into(),
                    "unix:///tmp/codex-pane-x/codex.sock".into(),
                    "-c".into(),
                    "model_reasoning_effort=high".into(),
                    sid.into(),
                ]
            ),
            Some(sid.into())
        );
        assert_eq!(
            table.extract_session_id_from_argv(
                AgentKind::Codex,
                &[
                    "codex".into(),
                    "--model".into(),
                    "resume".into(),
                    "--remote=unix:///tmp/codex-pane-x/codex.sock".into(),
                    "resume".into(),
                    "--remote=unix:///tmp/codex-pane-x/codex.sock".into(),
                    sid.into(),
                ]
            ),
            Some(sid.into())
        );
    }

    fn fs_create_dirs(a: &Path, b: &Path) {
        std::fs::create_dir_all(a).unwrap();
        std::fs::create_dir_all(b).unwrap();
    }

    #[test]
    fn build_runtime_flag_args_respects_engine_specs_and_skips_overrides() {
        let table = load_default();
        assert_eq!(
            table.build_runtime_flag_args(
                AgentKind::Codex,
                Some("gpt-5.3-codex"),
                Some("high"),
                &[],
            ),
            vec![
                "--model",
                "gpt-5.3-codex",
                "-c",
                "model_reasoning_effort=high",
            ]
        );
        assert_eq!(
            table.build_runtime_flag_args(
                AgentKind::Claude,
                Some("claude-opus-4-6"),
                Some("max"),
                &[],
            ),
            vec![
                "--model",
                "claude-opus-4-6",
                "--settings",
                r#"{"effortLevel":"max","env":{"CLAUDE_CODE_EFFORT_LEVEL":"max"}}"#
            ]
        );
        assert_eq!(
            table.build_runtime_flag_args(
                AgentKind::Antigravity,
                Some("gemini-4-neon-high"),
                Some("high"),
                &[],
            ),
            vec!["--model", "gemini-4-neon-high", "--effort", "high"]
        );
        // Kimi has no effortFlag -> model only.
        assert_eq!(
            table.build_runtime_flag_args(
                AgentKind::Kimi,
                Some("kimi-k3"),
                Some("high"),
                &[],
            ),
            vec!["--model", "kimi-k3"]
        );
        // Existing --model / --effort in extraArgs are preserved without duplicates.
        assert_eq!(
            table.build_runtime_flag_args(
                AgentKind::Claude,
                Some("claude-opus-4-6"),
                Some("high"),
                &["--model".into(), "sonnet".into()],
            ),
            vec!["--settings", r#"{"effortLevel":"high","env":{"CLAUDE_CODE_EFFORT_LEVEL":"high"}}"#]
        );
    }

    #[test]
    fn pane_full_access_flags_env_follows_engines_json_and_preserves_explicit_restrictions() {
        let table = load_default();
        assert_eq!(
            table.pane_full_access_flags_env(AgentKind::Codex).as_deref(),
            Some("--dangerously-bypass-approvals-and-sandbox")
        );
        assert_eq!(table.pane_full_access_flags_env(AgentKind::Claude), None);
        assert_eq!(table.pane_full_access_flags_env(AgentKind::Gemini), None);

        // Standard launch/resume with explicit restrictions must never inject full-access flags
        assert_eq!(
            table.build_launch_argv(
                AgentKind::Codex,
                false,
                &[
                    "-s".into(),
                    "read-only".into(),
                    "-a".into(),
                    "on-request".into(),
                ],
            ),
            vec!["codex", "-s", "read-only", "-a", "on-request"]
        );
        assert_eq!(
            table
                .build_resume_argv(
                    AgentKind::Codex,
                    "11111111-2222-3333-4444-555555555555",
                    false,
                    &[
                        "--sandbox".into(),
                        "read-only".into(),
                        "--ask-for-approval".into(),
                        "on-request".into(),
                    ],
                )
                .unwrap(),
            vec![
                "codex",
                "resume",
                "11111111-2222-3333-4444-555555555555",
                "--sandbox",
                "read-only",
                "--ask-for-approval",
                "on-request",
            ]
        );
        assert_eq!(
            table
                .build_resume_argv(
                    AgentKind::Codex,
                    "11111111-2222-3333-4444-555555555555",
                    false,
                    &[
                        "-c".into(),
                        "approval_policy=\"on-request\"".into(),
                        "-c".into(),
                        "sandbox_mode=\"workspace-write\"".into(),
                    ],
                )
                .unwrap(),
            vec![
                "codex",
                "resume",
                "11111111-2222-3333-4444-555555555555",
                "-c",
                "approval_policy=\"on-request\"",
                "-c",
                "sandbox_mode=\"workspace-write\"",
            ]
        );

        // Multi-token fullAccessFlags via custom engines.json + empty fullAccessFlags
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let home = tmp.path().join("home");
        fs_create_dirs(&data_dir, &home);
        let custom = json!({
            "schemaVersion": 1,
            "engines": {
                "codex": {
                    "kind": "herdrNative",
                    "paneLauncher": "codex-pane-launch.sh",
                    "binary": "codex",
                    "fullAccessFlags": ["--custom-fa-1", "--custom-fa-2"],
                    "launchCmd": { "standard": "{binary}", "fullAccess": "{binary} {fullAccessFlags}" },
                    "resumeCmd": { "standard": "{binary} resume {id}", "fullAccess": "{binary} resume {fullAccessFlags} {id}" }
                },
                "claude": {
                    "kind": "herdrNative",
                    "paneLauncher": "claude-pane.sh",
                    "binary": "claude",
                    "fullAccessFlags": []
                }
            }
        });
        std::fs::write(
            data_dir.join("engines.json"),
            serde_json::to_string_pretty(&custom).unwrap(),
        )
        .unwrap();
        let overridden = load_for_paths(&data_dir, &home).unwrap();
        assert_eq!(
            overridden.pane_full_access_flags_env(AgentKind::Codex).as_deref(),
            Some("--custom-fa-1 --custom-fa-2")
        );
        assert_eq!(overridden.pane_full_access_flags_env(AgentKind::Claude), None);

        // resolve_engines_json_path_with prioritizes CODINGHUB_ENGINES_JSON / AGENT_PANEL_ENGINES_JSON
        let env_path = tmp.path().join("env-engines.json");
        let resolved_primary = resolve_engines_json_path_with(&data_dir, &home, |k| {
            (k == "CODINGHUB_ENGINES_JSON").then(|| env_path.as_os_str().to_os_string())
        });
        assert_eq!(resolved_primary.as_deref(), Some(env_path.as_path()));

        let agent_env_path = tmp.path().join("agent-env-engines.json");
        let resolved_secondary = resolve_engines_json_path_with(&data_dir, &home, |k| {
            (k == "AGENT_PANEL_ENGINES_JSON").then(|| agent_env_path.as_os_str().to_os_string())
        });
        assert_eq!(resolved_secondary.as_deref(), Some(agent_env_path.as_path()));
    }

    #[test]
    fn translate_launch_model_effort_covers_every_engine_and_ignored_fields() {
        let table = load_default();

        // claude: --model & --effort（I-403：--effort 旗标本身会被副本 settings.json 的
        // env.CLAUDE_CODE_EFFORT_LEVEL 压过，真实生效靠进程环境覆盖，见 launch/restart env 注入；
        // 此处保持旗标发射与既有契约一致并锁定其存在。）
        let (args, ignored) = table.translate_launch_model_effort(
            AgentKind::Claude,
            Some("haiku"),
            Some("low"),
            &[],
        );
        assert_eq!(
            args,
            vec![
                "--model",
                "haiku",
                "--settings",
                r#"{"effortLevel":"low","env":{"CLAUDE_CODE_EFFORT_LEVEL":"low"}}"#
            ]
        );
        assert!(!args.iter().any(|a| a == "--effort"), "claude effort must ride --settings env channel, not --effort");
        assert!(ignored.is_empty());

        // codex: --model & -c model_reasoning_effort=
        let (args, ignored) = table.translate_launch_model_effort(
            AgentKind::Codex,
            Some("gpt-6-luna"),
            Some("low"),
            &[],
        );
        assert_eq!(
            args,
            vec!["--model", "gpt-6-luna", "-c", "model_reasoning_effort=low"]
        );
        assert!(ignored.is_empty());

        // antigravity: folds effort into model name, no --effort; effort without model is ignored
        let (args, ignored) = table.translate_launch_model_effort(
            AgentKind::Antigravity,
            Some("Gemini 4 Hydrogen"),
            Some("low"),
            &[],
        );
        assert_eq!(args, vec!["--model", "Gemini 4 Hydrogen (Low)"]);
        assert!(ignored.is_empty());

        let (args_pre, ignored_pre) = table.translate_launch_model_effort(
            AgentKind::Antigravity,
            Some("Gemini 4 Hydrogen (Low)"),
            Some("high"),
            &[],
        );
        assert_eq!(args_pre, vec!["--model", "Gemini 4 Hydrogen (Low)"]);
        assert_eq!(ignored_pre, vec!["effort"]);

        // C551: extra_args overrides --model / --effort / model_reasoning_effort → recorded in ignored
        let (args_ov, ignored_ov) = table.translate_launch_model_effort(
            AgentKind::Claude,
            Some("haiku"),
            Some("low"),
            &["--model".to_string(), "opus".to_string(), "--effort=high".to_string()],
        );
        assert!(args_ov.is_empty());
        assert_eq!(ignored_ov, vec!["model:overridden", "effort:overridden"]);

        let (args_agy_ov, ignored_agy_ov) = table.translate_launch_model_effort(
            AgentKind::Antigravity,
            Some("Gemini 4 Hydrogen"),
            Some("low"),
            &["--model=custom".to_string()],
        );
        assert!(args_agy_ov.is_empty());
        assert_eq!(ignored_agy_ov, vec!["model:overridden", "effort:overridden"]);

        let (args_eff_only, ignored_eff_only) = table.translate_launch_model_effort(
            AgentKind::Antigravity,
            None,
            Some("high"),
            &[],
        );
        assert!(args_eff_only.is_empty());
        assert_eq!(ignored_eff_only, vec!["effort"]);

        // pi / omp: --model & --thinking
        let (args, ignored) = table.translate_launch_model_effort(
            AgentKind::Pi,
            Some("opencode-go/muse-ember-1.1-free"),
            Some("low"),
            &[],
        );
        assert_eq!(
            args,
            vec!["--model", "opencode-go/muse-ember-1.1-free", "--thinking", "low"]
        );
        assert!(ignored.is_empty());

        // kimi: supports model only, ignores effort
        let (args, ignored) = table.translate_launch_model_effort(
            AgentKind::Kimi,
            Some("k3"),
            Some("high"),
            &[],
        );
        assert_eq!(args, vec!["--model", "k3"]);
        assert_eq!(ignored, vec!["effort"]);

        // opencode: root command has neither modelFlag nor effortFlag → both ignored
        let (args, ignored) = table.translate_launch_model_effort(
            AgentKind::Opencode,
            Some("opencode-go/muse-ember-1.1-free"),
            Some("low"),
            &[],
        );
        assert!(args.is_empty());
        assert_eq!(ignored, vec!["model", "effort"]);

        // auto/default effort is treated as unset (not reported as ignored)
        let (args, ignored) = table.translate_launch_model_effort(
            AgentKind::Kimi,
            Some("k3"),
            Some("auto"),
            &[],
        );
        assert_eq!(args, vec!["--model", "k3"]);
        assert!(ignored.is_empty());
    }
}
