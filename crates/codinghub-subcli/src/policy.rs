//! Subcli capability policy: reads the single-source
//! `config/subcli-policy.toml` (same file the legacy
//! `scripts/subcli/policy.mjs` reads) and resolves the effective
//! network/tools/directory policy per seat position x role x adapter.
//!
//! The workspace has no `toml` crate locked, so this module parses the
//! restricted policy-TOML subset (sections, strings, booleans,
//! integers, string arrays) with the same validation failures as the
//! JS implementation.

use crate::error::{SubcliError, SubcliResult};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

/// One `[profiles.<position>.<role>]` table.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PolicyProfile {
    /// Whether networking is enabled by default.
    pub network: Option<bool>,
    /// Whether a task file may override `network`.
    pub allow_task_network_override: Option<bool>,
    /// Optional write-scope label (e.g. `worktree`).
    pub write_scope: Option<String>,
}

/// One `[adapters.<name>]` table.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PolicyAdapter {
    /// Tools enabled when networking is on.
    pub network_tools: Vec<String>,
    /// Tools denied for both roles.
    pub denied_tools: Vec<String>,
    /// `permission_map` or `none`.
    pub external_dir_mode: String,
    /// Optional network extension package name (pi).
    pub network_extension_package: String,
    /// Extension entry paths inside the package.
    pub network_extension_entries: Vec<String>,
    /// Whether the network extension is retrieval-only.
    pub network_retrieval_only: Option<bool>,
    /// Provider-scoped model extension allowlist (`provider -> package`).
    pub model_extension_packages: BTreeMap<String, String>,
    /// Entry paths inside each model extension package.
    pub model_extension_entries: Vec<String>,
}

/// Parsed `config/subcli-policy.toml`.
#[derive(Debug, Clone, PartialEq)]
pub struct SubcliPolicyFile {
    /// `schema_version` (must be 1).
    pub schema_version: i64,
    /// `[defaults] allowed_read_dirs`.
    pub allowed_read_dirs: Vec<String>,
    /// `[defaults] forbidden_dirs`.
    pub forbidden_dirs: Vec<String>,
    /// position -> role (`read`/`write`) -> profile.
    pub profiles: BTreeMap<String, BTreeMap<String, PolicyProfile>>,
    /// adapter name -> adapter config.
    pub adapters: BTreeMap<String, PolicyAdapter>,
}

impl Default for SubcliPolicyFile {
    fn default() -> Self {
        Self {
            schema_version: 1,
            allowed_read_dirs: vec![
                "repo".to_string(),
                "ref".to_string(),
                "download".to_string(),
                "tmp".to_string(),
                "release".to_string(),
            ],
            forbidden_dirs: vec![
                "ledger".to_string(),
                "work".to_string(),
                ".agents".to_string(),
                ".ovis".to_string(),
            ],
            profiles: BTreeMap::new(),
            adapters: BTreeMap::new(),
        }
    }
}

fn policy_fail(path: &Path, reason: &str) -> SubcliError {
    SubcliError::for_code(
        crate::error::codes::POLICY_INVALID,
        format!(
            "codinghub subcli 策略文件不合法（{}）：{}",
            path.display(),
            reason
        ),
    )
    .with_reason("invalid_policy")
}

fn is_valid_single_segment_dir_name(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && !value.contains('/')
        && !value.contains('\\')
        && !value.contains('\0')
}

/// Strips a trailing `#` comment that is outside a quoted string.
fn strip_toml_comment(line: &str) -> &str {
    let mut in_str = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_str && ch == '\\' {
            escaped = true;
            continue;
        }
        match ch {
            '"' => in_str = !in_str,
            '#' if !in_str => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn parse_toml_string(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        let inner = &s[1..s.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some(other) => out.push(other),
                    None => out.push('\\'),
                }
            } else {
                out.push(c);
            }
        }
        Some(out)
    } else {
        None
    }
}

