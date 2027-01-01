use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};

use crate::skill_ignore::SkillIgnore;
use crate::types::{CommandForm, CommandInteraction, CommandSource, SlashCommand};
use crate::yaml::parse_yaml;

pub const MAX_SKILL_BYTES: usize = 64 * 1024;
pub const MAX_WALK_FOLDERS: usize = 4096;

pub fn bare_terminal() -> Vec<CommandForm> {
    vec![CommandForm::bare(CommandInteraction::Terminal)]
}

pub fn bare_none() -> Vec<CommandForm> {
    vec![CommandForm::bare(CommandInteraction::None)]
}

pub fn bare_unknown() -> Vec<CommandForm> {
    vec![CommandForm::bare(CommandInteraction::Unknown)]
}

pub fn bare_other_terminal() -> Vec<CommandForm> {
    vec![
        CommandForm::bare(CommandInteraction::Terminal),
        CommandForm::other(CommandInteraction::Terminal),
    ]
}

pub fn bare_terminal_other_none() -> Vec<CommandForm> {
    vec![
        CommandForm::bare(CommandInteraction::Terminal),
        CommandForm::other(CommandInteraction::None),
    ]
}

pub fn bare_terminal_other_unknown() -> Vec<CommandForm> {
    vec![
        CommandForm::bare(CommandInteraction::Terminal),
        CommandForm::other(CommandInteraction::Unknown),
    ]
}

pub fn bare_other_unknown() -> Vec<CommandForm> {
    vec![
        CommandForm::bare(CommandInteraction::Unknown),
        CommandForm::other(CommandInteraction::Unknown),
    ]
}

pub fn form_map(names: &[&str], form: &[CommandForm]) -> BTreeMap<String, Vec<CommandForm>> {
    names
        .iter()
        .map(|&name| (name.to_string(), form.to_vec()))
        .collect()
}

pub fn string_list(value: Option<&Value>, non_empty: bool) -> Vec<String> {
    let Some(Value::Array(items)) = value else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| item.as_str())
        .filter(|s| !non_empty || !s.is_empty())
        .map(str::to_string)
        .collect()
}

pub fn expand_home(path: &str, home: &str) -> String {
    if path == "~" {
        home.to_string()
    } else if let Some(rest) = path.strip_prefix("~/") {
        join_path(home, rest)
    } else {
        path.to_string()
    }
}

pub fn is_directory(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_dir())
}

/// Reads and parses a JSON file, returning `None` if missing, unreadable, or invalid JSON.
/// Ported from `server/fs-json.ts`.
pub fn read_json_sync(path: &Path) -> Option<Value> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// Reads and parses a JSON file, returning `Ok(None)` on NotFound and `Err` on other read/parse errors.
/// Ported from `server/fs-json.ts`.
pub fn read_json_or_undefined(path: &Path) -> Result<Option<Value>, String> {
    match fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text)
            .map(Some)
            .map_err(|e| e.to_string()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

/// Ported from `server/user-home.ts`.
pub fn environment_home(env: &HashMap<String, String>, platform: &str) -> String {
    if platform == "win32" {
        env.get("USERPROFILE")
            .filter(|s| !s.is_empty())
            .or_else(|| env.get("HOME").filter(|s| !s.is_empty()))
            .cloned()
            .unwrap_or_default()
    } else {
        env.get("HOME")
            .filter(|s| !s.is_empty())
            .cloned()
            .unwrap_or_default()
    }
}

/// Ported from `server/user-home.ts`.
pub fn user_home(
    env: &HashMap<String, String>,
    platform: &str,
    os_homedir: Option<&str>,
) -> String {
    let env_home = environment_home(env, platform);
    if !env_home.is_empty() {
        env_home
    } else if platform == "win32" {
        os_homedir.unwrap_or_default().to_string()
    } else {
        String::new()
    }
}

/// Strips one leading BOM, single-line `//` and multi-line `/* */` comments, and trailing commas,
/// then parses with `serde_json`. Matches `parseJsonc` in `walk.ts`.
pub fn parse_jsonc(text: &str) -> Result<Value, String> {
    let contents = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let stripped = strip_jsonc_comments_and_trailing_commas(contents)?;
    serde_json::from_str(&stripped).map_err(|e| format!("Invalid JSONC: {e}"))
}

fn strip_jsonc_comments_and_trailing_commas(input: &str) -> Result<String, String> {
    // Pass 1: strip comments while preserving strings and newlines
    let bytes = input.as_bytes();
    let mut no_comments = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' {
            no_comments.push('"');
            i += 1;
            while i < bytes.len() {
                let c = bytes[i];
                if c == b'\\' && i + 1 < bytes.len() {
                    let ch1 = input[i..].chars().next().unwrap_or('\\');
                    no_comments.push(ch1);
                    i += ch1.len_utf8();
                    if i < bytes.len() {
                        let ch2 = input[i..].chars().next().unwrap_or(' ');
                        no_comments.push(ch2);
                        i += ch2.len_utf8();
                    }
                    continue;
                }
                let ch = input[i..].chars().next().unwrap_or('"');
                no_comments.push(ch);
                i += ch.len_utf8();
                if ch == '"' {
                    break;
                }
            }
        } else if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
                i += 1;
            }
        } else if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            let mut closed = false;
            while i + 1 < bytes.len() {
                if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    i += 2;
                    closed = true;
                    break;
                }
                if bytes[i] == b'\n' {
                    no_comments.push('\n');
                }
                i += 1;
            }
            if !closed {
                return Err("Invalid JSONC: unclosed block comment".to_string());
            }
        } else {
            let ch = input[i..].chars().next().unwrap_or(' ');
            no_comments.push(ch);
            i += ch.len_utf8();
        }
    }

    // Pass 2: strip trailing commas before `}` or `]` outside strings
    let nb = no_comments.as_bytes();
    let mut out = String::with_capacity(no_comments.len());
    let mut j = 0;
    while j < nb.len() {
        let b = nb[j];
        if b == b'"' {
            out.push('"');
            j += 1;
            while j < nb.len() {
                let c = nb[j];
                if c == b'\\' && j + 1 < nb.len() {
                    let ch1 = no_comments[j..].chars().next().unwrap_or('\\');
                    out.push(ch1);
                    j += ch1.len_utf8();
                    if j < nb.len() {
                        let ch2 = no_comments[j..].chars().next().unwrap_or(' ');
                        out.push(ch2);
                        j += ch2.len_utf8();
                    }
                    continue;
                }
                let ch = no_comments[j..].chars().next().unwrap_or('"');
                out.push(ch);
                j += ch.len_utf8();
                if ch == '"' {
                    break;
                }
            }
        } else if b == b',' {
            // Look ahead past ASCII whitespace for `}` or `]`
            let mut k = j + 1;
            while k < nb.len() && nb[k].is_ascii_whitespace() {
                k += 1;
            }
            if k < nb.len() && (nb[k] == b'}' || nb[k] == b']') {
                // Skip trailing comma
                j += 1;
            } else {
                out.push(',');
                j += 1;
            }
        } else {
            let ch = no_comments[j..].chars().next().unwrap_or(' ');
            out.push(ch);
            j += ch.len_utf8();
        }
    }

    Ok(out)
}

