use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Compiled-in fallback copy of `scripts/engines.json`.
pub const BUNDLED_ENGINES_JSON: &str = include_str!("../../../scripts/engines.json");

pub const ENGINES_JSON_ENV: &str = "CODINGHUB_ENGINES_JSON";
pub const AGENT_PANEL_ENGINES_JSON_ENV: &str = "AGENT_PANEL_ENGINES_JSON";

fn non_empty_from<F>(get_env: &F, key: &str) -> Option<PathBuf>
where
    F: Fn(&str) -> Option<OsString>,
{
    get_env(key).and_then(|val| {
        let s = val.to_string_lossy();
        let trimmed = s.trim();
        (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
    })
}

/// Resolve the active `engines.json` path at runtime.
///
/// Order:
/// 1. `CODINGHUB_ENGINES_JSON` or `AGENT_PANEL_ENGINES_JSON` env var if non-empty
/// 2. `<data_dir>/engines.json` if it exists
/// 3. `CARGO_MANIFEST_DIR` -> `../scripts/engines.json` or `../../scripts/engines.json`
/// 4. Ancestors of `current_exe()` (and `canonicalize()`) checking `scripts/engines.json`
///    and `share/codinghub/scripts/engines.json`
/// 5. `$XDG_DATA_HOME/codinghub/scripts/engines.json` and
///    `<user_home>/.local/share/codinghub/scripts/engines.json`
pub fn resolve_engines_json_path(data_dir: &Path, user_home: &Path) -> Option<PathBuf> {
    resolve_engines_json_path_with(data_dir, user_home, |k| std::env::var_os(k))
}

pub fn resolve_engines_json_path_with<F>(
    data_dir: &Path,
    user_home: &Path,
    get_env: F,
) -> Option<PathBuf>
where
    F: Fn(&str) -> Option<OsString>,
{
    if let Some(p) = non_empty_from(&get_env, ENGINES_JSON_ENV)
        .or_else(|| non_empty_from(&get_env, AGENT_PANEL_ENGINES_JSON_ENV))
    {
        return Some(p);
    }

    if !data_dir.as_os_str().is_empty() {
        let data_override = data_dir.join("engines.json");
        if data_override.is_file() {
            return Some(data_override);
        }
    }

    if let Some(manifest_dir) = non_empty_from(&get_env, "CARGO_MANIFEST_DIR") {
        for rel in ["../scripts/engines.json", "../../scripts/engines.json"] {
            let cand = manifest_dir.join(rel);
            if cand.is_file() {
                return Some(cand);
            }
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

    if let Some(xdg) = non_empty_from(&get_env, "XDG_DATA_HOME") {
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

/// Resolve the `scripts/` directory containing `mail/channels/assets/*`.
pub fn resolve_scripts_dir(
    override_engines_json: Option<&Path>,
    data_dir: Option<&Path>,
    user_home: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(path) = override_engines_json {
        if let Some(parent) = path.parent() {
            if parent.join("mail/channels/assets").is_dir() {
                return Some(parent.to_path_buf());
            }
        }
    }

    if let Some(dir) = data_dir {
        if !dir.as_os_str().is_empty() {
            for cand in [dir.join("scripts"), dir.join("../scripts")] {
                if cand.join("mail/channels/assets").is_dir() {
                    return Some(cand);
                }
            }
        }
    }

    if let Some(manifest_dir) = std::env::var_os("CARGO_MANIFEST_DIR") {
        let base = PathBuf::from(manifest_dir);
        for rel in ["../scripts", "../../scripts"] {
            let cand = base.join(rel);
            if cand.join("mail/channels/assets").is_dir() {
                return Some(cand);
            }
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
                let direct = anc.join("scripts");
                if direct.join("mail/channels/assets").is_dir() {
                    return Some(direct);
                }
                let shared = anc.join("share/codinghub/scripts");
                if shared.join("mail/channels/assets").is_dir() {
                    return Some(shared);
                }
            }
        }
    }

    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
        let s = xdg.to_string_lossy();
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            let cand = PathBuf::from(trimmed).join("codinghub/scripts");
            if cand.join("mail/channels/assets").is_dir() {
                return Some(cand);
            }
        }
    }

    if let Some(home) = user_home {
        if !home.as_os_str().is_empty() {
            let cand = home.join(".local/share/codinghub/scripts");
            if cand.join("mail/channels/assets").is_dir() {
                return Some(cand);
            }
        }
    }

    #[cfg(test)]
    {
        let manifest_fallback = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts");
        if manifest_fallback.join("mail/channels/assets").is_dir() {
            return Some(manifest_fallback);
        }
    }

    None
}

/// Load `engines.json` as a raw `serde_json::Value`.
///
/// When `explicit_override` is `Some(path)` (e.g. from `CODINGHUB_ENGINES_JSON`),
/// unreadable or malformed JSON returns `Err` instead of silently falling back.
/// Otherwise, discovered disk overrides fall back to `BUNDLED_ENGINES_JSON` on error.
pub fn load_raw_engines_json(
    explicit_override: Option<&Path>,
    data_dir: Option<&Path>,
    user_home: Option<&Path>,
) -> Result<(Value, Option<PathBuf>)> {
    if let Some(path) = explicit_override {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read engines.json override: {}", path.display()))?;
        let parsed: Value = serde_json::from_str(&text)
            .with_context(|| format!("failed to parse engines.json override: {}", path.display()))?;
        if !parsed.is_object() {
            bail!(
                "engines.json override must be a JSON object: {}",
                path.display()
            );
        }
        return Ok((parsed, Some(path.to_path_buf())));
    }

    let env_override = std::env::var_os(ENGINES_JSON_ENV)
        .or_else(|| std::env::var_os(AGENT_PANEL_ENGINES_JSON_ENV))
        .and_then(|val| {
            let s = val.to_string_lossy();
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
        });

    if let Some(path) = env_override {
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("failed to read engines.json from env: {}", path.display()))?;
        let parsed: Value = serde_json::from_str(&text)
            .with_context(|| format!("failed to parse engines.json from env: {}", path.display()))?;
        if !parsed.is_object() {
            bail!(
                "engines.json from env must be a JSON object: {}",
                path.display()
            );
        }
        return Ok((parsed, Some(path)));
    }

    let empty = Path::new("");
    if let Some(path) = resolve_engines_json_path(data_dir.unwrap_or(empty), user_home.unwrap_or(empty)) {
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Ok(parsed) = serde_json::from_str::<Value>(&text) {
                if parsed.is_object() {
                    return Ok((parsed, Some(path)));
                }
            }
        }
    }

    let bundled: Value =
        serde_json::from_str(BUNDLED_ENGINES_JSON).context("failed to parse bundled engines.json")?;
    Ok((bundled, None))
}