/// Parses a TOML string array strictly (C1410 #3): the value must
/// be a bracketed list whose every item is a quoted string.
fn parse_toml_string_array(raw: &str) -> Option<Vec<String>> {
    let s = raw.trim();
    if !s.starts_with('[') || !s.ends_with(']') {
        return None;
    }
    let inner = &s[1..s.len() - 1];
    let mut out = Vec::new();
    let mut current = String::new();
    let mut in_str = false;
    let mut escaped = false;
    let mut parts: Vec<String> = Vec::new();
    for ch in inner.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if in_str && ch == '\\' {
            current.push(ch);
            escaped = true;
            continue;
        }
        match ch {
            '"' => {
                in_str = !in_str;
                current.push(ch);
            }
            ',' if !in_str => {
                parts.push(current.trim().to_string());
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    if in_str {
        return None;
    }
    parts.push(current.trim().to_string());
    for (idx, part) in parts.iter().enumerate() {
        if part.is_empty() {
            // Only a trailing comma (or the empty array) may leave
            // an empty final part.
            if idx == parts.len() - 1 && (out.is_empty() || inner.trim_end().ends_with(',')) {
                continue;
            }
            return None;
        }
        out.push(parse_toml_string(part)?);
    }
    Some(out)
}

/// Parses one TOML scalar/array value strictly (C1410 #3): only
/// quoted strings, booleans, integers and string arrays are in the
/// policy subset; bare words, floats and malformed values fail.
fn parse_toml_value_strict(raw: &str) -> Option<TomlValue> {
    let s = raw.trim();
    if s.starts_with('[') {
        return parse_toml_string_array(s).map(TomlValue::StrArray);
    }
    if s == "true" {
        return Some(TomlValue::Bool(true));
    }
    if s == "false" {
        return Some(TomlValue::Bool(false));
    }
    if s.starts_with('"') {
        // The closing quote must be the last character and inner
        // quotes must be escaped.
        if s.len() < 2 || !s.ends_with('"') {
            return None;
        }
        let inner = &s[1..s.len() - 1];
        let mut escaped = false;
        for ch in inner.chars() {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                return None;
            }
        }
        if escaped {
            return None;
        }
        return parse_toml_string(s).map(TomlValue::Str);
    }
    // Decimal integer (TOML underscores between digits allowed).
    let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
    if !digits.is_empty()
        && digits.chars().all(|c| c.is_ascii_digit() || c == '_')
        && digits.chars().next().is_some_and(|c| c.is_ascii_digit())
        && digits.chars().last().is_some_and(|c| c.is_ascii_digit())
        && !digits.contains("__")
    {
        return s.replace('_', "").parse::<i64>().ok().map(TomlValue::Int);
    }
    None
}

#[derive(Debug, Clone, PartialEq)]
enum TomlValue {
    Str(String),
    Bool(bool),
    Int(i64),
    StrArray(Vec<String>),
}

/// Minimal TOML-subset parser: section headers and `key = value` lines,
/// with multi-line array joining. Strict (C1410 #3, aligned with
/// `scripts/config/toml.mjs`): a non-empty, non-comment line without
/// `=` is an error, duplicate keys and duplicate tables are errors,
/// and values outside the string/bool/int/string-array subset fail.
fn parse_policy_toml_subset(
    text: &str,
    path: &Path,
) -> SubcliResult<BTreeMap<String, BTreeMap<String, TomlValue>>> {
    let mut tables: BTreeMap<String, BTreeMap<String, TomlValue>> = BTreeMap::new();
    let mut seen_tables: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut current = String::new();
    let mut buffer: Option<String> = None;
    for raw_line in text.lines() {
        let line = strip_toml_comment(raw_line).trim();
        if buffer.is_none() && line.is_empty() {
            continue;
        }
        let joined = match &mut buffer {
            Some(buf) => {
                buf.push(' ');
                buf.push_str(line);
                if line.contains(']') {
                    let done = buf.clone();
                    buffer = None;
                    done
                } else {
                    continue;
                }
            }
            None => {
                if line.starts_with('[') && !line.starts_with("[[") {
                    if !line.ends_with(']') {
                        return Err(policy_fail(path, &format!("无法解析章节头: {line}")));
                    }
                    current = line[1..line.len() - 1].trim().to_string();
                    if current.is_empty() {
                        return Err(policy_fail(path, "章节头不能为空"));
                    }
                    if !seen_tables.insert(current.clone()) {
                        return Err(policy_fail(
                            path,
                            &format!("重复表 [{current}]"),
                        ));
                    }
                    tables.entry(current.clone()).or_default();
                    continue;
                }
                if line.starts_with("[[") {
                    return Err(policy_fail(
                        path,
                        &format!("不支持数组表 [[...]]: {line}"),
                    ));
                }
                if line.contains('=') && line.contains('[') && !line.contains(']') {
                    buffer = Some(line.to_string());
                    continue;
                }
                line.to_string()
            }
        };
        let Some((key, raw_value)) = joined.split_once('=') else {
            return Err(policy_fail(
                path,
                &format!("无法解析行（缺少 =）: {joined}"),
            ));
        };
        let key = key.trim();
        let raw_value = raw_value.trim();
        if key.is_empty()
            || !key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return Err(policy_fail(path, &format!("非法键名: \"{key}\"")));
        }
        if raw_value.is_empty() {
            return Err(policy_fail(
                path,
                &format!("键 \"{key}\" 缺少值"),
            ));
        }
        let Some(value) = parse_toml_value_strict(raw_value) else {
            return Err(policy_fail(
                path,
                &format!("键 \"{key}\" 的值类型不合法: {raw_value}"),
            ));
        };
        let table = tables.entry(current.clone()).or_default();
        if table.contains_key(key) {
            return Err(policy_fail(
                path,
                &format!("重复键 \"{key}\"（表 [{current}]）"),
            ));
        }
        table.insert(key.to_string(), value);
    }
    if buffer.is_some() {
        return Err(policy_fail(path, "字符串数组未闭合（缺少 ]）"));
    }
    Ok(tables)
}