pub fn read_jsonc_object(path: &Path, bounded: bool) -> Map<String, Value> {
    let text = if bounded {
        read_config_text(path, 1024 * 1024).ok()
    } else {
        fs::read_to_string(path).ok()
    };
    let Some(text) = text else {
        return Map::new();
    };
    match parse_jsonc(&text) {
        Ok(val) => plain_object(Some(&val)),
        Err(_) => Map::new(),
    }
}

pub fn plain_object(value: Option<&Value>) -> Map<String, Value> {
    match value {
        Some(Value::Object(map)) => map.clone(),
        _ => Map::new(),
    }
}

pub fn environ_record(env: Option<&[String]>) -> HashMap<String, String> {
    let mut result = HashMap::new();
    for entry in env.unwrap_or(&[]) {
        if let Some(eq) = entry.find('=')
            && eq > 0
        {
            result.insert(entry[..eq].to_string(), entry[eq + 1..].to_string());
        }
    }
    result
}

pub fn environ_value(env: Option<&[String]>, name: &str) -> Option<String> {
    let prefix = format!("{name}=");
    let found = env?.iter().find(|entry| entry.starts_with(&prefix))?;
    let val = &found[prefix.len()..];
    if val.is_empty() {
        None
    } else {
        Some(val.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalkDepth {
    One,
    Recursive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LooseMarkdown {
    None,
    Root,
    Nested,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalkBudget {
    pub folders: isize,
    pub entries: isize,
    pub reads: isize,
}

pub fn create_walk_budget() -> WalkBudget {
    WalkBudget {
        folders: MAX_WALK_FOLDERS as isize,
        entries: 32768,
        reads: 4096,
    }
}

pub struct WalkRules<'a> {
    pub depth: WalkDepth,
    pub loose_markdown: LooseMarkdown,
    pub ignore_files: bool,
    pub require_description: bool,
    pub skip_names: Option<&'a dyn Fn(&str) -> bool>,
    pub below_skills: bool,
    pub unique_folders: bool,
}

impl Default for WalkRules<'_> {
    fn default() -> Self {
        Self {
            depth: WalkDepth::Recursive,
            loose_markdown: LooseMarkdown::Root,
            ignore_files: true,
            require_description: true,
            skip_names: None,
            below_skills: false,
            unique_folders: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct WalkedSkill {
    pub name: String,
    pub description: String,
    pub path: String,
    pub fields: Map<String, Value>,
    pub id: Option<String>,
}

pub fn canonical_file(path: &Path) -> String {
    match fs::canonicalize(path) {
        Ok(p) => p.to_string_lossy().into_owned(),
        Err(_) => resolve_path_buf(path).to_string_lossy().into_owned(),
    }
}

/// Clean lexical path resolution (like Node's `path.resolve` without hitting disk).
pub fn resolve_path_buf(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    normalize_lexical(&abs)
}

pub fn resolve_from(base: &str, target: &str) -> String {
    let t = Path::new(target);
    let combined = if t.is_absolute() {
        t.to_path_buf()
    } else {
        Path::new(base).join(t)
    };
    normalize_lexical(&combined).to_string_lossy().into_owned()
}

pub fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            Component::Normal(c) => out.push(c),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

pub fn join_path(base: &str, child: &str) -> String {
    let joined = Path::new(base).join(child);
    normalize_lexical(&joined).to_string_lossy().into_owned()
}

pub fn relative_path(from: &Path, to: &Path) -> String {
    let from_norm = normalize_lexical(from);
    let to_norm = normalize_lexical(to);
    let f_comps: Vec<Component<'_>> = from_norm.components().collect();
    let t_comps: Vec<Component<'_>> = to_norm.components().collect();
    let mut common = 0;
    while common < f_comps.len() && common < t_comps.len() && f_comps[common] == t_comps[common] {
        common += 1;
    }
    let mut parts: Vec<String> = Vec::new();
    for _ in common..f_comps.len() {
        parts.push("..".to_string());
    }
    for comp in &t_comps[common..] {
        parts.push(comp.as_os_str().to_string_lossy().into_owned());
    }
    parts.join("/")
}

pub fn path_basename(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

pub fn path_basename_strip(path: &str, suffix: &str) -> String {
    let base = path_basename(path);
    base.strip_suffix(suffix).unwrap_or(&base).to_string()
}

pub fn path_dirname(path: &str) -> String {
    let p = Path::new(path);
    match p.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_string_lossy().into_owned(),
        Some(_) => ".".to_string(),
        None => path.to_string(),
    }
}

static FRONTMATTER_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[allow(clippy::expect_used)]
    Regex::new(r"(?s)^\u{FEFF}?---[ \t]*\r?\n(.*?)\r?\n---(?:\s*\r?\n|$)")
        .expect("valid FRONTMATTER regex")
});

static FRONTMATTER_END_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[allow(clippy::expect_used)]
    Regex::new(r"\r?\n---(?:\s*\r?\n|$)").expect("valid FRONTMATTER_END regex")
});

static DESC_LINE_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[allow(clippy::expect_used)]
    Regex::new(r"(?m)^description:[ \t]*(.+?)[ \t\r]*$").expect("valid DESC_LINE regex")
});

