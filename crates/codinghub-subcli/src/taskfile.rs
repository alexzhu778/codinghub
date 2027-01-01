//! Task-file parsing: strict YAML frontmatter subset (allowed-key
//! whitelist, no unknown keys, no nested maps, no inline collections),
//! path normalization and the initial-prompt footer builder. Ported
//! from `scripts/subcli/taskfile.mjs`.

use crate::error::{SubcliError, SubcliResult};
use codinghub_rpc_types::subcli::SubcliRole;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const ALLOWED_KEYS: &[&str] = &[
    "title", "role", "cwd", "repo", "timeout", "verify", "files", "rust", "network",
];
const LIST_ONLY_KEYS: &[&str] = &["verify", "files"];
const SCALAR_ONLY_KEYS: &[&str] = &["title", "role", "cwd", "repo", "timeout", "rust", "network"];

fn task_err(message: impl Into<String>) -> SubcliError {
    SubcliError::invalid_params(message).with_reason("taskfile_parse_failed")
}

/// Strips an unquoted inline ` # comment` (quote-aware).
fn strip_inline_comment(raw: &str) -> &str {
    let chars: Vec<(usize, char)> = raw.char_indices().collect();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (idx_pos, (byte_idx, ch)) in chars.iter().enumerate() {
        let c = *ch;
        if escaped {
            escaped = false;
            continue;
        }
        if quote == Some('\'') {
            if c == '\'' {
                quote = None;
            }
            continue;
        }
        if quote == Some('"') {
            if c == '\\' {
                escaped = true;
            } else if c == '"' {
                quote = None;
            }
            continue;
        }
        if c == '\'' || c == '"' {
            quote = Some(c);
            continue;
        }
        if c == '#' && (idx_pos == 0 || chars[idx_pos - 1].1.is_whitespace()) {
            return raw[..*byte_idx].trim_end();
        }
    }
    raw.trim_end()
}

fn unquote_yaml_scalar(raw: &str) -> String {
    let s = raw.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        let inner = &s[1..s.len() - 1];
        if s.starts_with('"') {
            let mut out = String::with_capacity(inner.len());
            let mut it = inner.chars();
            while let Some(c) = it.next() {
                if c == '\\' {
                    match it.next() {
                        Some('n') => out.push('\n'),
                        Some('t') => out.push('\t'),
                        Some('"') => out.push('"'),
                        Some('\\') => out.push('\\'),
                        Some(other) => {
                            out.push('\\');
                            out.push(other);
                        }
                        None => out.push('\\'),
                    }
                } else {
                    out.push(c);
                }
            }
            return out;
        }
        return inner.replace("''", "'");
    }
    s.to_string()
}

#[derive(Debug, Clone, PartialEq)]
enum YamlValue {
    Scalar(String),
    List(Vec<String>),
}