fn table_get<'a>(
    tables: &'a BTreeMap<String, BTreeMap<String, TomlValue>>,
    section: &str,
    key: &str,
) -> Option<&'a TomlValue> {
    tables.get(section).and_then(|t| t.get(key))
}

fn as_bool(value: Option<&TomlValue>) -> Option<bool> {
    match value {
        Some(TomlValue::Bool(b)) => Some(*b),
        _ => None,
    }
}

fn as_string_array(value: Option<&TomlValue>) -> Option<Vec<String>> {
    match value {
        Some(TomlValue::StrArray(a)) => Some(a.clone()),
        _ => None,
    }
}

/// Parses policy TOML text with JS-equivalent validation.
pub fn parse_subcli_policy(text: &str, path: &Path) -> SubcliResult<SubcliPolicyFile> {
    let tables = parse_policy_toml_subset(text, path)?;
    // C1410 #3: schema_version must be the strict integer 1 — a
    // quoted "1" (or any other type/value) is rejected.
    let schema_version = match table_get(&tables, "", "schema_version") {
        Some(TomlValue::Int(n)) => *n,
        _ => i64::MIN,
    };
    if schema_version != 1 {
        let shown = match table_get(&tables, "", "schema_version") {
            Some(TomlValue::Int(n)) => n.to_string(),
            Some(TomlValue::Str(s)) => format!("\"{s}\""),
            Some(TomlValue::Bool(b)) => b.to_string(),
            _ => "null".to_string(),
        };
        return Err(policy_fail(
            path,
            &format!("schema_version 必须为 1，收到: {shown}"),
        ));
    }
    let schema = if tables.contains_key("defaults") {
        Some(())
    } else {
        None
    };
    if schema.is_none() {
        return Err(policy_fail(path, "缺少 [defaults] 表"));
    }
    let allowed = as_string_array(table_get(&tables, "defaults", "allowed_read_dirs"))
        .filter(|a| !a.is_empty());
    let Some(allowed) = allowed else {
        return Err(policy_fail(
            path,
            "defaults.allowed_read_dirs 必须为非空字符串数组",
        ));
    };
    for item in &allowed {
        if !is_valid_single_segment_dir_name(item) {
            return Err(policy_fail(
                path,
                &format!(
                    "defaults.allowed_read_dirs 每项必须为合法单段相对目录名（不含 ..、/、\\ 与空串），收到: \"{item}\""
                ),
            ));
        }
    }
    let forbidden = as_string_array(table_get(&tables, "defaults", "forbidden_dirs"));
    let Some(forbidden) = forbidden else {
        return Err(policy_fail(
            path,
            "defaults.forbidden_dirs 必须为字符串数组",
        ));
    };
    for item in &forbidden {
        if item.is_empty() {
            return Err(policy_fail(
                path,
                "defaults.forbidden_dirs 每项必须为非空字符串",
            ));
        }
    }
    let forbidden_set: std::collections::BTreeSet<&str> =
        forbidden.iter().map(String::as_str).collect();
    for item in &allowed {
        if forbidden_set.contains(item.as_str()) {
            return Err(policy_fail(
                path,
                &format!("allowed_read_dirs 与 forbidden_dirs 不得交叠，冲突项: \"{item}\""),
            ));
        }
    }
    // profiles.default.{read,write} must exist with boolean fields.
    let mut profiles: BTreeMap<String, BTreeMap<String, PolicyProfile>> = BTreeMap::new();
    for (section, table) in &tables {
        let Some(rest) = section.strip_prefix("profiles.") else {
            continue;
        };
        let Some((pos, role)) = rest.split_once('.') else {
            continue;
        };
        // C1410 #3: known profile fields with the wrong type fail.
        if let Some(v) = table.get("network")
            && as_bool(Some(v)).is_none()
        {
            return Err(policy_fail(
                path,
                &format!("profiles.{pos}.{role}.network 必须为布尔值"),
            ));
        }
        if let Some(v) = table.get("allow_task_network_override")
            && as_bool(Some(v)).is_none()
        {
            return Err(policy_fail(
                path,
                &format!(
                    "profiles.{pos}.{role}.allow_task_network_override 必须为布尔值"
                ),
            ));
        }
        if let Some(v) = table.get("write_scope")
            && !matches!(v, TomlValue::Str(_))
        {
            return Err(policy_fail(
                path,
                &format!("profiles.{pos}.{role}.write_scope 必须为字符串"),
            ));
        }
        let profile = PolicyProfile {
            network: as_bool(table.get("network")),
            allow_task_network_override: as_bool(table.get("allow_task_network_override")),
            write_scope: match table.get("write_scope") {
                Some(TomlValue::Str(s)) => Some(s.clone()),
                _ => None,
            },
        };
        profiles
            .entry(pos.to_string())
            .or_default()
            .insert(role.to_string(), profile);
    }
    for role_key in ["read", "write"] {
        let Some(profile) = profiles
            .get("default")
            .and_then(|roles| roles.get(role_key))
        else {
            return Err(policy_fail(
                path,
                &format!("缺少 profiles.default.{role_key} 表"),
            ));
        };
        if profile.network.is_none() {
            return Err(policy_fail(
                path,
                &format!("profiles.default.{role_key}.network 必须为布尔值，收到: null"),
            ));
        }
        if profile.allow_task_network_override.is_none() {
            return Err(policy_fail(
                path,
                &format!(
                    "profiles.default.{role_key}.allow_task_network_override 必须为布尔值，收到: null"
                ),
            ));
        }
    }
    let mut adapters: BTreeMap<String, PolicyAdapter> = BTreeMap::new();
    for (section, table) in &tables {
        let Some(name) = section.strip_prefix("adapters.") else {
            continue;
        };
        // Validate extension fields like policy.mjs.
        if let Some(v) = table.get("network_extension_package") {
            let TomlValue::Str(pkg) = v else {
                return Err(policy_fail(
                    path,
                    &format!("adapters.{name}.network_extension_package 必须为字符串"),
                ));
            };
            if !pkg.is_empty()
                && (pkg.contains("..")
                    || pkg.contains('/')
                    || pkg.contains('\\')
                    || pkg.contains('\0'))
            {
                return Err(policy_fail(
                    path,
                    &format!(
                        "adapters.{name}.network_extension_package 不得含 ..、/、\\ 与空字符，收到: \"{pkg}\""
                    ),
                ));
            }
        }
        if let Some(v) = table.get("network_extension_entries") {
            let Some(entries) = as_string_array(Some(v)) else { return Err(policy_fail(path, &format!("adapters.{name}.network_extension_entries 必须为字符串数组"))); };
            if let Some(item) = entries.iter().find(|i| i.is_empty() || i.contains("..") || i.contains('\0') || Path::new(i).is_absolute()) {
                return Err(policy_fail(path, &format!("adapters.{name}.network_extension_entries 每项必须为非空相对路径（不含 .. 与空字符），收到: \"{item}\"")));
            }
        }
        if let Some(v) = table.get("network_retrieval_only") && as_bool(Some(v)).is_none() { return Err(policy_fail(path, &format!("adapters.{name}.network_retrieval_only 必须为布尔值"))); }
        // C1410 #3: known adapter fields with the wrong type fail.
        for key in ["network_tools", "denied_tools", "network_extension_entries", "model_extension_packages", "model_extension_entries"] {
            if let Some(v) = table.get(key) && as_string_array(Some(v)).is_none() { return Err(policy_fail(path, &format!("adapters.{name}.{key} 必须为字符串数组"))); }
        }
        let mut model_extension_packages = BTreeMap::new();
        for item in as_string_array(table.get("model_extension_packages")).unwrap_or_default() {
            let Some((p, pkg)) = item.split_once('=').map(|(a, b)| (a.trim(), b.trim())) else { return Err(policy_fail(path, &format!("adapters.{name}.model_extension_packages 每项必须为 provider=package，收到: \"{item}\""))); };
            if p.is_empty() || !is_valid_single_segment_dir_name(pkg) { return Err(policy_fail(path, &format!("adapters.{name}.model_extension_packages 项非法: \"{item}\""))); }
            model_extension_packages.insert(p.to_string(), pkg.to_string());
        }
        let model_extension_entries = as_string_array(table.get("model_extension_entries")).unwrap_or_default();
        if let Some(bad) = model_extension_entries.iter().find(|i| i.is_empty() || i.contains("..") || i.contains('\0') || Path::new(i).is_absolute()) { return Err(policy_fail(path, &format!("adapters.{name}.model_extension_entries 每项必须为非空相对路径（不含 .. 与空字符），收到: \"{bad}\""))); }
        if let Some(v) = table.get("external_dir_mode")
            && !matches!(v, TomlValue::Str(_))
        {
            return Err(policy_fail(
                path,
                &format!("adapters.{name}.external_dir_mode 必须为字符串"),
            ));
        }
        adapters.insert(
            name.to_string(),
            PolicyAdapter {
                network_tools: as_string_array(table.get("network_tools")).unwrap_or_default(),
                denied_tools: as_string_array(table.get("denied_tools")).unwrap_or_default(),
                external_dir_mode: match table.get("external_dir_mode") {
                    Some(TomlValue::Str(s)) if s == "permission_map" => {
                        "permission_map".to_string()
                    }
                    _ => "none".to_string(),
                },
                network_extension_package: match table.get("network_extension_package") {
                    Some(TomlValue::Str(s)) => s.clone(),
                    _ => String::new(),
                },
                network_extension_entries: as_string_array(table.get("network_extension_entries"))
                    .unwrap_or_default(),
                network_retrieval_only: as_bool(table.get("network_retrieval_only")),
                model_extension_packages,
                model_extension_entries,
            },
        );
    }
    Ok(SubcliPolicyFile {
        schema_version,
        allowed_read_dirs: allowed,
        forbidden_dirs: forbidden,
        profiles,
        adapters,
    })
}