static BLOCK_SCALAR_IND_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[allow(clippy::expect_used)]
    Regex::new(r"^[>|][-+]?\d?$").expect("valid BLOCK_SCALAR_IND regex")
});

static NAME_LINE_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[allow(clippy::expect_used)]
    Regex::new(r"(?m)^name:\s*(.+?)[ \t\r]*$").expect("valid NAME_LINE regex")
});

static VALID_SKILL_NAME_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[allow(clippy::expect_used)]
    Regex::new(r"^[\p{L}\p{N}_:-]+$").expect("valid VALID_SKILL_NAME regex")
});

pub fn parse_frontmatter(markdown: &str) -> Option<Map<String, Value>> {
    let caps = FRONTMATTER_RE.captures(markdown)?;
    let header = caps.get(1)?.as_str();
    if header.is_empty() {
        return None;
    }
    match parse_yaml(header) {
        Ok(Value::Object(map)) => Some(map),
        _ => None,
    }
}

/// Opens a regular file without blocking on FIFOs or device files.
fn open_regular(path: &Path) -> io::Result<File> {
    let meta = fs::metadata(path)?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("not a regular file: {}", path.display()),
        ));
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // O_NONBLOCK | O_NOCTTY on Linux (0x800 | 0x100) / macOS (0x4 | 0x20000)
        #[cfg(target_os = "macos")]
        const FLAGS: i32 = 0x0004 | 0x20000;
        #[cfg(not(target_os = "macos"))]
        const FLAGS: i32 = 0x0800 | 0x0100;
        opts.custom_flags(FLAGS);
    }
    let file = opts.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("not a regular file: {}", path.display()),
        ));
    }
    Ok(file)
}

/// A config file read whole, only when it is a regular file of at most `max_bytes`.
pub fn read_config_text(path: &Path, max_bytes: usize) -> io::Result<String> {
    let mut file = open_regular(path)?;
    let mut buf = vec![0u8; max_bytes + 1];
    let mut length = 0;
    while length < buf.len() {
        let count = file.read(&mut buf[length..])?;
        if count == 0 {
            break;
        }
        length += count;
    }
    if length > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("config file over {max_bytes} bytes: {}", path.display()),
        ));
    }
    Ok(String::from_utf8_lossy(&buf[..length]).into_owned())
}

