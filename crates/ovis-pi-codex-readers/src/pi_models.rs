//! 1:1 Rust port of Ovis `server/pi-models.ts`.
//!
//! Resolves Pi model context windows strictly from on-disk catalogs
//! (`models.json`, `commandcode-models.json`, `models-store.json`).

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::error::{Error, Result};
use crate::js_blank::is_js_whitespace;
use crate::time_util::{ctime_ms_f64, mtime_ms_f64, open_nonblock};

/// Maximum catalog file size read into memory (4 MiB).
pub const MAX_CATALOG_BYTES: u64 = 4 * 1024 * 1024;

type Catalog = HashMap<String, HashMap<String, Option<f64>>>;
type CatalogParser = fn(&Value) -> Option<Catalog>;

/// Strips a UTF-8 BOM, `//` line comments, and trailing commas before `}` or `]` outside strings,
/// then parses JSON.
pub fn parse_jsonc(text: &str) -> Result<Value> {
    let without_bom = text.strip_prefix('\u{FEFF}').unwrap_or(text);

    // Pass 1: strip `//[^\n]*` comments outside double-quoted strings.
    let mut no_comments = String::with_capacity(without_bom.len());
    let mut chars = without_bom.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;

    while let Some(ch) = chars.next() {
        if in_string {
            no_comments.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
        } else if ch == '"' {
            in_string = true;
            no_comments.push(ch);
        } else if ch == '/' && chars.peek() == Some(&'/') {
            chars.next();
            while let Some(&next_ch) = chars.peek() {
                if next_ch == '\n' {
                    break;
                }
                chars.next();
            }
        } else {
            no_comments.push(ch);
        }
    }

    // Pass 2: strip trailing commas followed by optional JS whitespace and `}` or `]` outside strings.
    let mut cleaned = String::with_capacity(no_comments.len());
    let char_vec: Vec<char> = no_comments.chars().collect();
    let mut i = 0_usize;
    in_string = false;
    escaped = false;

    while i < char_vec.len() {
        let ch = char_vec[i];
        if in_string {
            cleaned.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            i += 1;
        } else if ch == '"' {
            in_string = true;
            cleaned.push(ch);
            i += 1;
        } else if ch == ',' {
            let mut j = i + 1;
            while j < char_vec.len() && is_js_whitespace(char_vec[j]) {
                j += 1;
            }
            if j < char_vec.len() && (char_vec[j] == '}' || char_vec[j] == ']') {
                // Drop the comma, keep the whitespace and closing bracket.
                i += 1;
            } else {
                cleaned.push(ch);
                i += 1;
            }
        } else {
            cleaned.push(ch);
            i += 1;
        }
    }

    serde_json::from_str(&cleaned)
        .map_err(|e| Error::InvalidFormat(format!("Malformed Pi models catalog JSON: {e}")))
}

/// Reads a regular file up to [`MAX_CATALOG_BYTES`] using non-blocking open so a FIFO
/// cannot stall the reader thread.
///
/// Returns explicit errors for I/O failures, non-regular files, oversized files,
/// files that grow during read, or invalid UTF-8.
pub fn read_regular_text(path: &Path) -> Result<String> {
    if path.as_os_str().is_empty() {
        return Err(Error::InvalidArgument(
            "Catalog path must not be empty".to_string(),
        ));
    }
    let mut file = open_nonblock(path).map_err(|e| Error::io(path, e))?;
    let stat = file.metadata().map_err(|e| Error::io(path, e))?;
    if !stat.is_file() {
        return Err(Error::InvalidFormat(format!(
            "Catalog path is not a regular file: {}",
            path.display()
        )));
    }
    if stat.len() > MAX_CATALOG_BYTES {
        return Err(Error::BudgetExceeded(format!(
            "Catalog file exceeds {MAX_CATALOG_BYTES} bytes"
        )));
    }
    let expected = usize::try_from(stat.len())
        .map_err(|_| Error::BudgetExceeded("Catalog file size overflow".to_string()))?;
    let mut buf = vec![0_u8; expected + 1];
    let mut length = 0_usize;
    while length < buf.len() {
        let count = file
            .read(&mut buf[length..])
            .map_err(|e| Error::io(path, e))?;
        if count == 0 {
            break;
        }
        length += count;
    }
    if length > expected {
        return Err(Error::ReadPending(
            "Catalog file grew while reading".to_string(),
        ));
    }
    buf.truncate(length);
    String::from_utf8(buf)
        .map_err(|e| Error::InvalidFormat(format!("Catalog file is not valid UTF-8: {e}")))
}