/// Loads and validates a policy file from disk.
pub fn load_subcli_policy(path: &Path) -> SubcliResult<SubcliPolicyFile> {
    let text = std::fs::read_to_string(path).map_err(|err| {
        SubcliError::for_code(
            crate::error::codes::POLICY_INVALID,
            format!(
                "codinghub subcli 策略文件不存在或不可读：{}（{err}）",
                path.display()
            ),
        )
        .with_reason("policy_not_found")
    })?;
    parse_subcli_policy(&text, path)
}

/// Policy path inside an install root (C1410 #3): the single
/// installed `<install_root>/config/subcli-policy.toml`. Baseline
/// resolution never falls back to a project-local policy file.
pub fn policy_path_for_install(install_root: &Path) -> PathBuf {
    install_root.join("config").join("subcli-policy.toml")
}

/// Normalizes a path lexically (`.`/`..` resolution without touching
/// the filesystem), making relative paths absolute against cwd.
fn lexical_absolutize(path: &Path) -> PathBuf {
    let base: PathBuf = if path.is_absolute() {
        PathBuf::new()
    } else {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"))
    };
    let mut out: Vec<std::ffi::OsString> = Vec::new();
    let mut prefix: Option<std::ffi::OsString> = None;
    for comp in base.components().chain(path.components()) {
        match comp {
            Component::RootDir => {
                out.clear();
                prefix = None;
            }
            Component::Prefix(p) => prefix = Some(p.as_os_str().to_os_string()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(s) => out.push(s.to_os_string()),
        }
    }
    let mut res = PathBuf::new();
    if let Some(p) = prefix {
        res.push(p);
    }
    res.push(std::path::MAIN_SEPARATOR.to_string());
    for seg in out {
        res.push(seg);
    }
    res
}

fn is_within(base: &Path, target: &Path) -> bool {
    let b = lexical_absolutize(base);
    let t = lexical_absolutize(target);
    t == b || t.starts_with(&b)
}

/// Inputs for [`resolve_subcli_policy`].
#[derive(Debug, Clone, Default)]
pub struct ResolvePolicyOpts {
    /// Parent seat position (`leader`/`supervisor`/`verifier`/…).
    pub parent_position: String,
    /// Role string: `read` (default) or `write`.
    pub role: String,
    /// Adapter key (lowercased in resolution).
    pub adapter: String,
    /// Task-file `network:` declaration; `None` = undeclared.
    pub task_network: Option<bool>,
    /// Project root for allowed-dir absolutization.
    pub project_root: PathBuf,
    /// Worktree dir for write role.
    pub worktree_dir: PathBuf,
}

/// Policy rejection (JS `{ ok:false, code, error }`).
#[derive(Debug, Clone, PartialEq)]
pub struct PolicyReject {
    /// Machine code (`INVALID_POLICY_PROFILE` etc.).
    pub code: String,
    /// Human message.
    pub error: String,
}

impl PolicyReject {
    /// Converts to a [`SubcliError`] with `POLICY_INVALID`/2.
    pub fn to_error(&self) -> SubcliError {
        SubcliError::for_code(crate::error::codes::POLICY_INVALID, self.error.clone())
            .with_reason(self.code.clone())
    }
}

/// Successfully resolved effective policy.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedPolicy {
    /// Normalized parent position.
    pub parent_position: String,
    /// Normalized role (`read`/`write`).
    pub role: String,
    /// Normalized adapter key.
    pub adapter: String,
    /// Effective network switch (write always false).
    pub network: bool,
    /// Whether the profile allows task network override.
    pub allow_task_network_override: bool,
    /// Profile write scope label, if any.
    pub write_scope: Option<String>,
    /// Allowed read dir names.
    pub allowed_read_dirs: Vec<String>,
    /// Forbidden dir names.
    pub forbidden_dirs: Vec<String>,
    /// Absolute allowed read dirs.
    pub allowed_read_abs_dirs: Vec<PathBuf>,
    /// Absolute worktree dir (write role only, else empty).
    pub worktree_abs_dir: PathBuf,
    /// Adapter network tools.
    pub network_tools: Vec<String>,
    /// Adapter denied tools.
    pub denied_tools: Vec<String>,
    /// External dir mode (`permission_map`/`none`).
    pub external_dir_mode: String,
    /// Adapter network extension package.
    pub network_extension_package: String,
    /// Adapter network extension entries.
    pub network_extension_entries: Vec<String>,
    /// Retrieval-only flag (default true).
    pub network_retrieval_only: bool,
    /// Provider-scoped model extension allowlist (`provider -> package`).
    pub model_extension_packages: BTreeMap<String, String>,
    /// Model extension entry paths.
    pub model_extension_entries: Vec<String>,
}