pub fn read_skill_text(path: &Path, budget: Option<&mut WalkBudget>) -> io::Result<String> {
    if let Some(b) = budget {
        if b.reads <= 0 {
            return Err(io::Error::other("skill read budget exhausted"));
        }
        b.reads -= 1;
    }
    let mut file = open_regular(path)?;
    let mut buf = vec![0u8; MAX_SKILL_BYTES];
    let mut length = 0;
    while length < buf.len() {
        let count = file.read(&mut buf[length..])?;
        if count == 0 {
            break;
        }
        length += count;
    }
    Ok(String::from_utf8_lossy(&buf[..length]).into_owned())
}

pub fn read_frontmatter(
    path: &Path,
    budget: Option<&mut WalkBudget>,
) -> Option<Map<String, Value>> {
    if let Some(b) = budget {
        if b.reads <= 0 {
            return None;
        }
        b.reads -= 1;
    }
    let mut file = open_regular(path).ok()?;
    let mut buf = vec![0u8; MAX_SKILL_BYTES];
    let mut length = 0;
    let mut markdown = String::new();
    while length < buf.len() {
        let to_read = 8192.min(buf.len() - length);
        let count = file.read(&mut buf[length..length + to_read]).ok()?;
        if count == 0 {
            break;
        }
        length += count;
        markdown = String::from_utf8_lossy(&buf[..length]).into_owned();
        if !markdown.starts_with("---") && !markdown.starts_with("\u{FEFF}---") {
            return None;
        }
        if FRONTMATTER_END_RE.is_match(&markdown) {
            break;
        }
    }
    parse_frontmatter(&markdown)
}

fn strip_matching_quotes(s: &str) -> String {
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        s[1..s.len() - 1].to_string()
    } else {
        s.to_string()
    }
}

pub fn description(markdown: &str) -> String {
    let frontmatter = FRONTMATTER_RE.captures(markdown);
    let found = parse_frontmatter(markdown).and_then(|fields| {
        fields
            .get("description")
            .and_then(|v| v.as_str())
            .map(str::to_string)
    });
    let raw = frontmatter
        .as_ref()
        .and_then(|caps| caps.get(1))
        .and_then(|h| DESC_LINE_RE.captures(h.as_str()))
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().trim().to_string());
    let line = raw
        .as_deref()
        .filter(|r| !BLOCK_SCALAR_IND_RE.is_match(r))
        .map(strip_matching_quotes);

    if let Some(f) = found.as_deref() {
        let f_trim = f.trim();
        if !f_trim.is_empty() {
            if let (Some(l), Some(r)) = (line.as_deref(), raw.as_deref())
                && !r.starts_with('"')
                && !r.starts_with('\'')
                && l.len() > f_trim.len()
                && l.starts_with(f_trim)
            {
                return l.to_string();
            }
            return f_trim.to_string();
        }
    }
    if let Some(l) = line
        && !l.is_empty()
    {
        return l;
    }
    let body = match frontmatter.and_then(|c| c.get(0)) {
        Some(m) => &markdown[m.end()..],
        None => markdown,
    };
    body.split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l).trim())
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .to_string()
}

fn skill_name(markdown: &str, directory: &str) -> String {
    let named = FRONTMATTER_RE
        .captures(markdown)
        .and_then(|caps| caps.get(1))
        .and_then(|h| NAME_LINE_RE.captures(h.as_str()))
        .and_then(|c| c.get(1))
        .map(|m| strip_matching_quotes(m.as_str().trim()));
    match named {
        Some(n) if !n.is_empty() && VALID_SKILL_NAME_RE.is_match(&n) => n,
        _ => directory.to_string(),
    }
}

pub fn walk_skills(
    root: &Path,
    rules: &WalkRules<'_>,
    budget: Option<&mut WalkBudget>,
) -> Vec<WalkedSkill> {
    let mut default_budget = create_walk_budget();
    let budget = budget.unwrap_or(&mut default_budget);
    let mut result = Vec::new();
    let mut stepper = WalkSkillSteps::new(root, rules);
    while let Some(step) = stepper.next_step(budget) {
        if let Some(skill) = step {
            result.push(skill);
        }
    }
    result
}

/// Step-by-step skill walker matching `walkSkillSteps` generator semantics in `walk.ts`.
pub struct WalkSkillSteps<'a> {
    root: PathBuf,
    rules: &'a WalkRules<'a>,
    ignore: SkillIgnore,
    ancestors: HashSet<PathBuf>,
    visited: Option<HashSet<PathBuf>>,
    stack: Vec<WalkFrame>,
    done: bool,
}

enum WalkFrame {
    OneStart,
    OneYieldEntries {
        entries: Vec<String>,
        yield_idx: usize,
        process_idx: usize,
    },
    RecEnter {
        directory: PathBuf,
    },
    RecYieldEntries {
        directory: PathBuf,
        canonical: PathBuf,
        entries: Vec<String>,
        yield_idx: usize,
        checked_skill_md: bool,
        process_idx: usize,
    },
}