fn parse_frontmatter_yaml(yaml_text: &str) -> SubcliResult<BTreeMap<String, YamlValue>> {
    let mut data: BTreeMap<String, YamlValue> = BTreeMap::new();
    let mut current_list_key: Option<String> = None;
    for (i, raw_line) in yaml_text.lines().enumerate() {
        let line_no = i + 1;
        let clean = strip_inline_comment(raw_line);
        if clean.trim().is_empty() {
            continue;
        }
        // List item: `- item` (leading spaces allowed)
        let trimmed_start = clean.trim_start_matches([' ', '\t']);
        if let Some(rest) = trimmed_start.strip_prefix('-')
            && (rest.is_empty() || rest.starts_with([' ', '\t']))
        {
            let Some(key) = &current_list_key else {
                return Err(task_err(format!(
                    "YAML 第 {line_no} 行：孤立列表项 \"{}\"",
                    clean.trim()
                )));
            };
            let item_val = unquote_yaml_scalar(rest.trim());
            if item_val.is_empty() {
                return Err(task_err(format!("YAML 第 {line_no} 行：列表项不能为空")));
            }
            match data
                .entry(key.clone())
                .or_insert_with(|| YamlValue::List(Vec::new()))
            {
                YamlValue::List(list) => list.push(item_val),
                YamlValue::Scalar(existing) => {
                    let old = std::mem::take(existing);
                    *existing = old;
                }
            }
            continue;
        }
        if clean.starts_with([' ', '\t']) {
            return Err(task_err(format!(
                "YAML 第 {line_no} 行：不支持嵌套缩进语法 \"{}\"",
                clean.trim()
            )));
        }
        let Some((key, rest)) = clean.split_once(':') else {
            return Err(task_err(format!(
                "YAML 第 {line_no} 行：无法解析 \"{}\"",
                clean.trim()
            )));
        };
        let key_ok = !key.is_empty()
            && key
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
        if !key_ok {
            return Err(task_err(format!(
                "YAML 第 {line_no} 行：无法解析 \"{}\"",
                clean.trim()
            )));
        }
        if !ALLOWED_KEYS.contains(&key) {
            return Err(task_err(format!(
                "YAML 第 {line_no} 行：不支持的字段 \"{key}\""
            )));
        }
        if !rest.is_empty() && !rest.starts_with([' ', '\t']) {
            return Err(task_err(format!(
                "YAML 第 {line_no} 行：键 \"{key}:\" 后须有空白或换行"
            )));
        }
        if data.contains_key(key) {
            return Err(task_err(format!(
                "YAML 第 {line_no} 行：重复字段 \"{key}\""
            )));
        }
        let val_trim = rest.trim();
        if val_trim.is_empty() {
            if SCALAR_ONLY_KEYS.contains(&key) {
                data.insert(key.to_string(), YamlValue::Scalar(String::new()));
                current_list_key = None;
            } else {
                data.insert(key.to_string(), YamlValue::List(Vec::new()));
                current_list_key = Some(key.to_string());
            }
            continue;
        }
        current_list_key = None;
        if val_trim == "[]" {
            if !LIST_ONLY_KEYS.contains(&key) {
                return Err(task_err(format!(
                    "YAML 第 {line_no} 行：标量字段 \"{key}\" 不支持列表值 []"
                )));
            }
            data.insert(key.to_string(), YamlValue::List(Vec::new()));
            continue;
        }
        if val_trim.starts_with('{') || val_trim.starts_with('[') {
            return Err(task_err(format!(
                "YAML 第 {line_no} 行：不支持内联集合语法 \"{val_trim}\""
            )));
        }
        let scalar = unquote_yaml_scalar(val_trim);
        if key == "files" || key == "verify" {
            data.insert(key.to_string(), YamlValue::List(vec![scalar]));
        } else {
            data.insert(key.to_string(), YamlValue::Scalar(scalar));
        }
    }
    Ok(data)
}

fn field_scalar<'a>(fields: &'a BTreeMap<String, YamlValue>, key: &str) -> Option<&'a str> {
    match fields.get(key) {
        Some(YamlValue::Scalar(s)) => Some(s.as_str()),
        _ => None,
    }
}

fn field_list(fields: &BTreeMap<String, YamlValue>, key: &str) -> Vec<String> {
    match fields.get(key) {
        Some(YamlValue::List(list)) => list.clone(),
        _ => Vec::new(),
    }
}

/// Normalizes a project-relative path, rejecting absolute paths and
/// `..` escapes (mirrors `normalizeSafeRelPath`).
pub fn normalize_safe_rel_path(
    raw: &str,
    field_name: &str,
    project_root: &Path,
) -> SubcliResult<String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err(task_err(format!("字段 {field_name} 不能为空")));
    }
    if s.contains('\0') || Path::new(s).is_absolute() || s.starts_with('/') || s.starts_with('\\') {
        return Err(task_err(format!(
            "字段 {field_name} 必须为相对项目根的路径: {s}"
        )));
    }
    let root = lexical_clean(project_root);
    let target = lexical_clean(&root.join(s));
    let rel = target
        .strip_prefix(&root)
        .map_err(|_| task_err(format!("字段 {field_name} 越出项目根: {s}")))?;
    let rel_str = rel.to_string_lossy().replace('\\', "/");
    if rel_str.is_empty() {
        Ok(".".to_string())
    } else {
        Ok(rel_str)
    }
}