/// Resolves the effective policy from a parsed policy file, mirroring
/// `resolveSubcliPolicy` in `scripts/subcli/policy.mjs`.
pub fn resolve_subcli_policy_from(
    policy: &SubcliPolicyFile,
    opts: &ResolvePolicyOpts,
) -> Result<ResolvedPolicy, PolicyReject> {
    let pos_raw = opts.parent_position.trim().to_lowercase();
    let pos = if pos_raw.is_empty() {
        "default".to_string()
    } else {
        pos_raw
    };
    let role = if opts.role == "write" {
        "write"
    } else {
        "read"
    }
    .to_string();
    let adapter_key = opts.adapter.trim().to_lowercase();
    let profile = policy
        .profiles
        .get(&pos)
        .and_then(|roles| roles.get(&role))
        .or_else(|| {
            policy
                .profiles
                .get("default")
                .and_then(|roles| roles.get(&role))
        });
    let Some(profile) = profile else {
        return Err(PolicyReject {
            code: "INVALID_POLICY_PROFILE".to_string(),
            error: format!(
                "codinghub subcli 策略缺少 profiles.default.{role} 表，无法解析席位 \"{pos}\" 的 {role} 能力"
            ),
        });
    };
    if opts.task_network == Some(true) && profile.allow_task_network_override != Some(true) {
        return Err(PolicyReject {
            code: "NETWORK_OVERRIDE_FORBIDDEN".to_string(),
            error: format!("策略禁止在当前席位/角色（{pos}/{role}）开启联网（network: true）"),
        });
    }
    let mut network = opts
        .task_network
        .unwrap_or(profile.network.unwrap_or(false));
    if role == "write" {
        network = false;
    }
    let forbidden_set: std::collections::BTreeSet<&str> =
        policy.forbidden_dirs.iter().map(String::as_str).collect();
    let mut allowed_abs: Vec<PathBuf> = Vec::new();
    if !opts.project_root.as_os_str().is_empty() {
        let root_abs = lexical_absolutize(&opts.project_root);
        for dir_name in &policy.allowed_read_dirs {
            let abs = lexical_absolutize(&root_abs.join(dir_name));
            if !is_within(&root_abs, &abs) || abs == root_abs {
                continue;
            }
            let first = abs
                .strip_prefix(&root_abs)
                .ok()
                .and_then(|rel| rel.components().next())
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .unwrap_or_default();
            if forbidden_set.contains(first.as_str()) {
                continue;
            }
            if allowed_abs.contains(&abs) {
                continue;
            }
            allowed_abs.push(abs);
        }
    }
    let worktree_abs = if role == "write" && !opts.worktree_dir.as_os_str().is_empty() {
        lexical_absolutize(&opts.worktree_dir)
    } else {
        PathBuf::new()
    };
    let adapter_cfg = policy.adapters.get(&adapter_key);
    Ok(ResolvedPolicy {
        parent_position: pos,
        role: role.clone(),
        adapter: adapter_key,
        network,
        allow_task_network_override: profile.allow_task_network_override.unwrap_or(false),
        write_scope: profile.write_scope.clone(),
        allowed_read_dirs: policy.allowed_read_dirs.clone(),
        forbidden_dirs: policy.forbidden_dirs.clone(),
        allowed_read_abs_dirs: allowed_abs,
        worktree_abs_dir: worktree_abs,
        network_tools: adapter_cfg
            .map(|a| a.network_tools.clone())
            .unwrap_or_default(),
        denied_tools: adapter_cfg
            .map(|a| a.denied_tools.clone())
            .unwrap_or_default(),
        external_dir_mode: adapter_cfg
            .map(|a| a.external_dir_mode.clone())
            .unwrap_or_else(|| "none".to_string()),
        network_extension_package: adapter_cfg
            .map(|a| a.network_extension_package.clone())
            .unwrap_or_default(),
        network_extension_entries: adapter_cfg
            .map(|a| a.network_extension_entries.clone())
            .unwrap_or_default(),
        network_retrieval_only: adapter_cfg
            .and_then(|a| a.network_retrieval_only)
            .unwrap_or(true),
        model_extension_packages: adapter_cfg.map(|a| a.model_extension_packages.clone()).unwrap_or_default(),
        model_extension_entries: adapter_cfg.map(|a| a.model_extension_entries.clone()).unwrap_or_default(),
    })
}