impl<'a> WalkSkillSteps<'a> {
    pub fn new(root: &Path, rules: &'a WalkRules<'a>) -> Self {
        let init_frame = match rules.depth {
            WalkDepth::One => WalkFrame::OneStart,
            WalkDepth::Recursive => WalkFrame::RecEnter {
                directory: root.to_path_buf(),
            },
        };
        Self {
            root: root.to_path_buf(),
            rules,
            ignore: SkillIgnore::new(),
            ancestors: HashSet::new(),
            visited: if rules.unique_folders {
                Some(HashSet::new())
            } else {
                None
            },
            stack: vec![init_frame],
            done: false,
        }
    }

    fn load_skill(&self, path: &Path, budget: &mut WalkBudget) -> Option<WalkedSkill> {
        let fields = read_frontmatter(path, Some(budget)).unwrap_or_default();
        if self.rules.require_description {
            let desc_ok = fields
                .get("description")
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.trim().is_empty());
            if !desc_ok {
                return None;
            }
        }
        let markdown = if self.rules.require_description {
            String::new()
        } else {
            read_skill_text(path, Some(budget)).ok()?
        };
        let dir_name = path
            .parent()
            .and_then(|p| p.file_name())
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let name = if self.rules.require_description {
            fields
                .get("name")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or(dir_name)
        } else {
            skill_name(&markdown, &dir_name)
        };
        let desc = if self.rules.require_description {
            fields
                .get("description")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| description(&markdown))
        } else {
            description(&markdown)
        };
        Some(WalkedSkill {
            name,
            description: desc,
            path: path.to_string_lossy().into_owned(),
            fields,
            id: Some(canonical_file(path)),
        })
    }

    /// Advances one yield step. Returns `None` when generator finishes, `Some(None)` on a pause tick,
    /// `Some(Some(skill))` when a skill is yielded.
    pub fn next_step(&mut self, budget: &mut WalkBudget) -> Option<Option<WalkedSkill>> {
        if self.done {
            return None;
        }
        'outer: loop {
            let frame = self.stack.pop()?;
            match frame {
                WalkFrame::OneStart => {
                    if budget.folders <= 0 || budget.entries <= 0 || budget.reads <= 0 {
                        self.done = true;
                        return None;
                    }
                    // Yield initial null tick before doing directory work
                    self.stack.push(WalkFrame::OneYieldEntries {
                        entries: Vec::new(),
                        yield_idx: usize::MAX, // sentinel: not yet read
                        process_idx: 0,
                    });
                    return Some(None);
                }
                WalkFrame::OneYieldEntries {
                    mut entries,
                    mut yield_idx,
                    mut process_idx,
                } => {
                    if yield_idx == usize::MAX {
                        if budget.folders <= 0 || budget.entries <= 0 || budget.reads <= 0 {
                            self.done = true;
                            return None;
                        }
                        budget.folders -= 1;
                        if !self.root.exists() {
                            self.done = true;
                            return None;
                        }
                        if self.rules.ignore_files {
                            for filename in [".gitignore", ".ignore", ".fdignore"] {
                                if budget.reads <= 0 {
                                    self.done = true;
                                    return None;
                                }
                                budget.reads -= 1;
                                match fs::read_to_string(self.root.join(filename)) {
                                    Ok(content) => self.ignore.add(&content, ""),
                                    Err(e) if e.kind() == io::ErrorKind::NotFound => {
                                        budget.reads += 1;
                                    }
                                    Err(_) => {}
                                }
                            }
                        }
                        if budget.entries <= 0 || budget.reads <= 0 {
                            self.done = true;
                            return None;
                        }
                        let Ok(rd) = fs::read_dir(&self.root) else {
                            self.done = true;
                            return None;
                        };
                        let mut found: Vec<String> = rd
                            .flatten()
                            .map(|e| e.file_name().to_string_lossy().into_owned())
                            .collect();
                        found.sort();
                        let take = (budget.entries.max(0) as usize).min(found.len());
                        budget.entries -= found.len() as isize;
                        entries = found.into_iter().take(take).collect();
                        yield_idx = 0;
                    }

                    if yield_idx < entries.len() {
                        yield_idx += 1;
                        self.stack.push(WalkFrame::OneYieldEntries {
                            entries,
                            yield_idx,
                            process_idx,
                        });
                        return Some(None);
                    }

                    while process_idx < entries.len() {
                        if budget.reads <= 0 {
                            self.done = true;
                            return None;
                        }
                        let entry_name = entries[process_idx].clone();
                        process_idx += 1;
                        if entry_name.starts_with('.')
                            || self.rules.skip_names.is_some_and(|f| f(&entry_name))
                        {
                            continue;
                        }
                        let directory = self.root.join(&entry_name);
                        let Ok(meta) = fs::metadata(&directory) else {
                            continue;
                        };
                        if meta.is_dir() && !self.ignore.ignores(&format!("{entry_name}/")) {
                            let skill = self.load_skill(&directory.join("SKILL.md"), budget);
                            self.stack.push(WalkFrame::OneYieldEntries {
                                entries,
                                yield_idx,
                                process_idx,
                            });
                            return Some(skill);
                        } else if self.rules.loose_markdown == LooseMarkdown::Root
                            && entry_name.ends_with(".md")
                            && meta.is_file()
                            && !self.ignore.ignores(&entry_name)
                        {
                            let skill = self.load_skill(&directory, budget);
                            self.stack.push(WalkFrame::OneYieldEntries {
                                entries,
                                yield_idx,
                                process_idx,
                            });
                            return Some(skill);
                        }
                    }
                    self.done = true;
                    return None;
                }
                WalkFrame::RecEnter { directory } => {
                    if self.stack.is_empty()
                        && (budget.folders <= 0 || budget.entries <= 0 || budget.reads <= 0)
                    {
                        self.done = true;
                        return None;
                    }
                    // Yield null before touching fs for this folder
                    self.stack.push(WalkFrame::RecYieldEntries {
                        directory,
                        canonical: PathBuf::new(),
                        entries: Vec::new(),
                        yield_idx: usize::MAX,
                        checked_skill_md: false,
                        process_idx: 0,
                    });
                    return Some(None);
                }
                WalkFrame::RecYieldEntries {
                    directory,
                    mut canonical,
                    mut entries,
                    mut yield_idx,
                    mut checked_skill_md,
                    mut process_idx,
                } => {
                    if yield_idx == usize::MAX {
                        if budget.folders <= 0 || budget.entries <= 0 || budget.reads <= 0 {
                            continue;
                        }
                        budget.folders -= 1;
                        let Ok(canon) = fs::canonicalize(&directory) else {
                            continue;
                        };
                        if self.ancestors.contains(&canon)
                            || self.visited.as_ref().is_some_and(|v| v.contains(&canon))
                        {
                            continue;
                        }
                        self.ancestors.insert(canon.clone());
                        canonical = canon;

                        let prefix = relative_path(&self.root, &directory);
                        if self.rules.ignore_files {
                            let pref_slash = if prefix.is_empty() {
                                String::new()
                            } else {
                                format!("{prefix}/")
                            };
                            let mut exhausted = false;
                            for filename in [".gitignore", ".ignore", ".fdignore"] {
                                if budget.reads <= 0 {
                                    exhausted = true;
                                    break;
                                }
                                budget.reads -= 1;
                                match fs::read_to_string(directory.join(filename)) {
                                    Ok(content) => self.ignore.add(&content, &pref_slash),
                                    Err(e) if e.kind() == io::ErrorKind::NotFound => {
                                        budget.reads += 1;
                                    }
                                    Err(_) => {}
                                }
                            }
                            if exhausted {
                                self.ancestors.remove(&canonical);
                                continue;
                            }
                        }
                        if budget.entries <= 0 || budget.reads <= 0 {
                            self.ancestors.remove(&canonical);
                            continue;
                        }
                        let Ok(rd) = fs::read_dir(&directory) else {
                            self.ancestors.remove(&canonical);
                            continue;
                        };
                        let mut found: Vec<String> = rd
                            .flatten()
                            .map(|e| e.file_name().to_string_lossy().into_owned())
                            .collect();
                        found.sort();
                        let take = (budget.entries.max(0) as usize).min(found.len());
                        budget.entries -= found.len() as isize;
                        entries = found.into_iter().take(take).collect();
                        yield_idx = 0;
                    }

                    if yield_idx < entries.len() {
                        yield_idx += 1;
                        self.stack.push(WalkFrame::RecYieldEntries {
                            directory,
                            canonical,
                            entries,
                            yield_idx,
                            checked_skill_md,
                            process_idx,
                        });
                        return Some(None);
                    }

                    if !checked_skill_md {
                        checked_skill_md = true;
                        let declared = directory.join("SKILL.md");
                        let rel_declared = relative_path(&self.root, &declared);
                        if entries.iter().any(|e| e == "SKILL.md")
                            && !self.ignore.ignores(&rel_declared)
                            && fs::metadata(&declared).is_ok_and(|m| m.is_file())
                        {
                            let skill = self.load_skill(&declared, budget);
                            if self.rules.require_description
                                && let Some(ref s) = skill
                                && s.fields
                                    .get("name")
                                    .and_then(|v| v.as_str())
                                    .is_some_and(|n| !n.is_empty())
                                && let Some(ref mut v) = self.visited
                            {
                                v.insert(canonical.clone());
                            }
                            if self.rules.below_skills {
                                if let Some(ref mut v) = self.visited {
                                    v.insert(canonical.clone());
                                }
                                self.stack.push(WalkFrame::RecYieldEntries {
                                    directory,
                                    canonical,
                                    entries,
                                    yield_idx,
                                    checked_skill_md,
                                    process_idx,
                                });
                            } else {
                                self.ancestors.remove(&canonical);
                            }
                            return Some(skill);
                        }
                        if let Some(ref mut v) = self.visited {
                            v.insert(canonical.clone());
                        }
                    }

                    while process_idx < entries.len() {
                        if budget.reads <= 0 {
                            break;
                        }
                        let entry_name = entries[process_idx].clone();
                        process_idx += 1;
                        if entry_name.starts_with('.')
                            || entry_name == "node_modules"
                            || self.rules.skip_names.is_some_and(|f| f(&entry_name))
                        {
                            continue;
                        }
                        let path = directory.join(&entry_name);
                        let Ok(target) = fs::metadata(&path) else {
                            continue;
                        };
                        let rel = relative_path(&self.root, &path);
                        let check = if target.is_dir() {
                            format!("{rel}/")
                        } else {
                            rel
                        };
                        if self.ignore.ignores(&check) {
                            continue;
                        }
                        if target.is_dir() {
                            self.stack.push(WalkFrame::RecYieldEntries {
                                directory,
                                canonical,
                                entries,
                                yield_idx,
                                checked_skill_md,
                                process_idx,
                            });
                            self.stack.push(WalkFrame::RecEnter { directory: path });
                            continue 'outer;
                        } else if target.is_file()
                            && entry_name.ends_with(".md")
                            && match self.rules.loose_markdown {
                                LooseMarkdown::Root => directory == self.root,
                                LooseMarkdown::Nested => directory != self.root,
                                LooseMarkdown::None => false,
                            }
                        {
                            let skill = self.load_skill(&path, budget);
                            self.stack.push(WalkFrame::RecYieldEntries {
                                directory,
                                canonical,
                                entries,
                                yield_idx,
                                checked_skill_md,
                                process_idx,
                            });
                            return Some(skill);
                        }
                    }
                    self.ancestors.remove(&canonical);
                }
            }
        }
    }
}