fn lexical_clean(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Parsed task file.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedTask {
    /// Task title (required, <= 80 chars).
    pub title: String,
    /// Resolved role.
    pub role: SubcliRole,
    /// Working directory relative to project root (`.` for write).
    pub cwd: String,
    /// Repo relative path (default `repo`).
    pub repo: String,
    /// Timeout in minutes.
    pub timeout_minutes: i64,
    /// Verification commands.
    pub verify: Vec<String>,
    /// Allowed file patterns.
    pub files: Vec<String>,
    /// Explicit `rust:` declaration, when present.
    pub rust: Option<bool>,
    /// Whether `rust:` was declared.
    pub rust_explicit: bool,
    /// Explicit `network:` declaration, when present.
    pub network: Option<bool>,
    /// Whether `network:` was declared.
    pub network_explicit: bool,
    /// Markdown body after the frontmatter.
    pub body: String,
    /// Original raw text.
    pub raw_text: String,
    /// Absolute task-file path (load path only).
    pub task_file_path: Option<PathBuf>,
}

/// Options for [`parse_task_markdown`].
#[derive(Debug, Clone, Default)]
pub struct ParseTaskOpts {
    /// Project root for path checks (empty = skip existence checks).
    pub project_root: PathBuf,
    /// `--role` CLI override.
    pub role_override: Option<String>,
    /// Default timeout from roster config.
    pub default_timeout_minutes: i64,
}

/// Parses task markdown text (strict frontmatter + body).
pub fn parse_task_markdown(raw_text: &str, opts: &ParseTaskOpts) -> SubcliResult<ParsedTask> {
    let text = raw_text;
    let stripped = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Some(rest) = stripped.strip_prefix("---") else {
        return Err(task_err(
            "任务单缺少合法 YAML 头部（须以 --- 开头并以 --- 结束）",
        ));
    };
    // First line must be exactly `---` (trailing spaces/tabs allowed).
    let mut lines = rest.split_inclusive('\n');
    let first = lines.next().unwrap_or("");
    let first_core = first.trim_end_matches(['\r', '\n']);
    if !first_core.trim_end_matches([' ', '\t']).is_empty() {
        return Err(task_err(
            "任务单缺少合法 YAML 头部（须以 --- 开头并以 --- 结束）",
        ));
    }
    let after_first: String = lines.collect();
    // Find closing --- line.
    let mut yaml_end: Option<usize> = None;
    let mut body_start: Option<usize> = None;
    let mut offset = 0usize;
    for line in after_first.split_inclusive('\n') {
        let core = line.trim_end_matches(['\r', '\n']);
        if core.trim_end_matches([' ', '\t']) == "---" {
            yaml_end = Some(offset);
            body_start = Some(offset + line.len());
            break;
        }
        offset += line.len();
    }
    let (Some(yaml_end), Some(body_start)) = (yaml_end, body_start) else {
        return Err(task_err(
            "任务单缺少合法 YAML 头部（须以 --- 开头并以 --- 结束）",
        ));
    };
    let yaml_text = &after_first[..yaml_end];
    let body_raw = &after_first[body_start..];
    let fields = parse_frontmatter_yaml(yaml_text)?;
    let body = body_raw
        .trim_start_matches(['\r', '\n'])
        .trim_end()
        .to_string();

    let title = field_scalar(&fields, "title")
        .unwrap_or("")
        .trim()
        .to_string();
    if title.is_empty() {
        return Err(task_err("任务单缺少必填字段 title"));
    }
    let title_len = title.chars().count();
    if title_len > 80 {
        return Err(task_err(format!(
            "任务单 title 超过 80 字上限（当前 {title_len} 字）"
        )));
    }
    if let Some(r) = field_scalar(&fields, "role")
        && !r.is_empty()
        && r != "read"
        && r != "write"
    {
        return Err(task_err(format!(
            "任务单 role 必须为 read 或 write，收到: \"{r}\""
        )));
    }
    let mut role_str: Option<String> = field_scalar(&fields, "role")
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if let Some(ov) = &opts.role_override
        && !ov.is_empty()
    {
        if ov != "read" && ov != "write" {
            return Err(task_err(format!(
                "命令行 --role 必须为 read 或 write，收到: \"{ov}\""
            )));
        }
        role_str = Some(ov.clone());
    }
    let Some(role_str) = role_str else {
        return Err(task_err("任务单缺少 role（须为 read 或 write）"));
    };
    let role = if role_str == "write" {
        SubcliRole::Write
    } else {
        SubcliRole::Read
    };

    let mut timeout_minutes = if opts.default_timeout_minutes != 0 {
        opts.default_timeout_minutes
    } else {
        60
    };
    if let Some(t) = field_scalar(&fields, "timeout")
        && !t.is_empty()
    {
        if !t.chars().all(|c| c.is_ascii_digit()) {
            return Err(task_err(format!(
                "任务单 timeout 必须为 1–240 之间的整数（分钟），收到: \"{t}\""
            )));
        }
        let n: i64 = t.parse().map_err(|_| task_err("任务单 timeout 解析失败"))?;
        if !(1..=240).contains(&n) {
            return Err(task_err(format!(
                "任务单 timeout 超出范围 1–240（分钟），收到: {n}"
            )));
        }
        timeout_minutes = n;
    }

    let has_root = !opts.project_root.as_os_str().is_empty();
    let raw_repo = field_scalar(&fields, "repo")
        .filter(|s| !s.is_empty())
        .unwrap_or("repo");
    let repo_rel = if has_root {
        normalize_safe_rel_path(raw_repo, "repo", &opts.project_root)?
    } else {
        raw_repo.trim().to_string()
    };
    let raw_cwd = field_scalar(&fields, "cwd")
        .filter(|s| !s.is_empty())
        .unwrap_or("repo");
    let cwd_rel = if has_root {
        normalize_safe_rel_path(raw_cwd, "cwd", &opts.project_root)?
    } else {
        raw_cwd.trim().to_string()
    };
    if role == SubcliRole::Read && has_root {
        let abs_cwd = lexical_clean(&opts.project_root.join(&cwd_rel));
        if !abs_cwd.exists() {
            return Err(task_err(format!("read 任务工作目录不存在: {cwd_rel}")));
        }
    }
    let verify = field_list(&fields, "verify");
    let files = field_list(&fields, "files");

    let rust_explicit = fields.contains_key("rust");
    let rust = if rust_explicit {
        match field_scalar(&fields, "rust") {
            Some("true") => Some(true),
            Some("false") => Some(false),
            other => {
                return Err(task_err(format!(
                    "任务单 rust 必须为 true 或 false，收到: \"{}\"",
                    other.unwrap_or("")
                )));
            }
        }
    } else {
        None
    };
    let network_explicit = fields.contains_key("network");
    let network = if network_explicit {
        match field_scalar(&fields, "network") {
            Some("true") => Some(true),
            Some("false") => Some(false),
            other => {
                return Err(task_err(format!(
                    "任务单 network 必须为 true 或 false，收到: \"{}\"",
                    other.unwrap_or("")
                )));
            }
        }
    } else {
        None
    };

    Ok(ParsedTask {
        title,
        role: role.clone(),
        cwd: if role == SubcliRole::Write {
            ".".to_string()
        } else {
            cwd_rel
        },
        repo: repo_rel,
        timeout_minutes,
        verify,
        files,
        rust,
        rust_explicit,
        network,
        network_explicit,
        body,
        raw_text: text.to_string(),
        task_file_path: None,
    })
}

/// Loads a task file from disk and parses it.
pub fn load_task_file(file_path: &Path, opts: &ParseTaskOpts) -> SubcliResult<ParsedTask> {
    let abs_path = lexical_clean(file_path);
    if !abs_path.exists() {
        return Err(task_err(format!(
            "任务单文件不存在: {}",
            file_path.display()
        )));
    }
    let raw_text = std::fs::read_to_string(&abs_path)
        .map_err(|err| task_err(format!("任务单文件读取失败: {err}")))?;
    let mut parsed = parse_task_markdown(&raw_text, opts)?;
    parsed.task_file_path = Some(abs_path);
    Ok(parsed)
}

/// Builds the initial prompt: body + `[subcli 任务约定]` footer.
pub fn build_initial_prompt(
    body: &str,
    job_id: &str,
    role: &str,
    cwd: &str,
    verify: &[String],
    files: &[String],
) -> String {
    let clean_body = body.trim();
    let verify_lines = if verify.is_empty() {
        "  - （无）".to_string()
    } else {
        verify
            .iter()
            .map(|c| format!("  - {c}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let files_text = if files.is_empty() {
        "（未限定）".to_string()
    } else {
        files.join(", ")
    };
    let footer = [
        "---".to_string(),
        "[subcli 任务约定]".to_string(),
        format!("- 任务号：{job_id}"),
        format!("- 角色：{role}"),
        format!("- 工作目录：{cwd}"),
        format!("- 允许改动范围：{files_text}"),
        "- 验收命令清单：".to_string(),
        verify_lines,
        "- NEEDS_CONTEXT 约定：需要决策或信息时请停手并以 NEEDS_CONTEXT: 开头列出问题".to_string(),
    ]
    .join("\n");
    if clean_body.is_empty() {
        footer
    } else {
        format!("{clean_body}\n\n{footer}")
    }
}

fn normalize_scope_path(p: &str) -> String {
    let s = p.trim().replace('\\', "/");
    let s = s.strip_prefix("./").unwrap_or(&s);
    s.trim_start_matches('/').to_string()
}

/// Compiles a scope glob pattern (`*`, `**`, `?`, trailing `/` dir
/// prefix) to a regex, JS-identical semantics.
pub fn compile_file_pattern(raw_pattern: &str) -> Option<regex::Regex> {
    let pat = normalize_scope_path(raw_pattern);
    if pat.is_empty() {
        return None;
    }
    if !pat.contains('*') && !pat.contains('?') {
        if pat.ends_with('/') {
            return regex::Regex::new(&format!("^{}", regex::escape(&pat))).ok();
        }
        // C1410 #6: a non-glob range matches the exact path or a
        // `pat/...` descendant only — never a sibling prefix such
        // as `src/foobar` for pattern `src/foo`.
        return regex::Regex::new(&format!(
            "^(?:{}(?:/.*)?)$",
            regex::escape(&pat)
        ))
        .ok();
    }
    let mut rx = String::from("^");
    let chars: Vec<char> = pat.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '*' {
            if chars.get(i + 1) == Some(&'*') {
                if chars.get(i + 2) == Some(&'/') {
                    rx.push_str("(?:.*/)?");
                    i += 2;
                } else {
                    rx.push_str(".*");
                    i += 1;
                }
            } else {
                rx.push_str("[^/]*");
            }
        } else if ch == '?' {
            rx.push_str("[^/]");
        } else if "\\^$.|+()[]{}".contains(ch) {
            rx.push('\\');
            rx.push(ch);
        } else {
            rx.push(ch);
        }
        i += 1;
    }
    if pat.ends_with('/') {
        rx.push_str(".*");
    }
    rx.push('$');
    regex::Regex::new(&rx).ok()
}

/// Returns changed files not matched by any allowed pattern (empty
/// pattern list = everything allowed, JS semantics).
pub fn find_out_of_scope_files(
    changed_files: &[String],
    allowed_patterns: &[String],
) -> Vec<String> {
    if allowed_patterns.is_empty() || changed_files.is_empty() {
        return Vec::new();
    }
    let matchers: Vec<regex::Regex> = allowed_patterns
        .iter()
        .filter_map(|p| compile_file_pattern(p))
        .collect();
    if matchers.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for raw in changed_files {
        let file = normalize_scope_path(raw);
        if file.is_empty() {
            continue;
        }
        if !matchers.iter().any(|re| re.is_match(&file)) {
            out.push(raw.clone());
        }
    }
    out
}

/// Conservative pattern-overlap test for write-collision gates: true
/// when either pattern (treated as a path/prefix) matches the other,
/// or their literal prefixes before the first glob segment coincide.
pub fn scope_patterns_overlap(a: &str, b: &str) -> bool {
    let pa = normalize_scope_path(a);
    let pb = normalize_scope_path(b);
    if pa.is_empty() || pb.is_empty() {
        return false;
    }
    if pa == pb {
        return true;
    }
    if let Some(re) = compile_file_pattern(&pa)
        && re.is_match(&pb)
    {
        return true;
    }
    if let Some(re) = compile_file_pattern(&pb)
        && re.is_match(&pa)
    {
        return true;
    }
    let literal_prefix = |p: &str| -> String {
        let mut out = String::new();
        for seg in p.split('/') {
            if seg.contains('*') || seg.contains('?') {
                break;
            }
            if !out.is_empty() {
                out.push('/');
            }
            out.push_str(seg);
        }
        out
    };
    let la = literal_prefix(&pa);
    let lb = literal_prefix(&pb);
    !la.is_empty()
        && (la == lb || la.starts_with(&format!("{lb}/")) || lb.starts_with(&format!("{la}/")))
}