fn positive_finite_window(value: Option<&Value>) -> Option<f64> {
    let num = value?.as_f64()?;
    if num.is_finite() && num > 0.0 {
        Some(num)
    } else {
        None
    }
}

fn windows_from_models_json(
    provider: &serde_json::Map<String, Value>,
) -> HashMap<String, Option<f64>> {
    let mut models: HashMap<String, Option<f64>> = HashMap::new();
    let overrides = provider.get("modelOverrides").and_then(Value::as_object);

    if let Some(list) = provider.get("models").and_then(Value::as_array) {
        for value in list {
            let Some(model) = value.as_object() else {
                continue;
            };
            let Some(id) = model.get("id").and_then(Value::as_str) else {
                continue;
            };
            let override_window = overrides
                .and_then(|o| o.get(id))
                .and_then(Value::as_object)
                .and_then(|o| o.get("contextWindow"))
                .filter(|v| !v.is_null());
            let raw_window = override_window.or_else(|| model.get("contextWindow"));
            models.insert(id.to_string(), positive_finite_window(raw_window));
        }
    }

    if let Some(overrides_obj) = overrides {
        for (id, value) in overrides_obj {
            if models.contains_key(id) {
                continue;
            }
            let Some(override_obj) = value.as_object() else {
                continue;
            };
            if let Some(window) = positive_finite_window(override_obj.get("contextWindow")) {
                models.insert(id.clone(), Some(window));
            }
        }
    }

    models
}

fn windows_from_flat_list(list: Option<&Value>) -> HashMap<String, Option<f64>> {
    let mut models = HashMap::new();
    let Some(arr) = list.and_then(Value::as_array) else {
        return models;
    };
    for value in arr {
        let Some(model) = value.as_object() else {
            continue;
        };
        let Some(id) = model.get("id").and_then(Value::as_str) else {
            continue;
        };
        if let Some(window) = positive_finite_window(model.get("contextWindow")) {
            models.insert(id.to_string(), Some(window));
        }
    }
    models
}

fn models_json_catalog(parsed: &Value) -> Option<Catalog> {
    let providers = parsed.as_object()?.get("providers")?.as_object()?;
    let mut by_provider = HashMap::new();
    for (id, provider) in providers {
        let Some(provider_obj) = provider.as_object() else {
            continue;
        };
        by_provider.insert(id.clone(), windows_from_models_json(provider_obj));
    }
    Some(by_provider)
}

fn commandcode_catalog(parsed: &Value) -> Option<Catalog> {
    let models_val = parsed.as_object()?.get("models")?;
    if !models_val.is_array() {
        return None;
    }
    let mut by_provider = HashMap::new();
    by_provider.insert(
        "commandcode".to_string(),
        windows_from_flat_list(Some(models_val)),
    );
    Some(by_provider)
}

fn models_store_catalog(parsed: &Value) -> Option<Catalog> {
    let obj = parsed.as_object()?;
    let mut by_provider = HashMap::new();
    let mut found = false;
    for (id, value) in obj {
        let Some(provider) = value.as_object() else {
            continue;
        };
        let Some(models_val) = provider.get("models") else {
            continue;
        };
        if !models_val.is_array() {
            continue;
        }
        by_provider.insert(id.clone(), windows_from_flat_list(Some(models_val)));
        found = true;
    }
    if found { Some(by_provider) } else { None }
}