pub type IncludeFn<'a> = &'a dyn Fn(&Map<String, Value>) -> bool;

pub fn custom_commands(
    root: &Path,
    source: CommandSource,
    budget: Option<&mut WalkBudget>,
    include: Option<IncludeFn<'_>>,
    sort_by_name: bool,
) -> Vec<SlashCommand> {
    let mut default_budget = create_walk_budget();
    let budget = budget.unwrap_or(&mut default_budget);
    let mut result = Vec::new();
    let mut stepper = CustomCommandSteps::new(root, source, include, sort_by_name);
    while let Some(step) = stepper.next_step(budget) {
        if let Some(cmd) = step {
            result.push(cmd);
        }
    }
    result
}

pub struct CustomCommandSteps<'a> {
    root: PathBuf,
    source: CommandSource,
    include: Option<IncludeFn<'a>>,
    sort_by_name: bool,
    ancestors: HashSet<PathBuf>,
    stack: Vec<CmdFrame>,
    done: bool,
}

enum CmdFrame {
    Enter {
        directory: PathBuf,
    },
    Process {
        directory: PathBuf,
        canonical: PathBuf,
        entries: Vec<String>,
        yield_idx: usize,
        process_idx: usize,
    },
}

impl<'a> CustomCommandSteps<'a> {
    pub fn new(
        root: &Path,
        source: CommandSource,
        include: Option<IncludeFn<'a>>,
        sort_by_name: bool,
    ) -> Self {
        Self {
            root: root.to_path_buf(),
            source,
            include,
            sort_by_name,
            ancestors: HashSet::new(),
            stack: vec![CmdFrame::Enter {
                directory: root.to_path_buf(),
            }],
            done: false,
        }
    }

