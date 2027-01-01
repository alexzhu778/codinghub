//! CLI language resolution, persisted `cli.json` (0600 atomic), and the
//! global `--lang` / `--language` flag extraction.
//!
//! Mirrors `cli/chub.mjs:52-270`:
//! priority `--lang` flag > `CODINGHUB_LANG` > `cli.json` >
//! `LC_ALL`/`LC_MESSAGES`/`LANG`/`LANGUAGE` > `en`.

use crate::locales;
use crate::util;
use std::collections::HashMap;
use std::path::PathBuf;

/// Normalizes a raw locale string to `zh`/`en`, or `None` when unrecognized.
pub fn normalize_lang(raw: &str) -> Option<&'static str> {
    let text = raw.trim().to_lowercase();
    if text.is_empty() {
        return None;
    }
    let head = text.split(':').next().unwrap_or("");
    let head = head.split('.').next().unwrap_or("");
    let head = head.split('@').next().unwrap_or("");
    let head = head.replace('_', "-");
    if head.is_empty() {
        return None;
    }
    if head == "zh" || head.starts_with("zh-") {
        Some("zh")
    } else if head == "en" || head.starts_with("en-") || head == "c" || head == "posix" {
        Some("en")
    } else {
        None
    }
}

/// Normalizes a language *preference* (`auto` preserved).
pub fn normalize_preference(raw: &str) -> Option<String> {
    let text = raw.trim().to_lowercase();
    if text == "auto" {
        Some("auto".to_string())
    } else {
        normalize_lang(&text).map(|s| s.to_string())
    }
}

/// `${XDG_CONFIG_HOME|~/.config}/codinghub/cli.json`.
pub fn resolve_config_path(env: &HashMap<String, String>) -> PathBuf {
    let base = match util::env_nonempty(env, "XDG_CONFIG_HOME") {
        Some(v) => PathBuf::from(v),
        None => util::home_dir(env).join(".config"),
    };
    base.join("codinghub").join("cli.json")
}

/// Reads the persisted preference; any failure falls back to `auto`.
pub fn read_config_lang(env: &HashMap<String, String>) -> String {
    let path = resolve_config_path(env);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return "auto".to_string();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return "auto".to_string();
    };
    match value.get("lang").and_then(serde_json::Value::as_str) {
        Some(raw) => normalize_preference(raw).unwrap_or_else(|| "auto".to_string()),
        None => "auto".to_string(),
    }
}

/// Outcome of language resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedLang {
    /// Effective language (`en`/`zh`).
    pub lang: String,
    /// Source layer (`flag`/`env_codinghub`/`config`/`env_locale`/`default`).
    pub source: String,
    /// Persisted preference (`zh`/`en`/`auto`).
    pub configured: String,
}

/// Resolves the effective language with an optional `--lang` flag value.
pub fn resolve_lang(env: &HashMap<String, String>, flag_lang: Option<&str>) -> ResolvedLang {
    let configured = read_config_lang(env);
    if let Some(flag) = flag_lang
        && let Some(lang) = normalize_lang(flag) {
            return ResolvedLang { lang: lang.to_string(), source: "flag".to_string(), configured };
        }
    if let Some(raw) = util::env_nonempty(env, "CODINGHUB_LANG")
        && !raw.trim().eq_ignore_ascii_case("auto")
            && let Some(lang) = normalize_lang(raw) {
                return ResolvedLang { lang: lang.to_string(), source: "env_codinghub".to_string(), configured };
            }
    if configured == "zh" || configured == "en" {
        return ResolvedLang { lang: configured.clone(), source: "config".to_string(), configured };
    }
    for key in ["LC_ALL", "LC_MESSAGES", "LANG", "LANGUAGE"] {
        let Some(raw) = util::env_nonempty(env, key) else { continue };
        if key == "LANGUAGE" {
            for part in raw.split(':') {
                if let Some(lang) = normalize_lang(part) {
                    return ResolvedLang { lang: lang.to_string(), source: "env_locale".to_string(), configured };
                }
            }
            continue;
        }
        if let Some(lang) = normalize_lang(raw) {
            return ResolvedLang { lang: lang.to_string(), source: "env_locale".to_string(), configured };
        }
    }
    ResolvedLang { lang: "en".to_string(), source: "default".to_string(), configured }
}