/// Resolves Pi's agent directory from an optional `PI_CODING_AGENT_DIR` value and `home_dir`.
#[must_use]
pub fn pi_agent_dir(env_dir: Option<&str>, home_dir: &Path) -> PathBuf {
    match env_dir {
        Some(dir) if !dir.is_empty() => {
            if dir == "~" {
                home_dir.to_path_buf()
            } else if let Some(rest) = dir.strip_prefix("~/") {
                home_dir.join(rest)
            } else {
                PathBuf::from(dir)
            }
        }
        _ => home_dir.join(".pi").join("agent"),
    }
}

/// Returns the version signature `"{mtimeMs}:{ctimeMs}:{size}"` for a catalog file,
/// or `"-"` if the file cannot be stat'ed.
#[must_use]
pub fn catalog_version(path: &Path) -> String {
    match std::fs::metadata(path) {
        Ok(stat) => format!(
            "{}:{}:{}",
            mtime_ms_f64(&stat),
            ctime_ms_f64(&stat),
            stat.len()
        ),
        Err(_) => "-".to_string(),
    }
}

/// Returns the combined version signature of Pi's three on-disk catalogs joined by `"|"`.
#[must_use]
pub fn pi_catalog_version(agent_dir: &Path) -> String {
    const NAMES: [&str; 3] = [
        "models.json",
        "commandcode-models.json",
        "models-store.json",
    ];
    NAMES
        .iter()
        .map(|name| catalog_version(&agent_dir.join(name)))
        .collect::<Vec<_>>()
        .join("|")
}

#[derive(Debug, Clone)]
struct CachedCatalog {
    signature: String,
    by_provider: Option<Catalog>,
}

/// Stateful cache of parsed Pi on-disk model catalogs.
#[derive(Debug, Default)]
pub struct PiModelsCache {
    cache: HashMap<PathBuf, CachedCatalog>,
}

impl PiModelsCache {
    /// Creates an empty model catalog cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Clears all cached catalogs.
    pub fn forget_all(&mut self) {
        self.cache.clear();
    }

    fn read_catalog(&mut self, path: &Path, parser: CatalogParser) -> Option<&Catalog> {
        let stat = std::fs::metadata(path).ok()?;
        if !stat.is_file() {
            return None;
        }
        let signature = format!(
            "{}:{}:{}",
            mtime_ms_f64(&stat),
            ctime_ms_f64(&stat),
            stat.len()
        );
        let needs_reload = self
            .cache
            .get(path)
            .is_none_or(|c| c.signature != signature);
        if needs_reload {
            let text = read_regular_text(path).ok()?;
            let by_provider = parse_jsonc(&text).ok().and_then(|v| parser(&v));
            self.cache.insert(
                path.to_path_buf(),
                CachedCatalog {
                    signature,
                    by_provider,
                },
            );
        }
        self.cache.get(path)?.by_provider.as_ref()
    }

    /// Resolves the context window for `(model, provider)` by consulting Pi's on-disk catalogs
    /// in order (`models.json`, `commandcode-models.json`, `models-store.json`).
    ///
    /// Returns `None` if `provider` is `None` or the model is not resolved by any catalog.
    pub fn context_window(
        &mut self,
        model: &str,
        provider: Option<&str>,
        agent_dir: &Path,
    ) -> Option<f64> {
        let provider_name = provider?;
        const CATALOGS: [(&str, CatalogParser); 3] = [
            ("models.json", models_json_catalog),
            ("commandcode-models.json", commandcode_catalog),
            ("models-store.json", models_store_catalog),
        ];

        for (name, parser) in CATALOGS {
            let path = agent_dir.join(name);
            let Some(catalog) = self.read_catalog(&path, parser) else {
                continue;
            };
            let Some(by_id) = catalog.get(provider_name) else {
                continue;
            };
            if let Some(entry) = by_id.get(model) {
                return *entry;
            }
        }
        None
    }
}