    pub fn next_step(&mut self, budget: &mut WalkBudget) -> Option<Option<SlashCommand>> {
        if self.done {
            return None;
        }
        'outer: loop {
            let frame = self.stack.pop()?;
            match frame {
                CmdFrame::Enter { directory } => {
                    if self.stack.is_empty()
                        && (budget.folders <= 0 || budget.entries <= 0 || budget.reads <= 0)
                    {
                        self.done = true;
                        return None;
                    }
                    self.stack.push(CmdFrame::Process {
                        directory,
                        canonical: PathBuf::new(),
                        entries: Vec::new(),
                        yield_idx: usize::MAX,
                        process_idx: 0,
                    });
                    return Some(None);
                }
                CmdFrame::Process {
                    directory,
                    mut canonical,
                    mut entries,
                    mut yield_idx,
                    mut process_idx,
                } => {
                    if yield_idx == usize::MAX {
                        if budget.folders <= 0 || budget.entries <= 0 || budget.reads <= 0 {
                            continue;
                        }
                        budget.folders -= 1;
                        let Ok(canon) = fs::canonicalize(&directory) else {
                            continue;
                        };
                        if self.ancestors.contains(&canon) {
                            continue;
                        }
                        self.ancestors.insert(canon.clone());
                        canonical = canon;

                        let Ok(rd) = fs::read_dir(&directory) else {
                            self.ancestors.remove(&canonical);
                            continue;
                        };
                        let mut found: Vec<String> = rd
                            .flatten()
                            .map(|e| e.file_name().to_string_lossy().into_owned())
                            .collect();
                        if self.sort_by_name {
                            found.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
                        }
                        let take = (budget.entries.max(0) as usize).min(found.len());
                        budget.entries -= found.len() as isize;
                        entries = found.into_iter().take(take).collect();
                        yield_idx = 0;
                    }

                    if yield_idx < entries.len() {
                        yield_idx += 1;
                        self.stack.push(CmdFrame::Process {
                            directory,
                            canonical,
                            entries,
                            yield_idx,
                            process_idx,
                        });
                        return Some(None);
                    }

                    while process_idx < entries.len() {
                        if budget.reads <= 0 {
                            break;
                        }
                        let entry_name = entries[process_idx].clone();
                        process_idx += 1;
                        let path = directory.join(&entry_name);
                        let Ok(target) = fs::metadata(&path) else {
                            continue;
                        };
                        if target.is_dir() {
                            self.stack.push(CmdFrame::Process {
                                directory,
                                canonical,
                                entries,
                                yield_idx,
                                process_idx,
                            });
                            self.stack.push(CmdFrame::Enter { directory: path });
                            continue 'outer;
                        } else if target.is_file() && entry_name.ends_with(".md") {
                            let Ok(markdown) = read_skill_text(&path, Some(budget)) else {
                                continue;
                            };
                            if let Some(inc) = self.include {
                                let fields = parse_frontmatter(&markdown).unwrap_or_default();
                                if !inc(&fields) {
                                    continue;
                                }
                            }
                            let rel = relative_path(&self.root, &path);
                            let rel_no_ext = rel.strip_suffix(".md").unwrap_or(&rel);
                            let relative_name = rel_no_ext.replace('/', ":");
                            let mut cmd = SlashCommand::new(
                                relative_name,
                                description(&markdown),
                                self.source,
                            );
                            cmd.id = Some(canonical_file(&path));
                            self.stack.push(CmdFrame::Process {
                                directory,
                                canonical,
                                entries,
                                yield_idx,
                                process_idx,
                            });
                            return Some(Some(cmd));
                        }
                    }
                    self.ancestors.remove(&canonical);
                }
            }
        }
    }
}