/// How an engine accepts an initial prompt on CLI launch (`[engine.launchPrompt]`, D-153).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LaunchPromptMode {
    Positional,
    Flag,
    #[default]
    No,
}

/// Parsed `[engine.launchPrompt]` specification from `engines.json`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LaunchPromptSpec {
    pub mode: LaunchPromptMode,
    pub flag: String,
}

/// Parse `[engine.launchPrompt]` from a raw engine JSON object (zero engine-name branching).
pub fn parse_launch_prompt_spec(engine_spec: &Value) -> LaunchPromptSpec {
    let Some(lp) = engine_spec.get("launchPrompt").and_then(Value::as_object) else {
        return LaunchPromptSpec::default();
    };
    let mode = match lp.get("mode").and_then(Value::as_str).map(str::trim) {
        Some("positional") => LaunchPromptMode::Positional,
        Some("flag") => LaunchPromptMode::Flag,
        _ => LaunchPromptMode::No,
    };
    let flag = lp
        .get("flag")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    LaunchPromptSpec { mode, flag }
}

/// Resolve `[engine.launchPrompt]` for an engine ID from the active `engines.json`.
pub fn resolve_launch_prompt_spec(engine: &str) -> LaunchPromptSpec {
    let key = engine.trim();
    if key.is_empty() {
        return LaunchPromptSpec::default();
    }
    let Ok((raw, _)) = load_raw_engines_json(None, None, None) else {
        return LaunchPromptSpec::default();
    };
    raw.get("engines")
        .and_then(|e| e.get(key))
        .map(parse_launch_prompt_spec)
        .unwrap_or_default()
}

/// Build CLI tokens for `launch_prompt` purely from `LaunchPromptSpec` (zero engine-name branching).
pub fn launch_prompt_cli_tokens(
    spec: &LaunchPromptSpec,
    prompt: &str,
) -> std::result::Result<Vec<String>, String> {
    if prompt.is_empty() {
        return Ok(Vec::new());
    }
    match spec.mode {
        LaunchPromptMode::Positional => Ok(vec![prompt.to_string()]),
        LaunchPromptMode::Flag => {
            if spec.flag.is_empty() {
                Err("launchPrompt.mode=flag requires non-empty flag".to_string())
            } else {
                Ok(vec![spec.flag.clone(), prompt.to_string()])
            }
        }
        LaunchPromptMode::No => Err("launchPrompt_unsupported_mode_no".to_string()),
    }
}