/// Loads the policy file at `policy_path` and resolves it.
pub fn resolve_subcli_policy(
    policy_path: &Path,
    opts: &ResolvePolicyOpts,
) -> Result<ResolvedPolicy, SubcliError> {
    let policy = load_subcli_policy(policy_path)?;
    resolve_subcli_policy_from(&policy, opts).map_err(|reject| reject.to_error())
}

/// Locates the pi read-only network extension inside an isolated pi
/// agent directory (`npm/node_modules/<pkg>` then `extensions/<pkg>`),
/// mirroring `resolvePiNetworkExtension`. Returns `None` when absent.
pub fn resolve_pi_network_extension(
    home: Option<&Path>,
    pi_agent_dir: Option<&Path>,
    extension_package: &str,
    extension_entries: &[String],
    override_path: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(ov) = override_path.filter(|p| !p.as_os_str().is_empty()) {
        let abs = lexical_absolutize(ov);
        return abs.is_file().then_some(abs);
    }
    let agent_dir: PathBuf = if let Some(dir) = pi_agent_dir.filter(|p| !p.as_os_str().is_empty()) {
        lexical_absolutize(dir)
    } else if let Some(home) = home.filter(|p| !p.as_os_str().is_empty()) {
        lexical_absolutize(home).join(".pi").join("agent")
    } else {
        return None;
    };
    let pkg = extension_package.trim();
    if !is_valid_single_segment_dir_name(pkg) {
        return None;
    }
    let mut entries: Vec<&String> = Vec::new();
    for item in extension_entries {
        if item.is_empty() || item.contains('\0') || Path::new(item).is_absolute() {
            continue;
        }
        if item.split(['/', '\\']).any(|seg| seg == "..") {
            continue;
        }
        entries.push(item);
    }
    if entries.is_empty() {
        return None;
    }
    for base_root in [
        agent_dir.join("npm").join("node_modules").join(pkg),
        agent_dir.join("extensions").join(pkg),
    ] {
        for entry in &entries {
            let candidate = base_root.join(entry);
            if !is_within(&base_root, &candidate) || candidate == base_root {
                continue;
            }
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}