/// Ported 1:1 from `piTemplates` in `walk.ts`.
pub fn pi_templates(root: &Path, source: CommandSource) -> Vec<SlashCommand> {
    if !root.exists() {
        return Vec::new();
    }
    let Ok(rd) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut result = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".md") {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() && !ft.is_symlink() {
            continue;
        }
        let full = root.join(&name);
        let Ok(markdown) = read_skill_text(&full, None) else {
            continue;
        };
        let cmd_name = name.strip_suffix(".md").unwrap_or(&name).to_string();
        let mut cmd = SlashCommand::new(cmd_name, description(&markdown), source);
        cmd.id = Some(canonical_file(&full));
        result.push(cmd);
    }
    result
}

/// Ported 1:1 from `ancestorsToRepoRoot` in `walk.ts`.
pub fn ancestors_to_repo_root(cwd: &str, raw_home: Option<&str>, platform: &str) -> Vec<String> {
    let start = resolve_path_buf(Path::new(cwd))
        .to_string_lossy()
        .into_owned();
    let home = raw_home.filter(|h| !h.is_empty()).map(|h| {
        resolve_path_buf(Path::new(h))
            .to_string_lossy()
            .into_owned()
    });
    let norm = |p: &str| -> String {
        if platform == "win32" {
            p.to_lowercase()
        } else {
            p.to_string()
        }
    };
    let norm_start = norm(&start);
    let norm_home = home.as_deref().map(norm);
    let sep_str = std::path::MAIN_SEPARATOR_STR;
    if let Some(ref nh) = norm_home {
        let prefix = if norm_start.ends_with(sep_str) {
            norm_start.clone()
        } else {
            format!("{norm_start}{sep_str}")
        };
        if &norm_start == nh || nh.starts_with(&prefix) {
            return Vec::new();
        }
    }
    let mut result = Vec::new();
    let mut directory = start;
    loop {
        if let Some(ref nh) = norm_home
            && &norm(&directory) == nh
        {
            break;
        }
        let parent = path_dirname(&directory);
        if parent == directory {
            break;
        }
        result.push(directory.clone());
        if Path::new(&directory).join(".git").exists() {
            return result;
        }
        directory = parent;
    }
    vec![cwd.to_string()]
}