/// Strip one-shot launch prompt arguments from an argv token list per `LaunchPromptSpec`.
pub fn strip_launch_prompt_args(spec: &LaunchPromptSpec, tokens: &[String]) -> Vec<String> {
    if tokens.is_empty() {
        return Vec::new();
    }
    match spec.mode {
        LaunchPromptMode::No => tokens.to_vec(),
        LaunchPromptMode::Flag => {
            if spec.flag.is_empty() {
                return tokens.to_vec();
            }
            let eq_prefix = format!("{}=", spec.flag);
            let mut out = Vec::with_capacity(tokens.len());
            let mut i = 0;
            while i < tokens.len() {
                if i > 0 && tokens[i] == spec.flag {
                    i += if i + 1 < tokens.len() { 2 } else { 1 };
                    continue;
                }
                if i > 0 && tokens[i].starts_with(&eq_prefix) {
                    i += 1;
                    continue;
                }
                out.push(tokens[i].clone());
                i += 1;
            }
            out
        }
        LaunchPromptMode::Positional => {
            let mut out = Vec::with_capacity(tokens.len());
            out.push(tokens[0].clone());
            let mut i = 1;
            while i < tokens.len() {
                let tok = &tokens[i];
                if tok == "--" {
                    break;
                }
                if tok.starts_with('-') {
                    out.push(tok.clone());
                    let takes_val = !tok.contains('=')
                        && matches!(
                            tok.as_str(),
                            "-m" | "--model" | "--effort" | "-c" | "--config" | "-s" | "--sandbox"
                                | "-a" | "--ask-for-approval" | "-p" | "--profile" | "-C" | "--cd"
                                | "--remote" | "--resume" | "--conversation" | "--settings"
                                | "--permission-mode" | "--add-dir" | "--disallowedTools"
                                | "--enable" | "--disable"
                        );
                    if takes_val && i + 1 < tokens.len() {
                        out.push(tokens[i + 1].clone());
                        i += 2;
                        continue;
                    }
                    i += 1;
                    continue;
                }
                i += 1;
            }
            out
        }
    }
}

#[cfg(test)]
mod launch_prompt_tests {
    use super::*;

    #[test]
    fn resolves_configured_launch_prompt_modes_for_all_engines() {
        let claude = resolve_launch_prompt_spec("claude");
        assert_eq!(claude.mode, LaunchPromptMode::Positional);
        assert_eq!(claude.flag, "");

        let codex = resolve_launch_prompt_spec("codex");
        assert_eq!(codex.mode, LaunchPromptMode::Positional);
        assert_eq!(codex.flag, "");

        let agy = resolve_launch_prompt_spec("agy");
        assert_eq!(agy.mode, LaunchPromptMode::Flag);
        assert_eq!(agy.flag, "-i");

        for other in ["kimi", "omp", "opencode", "pi", "zcode"] {
            let spec = resolve_launch_prompt_spec(other);
            assert_eq!(spec.mode, LaunchPromptMode::No, "engine={other}");
        }
    }

    #[test]
    fn builds_and_strips_launch_prompt_tokens_without_engine_branching() {
        let pos = LaunchPromptSpec { mode: LaunchPromptMode::Positional, flag: String::new() };
        assert_eq!(launch_prompt_cli_tokens(&pos, "hello").unwrap(), vec!["hello"]);
        assert!(launch_prompt_cli_tokens(&pos, "").unwrap().is_empty());
        assert_eq!(
            strip_launch_prompt_args(&pos, &["claude".into(), "--model".into(), "opus".into(), "old prompt".into()]),
            vec!["claude", "--model", "opus"]
        );

        let flg = LaunchPromptSpec { mode: LaunchPromptMode::Flag, flag: "-i".into() };
        assert_eq!(launch_prompt_cli_tokens(&flg, "hello").unwrap(), vec!["-i", "hello"]);
        assert_eq!(
            strip_launch_prompt_args(&flg, &["agy".into(), "--model".into(), "g".into(), "-i".into(), "old prompt".into()]),
            vec!["agy", "--model", "g"]
        );

        let no = LaunchPromptSpec { mode: LaunchPromptMode::No, flag: String::new() };
        assert!(launch_prompt_cli_tokens(&no, "hello").is_err());
        assert!(launch_prompt_cli_tokens(&no, "").unwrap().is_empty());
    }
}