/// Writes `{"version":1,"lang":...}` pretty-printed to `cli.json` (0600
/// atomic rename). Errors when `pref` is not a valid preference.
pub fn write_config_lang(env: &HashMap<String, String>, pref: &str) -> Result<String, String> {
    let Some(normalized) = normalize_preference(pref) else {
        let lang = resolve_lang(env, None).lang;
        return Err(locales::t(&lang, "error.invalidLangPreference", &[("value", pref.to_string())]));
    };
    let path = resolve_config_path(env);
    let body = format!("{{\n  \"version\": 1,\n  \"lang\": \"{normalized}\"\n}}\n");
    util::write_atomic_0600(&path, &body, false).map_err(|e| e.to_string())?;
    Ok(normalized)
}

/// Flags whose following token is a value and must never be mistaken for
/// the head subcommand or a `--lang` flag.
const KNOWN_VALUE_FLAGS: &[&str] = &[
    "--from", "--type", "--stage", "--id", "--round", "--verdict", "--pass", "--fail", "--block",
    "--code", "--metric", "--role", "--project-root", "--bound-native-id", "--system-code",
    "--idempotency-key", "--wait-timeout-ms", "--external-from", "--summary", "--timeout-ms",
    "--message", "--title", "--to", "--cwd", "--repo", "--model", "--effort", "--engine",
    "--subcli", "--parent", "--task", "--file", "--format", "--limit", "--reason", "--output",
    "--out", "--body-file", "--date", "--days", "--name", "--at", "--after", "--daily",
    "--weekly", "--monthly", "--password", "--store", "--command",
];

const PASSTHROUGH_HEADS: &[&str] = &["subcli", "hc"];

/// Result of global `--lang` extraction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedLang {
    /// Arguments with the global lang flag(s) removed.
    pub argv: Vec<String>,
    /// Normalized flag language, if a valid one was seen.
    pub flag_lang: Option<String>,
    /// Localized error message when the flag was missing/invalid.
    pub error: Option<String>,
}

/// Extracts `--lang`/`--language` (both `--lang=x` and `--lang x` forms)
/// from anywhere before the first passthrough head (`subcli`/`hc`), mirroring
/// `extractGlobalLangFlag` in `chub.mjs`.
pub fn extract_lang_flag(argv: &[String], env: &HashMap<String, String>) -> ExtractedLang {
    let fallback = resolve_lang(env, None).lang;
    let mut stripped: Vec<String> = Vec::new();
    let mut flag_lang: Option<String> = None;
    let mut error: Option<String> = None;
    let mut seen_head: Option<String> = None;
    let mut i = 0usize;
    while i < argv.len() {
        let token = &argv[i];
        if token == "--" {
            stripped.extend_from_slice(&argv[i..]);
            break;
        }
        if seen_head.as_deref().is_some_and(|h| PASSTHROUGH_HEADS.contains(&h)) {
            stripped.extend_from_slice(&argv[i..]);
            break;
        }
        let (is_lang, inline) = if token == "--lang" || token == "--language" {
            (true, None)
        } else if let Some(v) = token.strip_prefix("--lang=") {
            (true, Some(v.to_string()))
        } else if let Some(v) = token.strip_prefix("--language=") {
            (true, Some(v.to_string()))
        } else {
            (false, None)
        };
        if !is_lang {
            stripped.push(token.clone());
            let flag_name = token.split('=').next().unwrap_or(token.as_str());
            if KNOWN_VALUE_FLAGS.contains(&flag_name) && !token.contains('=') && i + 1 < argv.len() {
                stripped.push(argv[i + 1].clone());
                i += 1;
            } else if seen_head.is_none() && !token.starts_with('-') {
                seen_head = Some(token.clone());
            }
            i += 1;
            continue;
        }
        let raw_value: Option<String> = match inline {
            Some(v) => Some(v),
            None => {
                if i + 1 < argv.len() && argv[i + 1] != "--" && !argv[i + 1].starts_with('-') {
                    let v = argv[i + 1].clone();
                    i += 1;
                    Some(v)
                } else {
                    None
                }
            }
        };
        if error.is_none() {
            match &raw_value {
                None => {
                    error = Some(locales::t(&fallback, "error.missingLangFlagValue", &[]));
                }
                Some(v) if v.trim().is_empty() => {
                    error = Some(locales::t(&fallback, "error.missingLangFlagValue", &[]));
                }
                Some(v) => match normalize_lang(v) {
                    Some(lang) => flag_lang = Some(lang.to_string()),
                    None => {
                        error = Some(locales::t(&fallback, "error.invalidLangFlag", &[("value", v.clone())]));
                    }
                },
            }
        }
        i += 1;
    }
    ExtractedLang { argv: stripped, flag_lang, error }
}
