//! Workspace file inventory, fuzzy search, Markdown document listing, and suffix lookup.
//!
//! Direct port of `ovis/server/files.ts`.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use indexmap::IndexMap;
use js_blank::js_trim;
use ovis_git_pr_watch::command::{CommandRunner, CommandSpec, OutputCapMode, SystemCommandRunner};
use ovis_git_pr_watch::repo_diff::git_environment;
use serde::{Deserialize, Serialize};

use crate::unicode_nfc::{cmp_utf16, locale_compare, normalize_nfc};

const CACHE_MS: u64 = 5_000;
const MAX_ENTRIES: usize = 5_000;
const MAX_GIT_ENTRIES: usize = 100_000;
const MAX_FOLDER_ENTRIES: usize = 1_000;
const MAX_DEPTH: usize = 6;
const MAX_CACHE_DIRS: usize = 64;
const MAX_WALKED_DIRS: usize = 16;

/// Maximum bytes read from `git ls-files -z`.
pub const GIT_LIST_MAX_BYTES: usize = 16 * 1024 * 1024;
/// How long one git listing may run, including a process it left holding its output.
pub const GIT_LIST_DEADLINE_MS: u64 = 3_000;
/// Maximum Markdown documents returned by [`pane_documents`].
pub const MAX_MARKDOWN_DOCUMENTS: usize = 500;
/// Default time budget in milliseconds for [`read_markdown_documents`].
pub const MARKDOWN_READ_MS: u64 = 2_000;

const SKIP_DIRS: [&str; 5] = [".git", "node_modules", "dist", "target", ".venv"];

/// One Markdown file returned by [`pane_documents`] (`shared/files.ts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkdownDocument {
    /// Relative to the listing's `root`, `/`-separated.
    pub path: String,
    /// File size in bytes.
    pub size: u64,
    /// ISO-8601 UTC timestamp of the last modification (`YYYY-MM-DDTHH:MM:SS.sssZ`).
    pub modified: String,
}

/// Response payload for `GET /api/pane/docs` (`shared/files.ts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneDocuments {
    /// The pane's folder, as provided.
    pub root: String,
    /// Markdown files sorted newest first, then by path.
    pub documents: Vec<MarkdownDocument>,
    /// True when the cap, walk caps, or time budget cut the list short.
    pub truncated: bool,
}

/// Result of [`read_markdown_documents`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadMarkdownResult {
    /// Markdown documents read before hitting the budget.
    pub documents: Vec<MarkdownDocument>,
    /// True if reading was cut short by walk caps or the time budget.
    pub cut: bool,
}

/// Configuration for `git ls-files` invocations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitListOptions {
    pub git: String,
    pub deadline_ms: u64,
    pub max_bytes: usize,
}

impl Default for GitListOptions {
    fn default() -> Self {
        Self {
            git: "git".to_owned(),
            deadline_ms: GIT_LIST_DEADLINE_MS,
            max_bytes: GIT_LIST_MAX_BYTES,
        }
    }
}

/// Partial override passed to [`set_git_list_options`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitListOptionsPatch {
    pub git: Option<String>,
    pub deadline_ms: Option<u64>,
    pub max_bytes: Option<usize>,
}

#[derive(Debug, Clone)]
struct SearchIndex {
    lowers: Vec<String>,
    non_ascii: Vec<bool>,
}

#[derive(Debug, Clone)]
struct CachedInventory {
    expires: u64,
    files: Vec<String>,
    index: Option<SearchIndex>,
}

#[derive(Debug, Clone)]
struct CachedWalk {
    expires: u64,
    files: Vec<String>,
}

/// Stateful cache and options store for workspace file listing operations.
#[derive(Debug, Default)]
pub struct FileInventoryStore {
    git_list: GitListOptions,
    cache: IndexMap<String, CachedInventory>,
    walked: IndexMap<String, CachedWalk>,
    generation: u64,
}

impl FileInventoryStore {
    /// Create a fresh inventory store with default git listing options.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Return the active git listing options.
    #[must_use]
    pub fn git_list_options(&self) -> &GitListOptions {
        &self.git_list
    }

    /// Update git listing options (merging onto defaults) and clear caches.
    pub fn set_git_list_options(&mut self, patch: GitListOptionsPatch) {
        let defaults = GitListOptions::default();
        self.git_list = GitListOptions {
            git: patch.git.unwrap_or(defaults.git),
            deadline_ms: patch.deadline_ms.unwrap_or(defaults.deadline_ms),
            max_bytes: patch.max_bytes.unwrap_or(defaults.max_bytes),
        };
        self.clear_file_cache();
    }

    /// Clear all cached inventories and bump the cache generation.
    pub fn clear_file_cache(&mut self) {
        self.cache.clear();
        self.walked.clear();
        self.generation = self.generation.wrapping_add(1);
    }

    /// Current cache generation counter.
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Search files under `cwd` matching `query`, returning at most `limit` (clamped 1..=100, 0 -> 20).
    pub fn pane_files_with(
        &mut self,
        cwd: &Path,
        query: &str,
        limit: i64,
        runner: &dyn CommandRunner,
        now_ms: u64,
    ) -> Vec<String> {
        let normalized = js_trim(query).to_lowercase();
        let bounded_limit = clamp_pane_files_limit(limit);
        let dir = canonical_dir(cwd);

        let Some(idx) = self.inventory_idx(&dir, runner, now_ms) else {
            return Vec::new();
        };
        let Some((_, entry)) = self.cache.get_index_mut(idx) else {
            return Vec::new();
        };
        if normalized.is_empty() {
            let mut top: Vec<String> = Vec::with_capacity(bounded_limit);
            for path in &entry.files {
                if top.len() == bounded_limit
                    && top.last().is_some_and(|worst| {
                        locale_compare(path, worst) != std::cmp::Ordering::Less
                    })
                {
                    continue;
                }
                let pos = top
                    .binary_search_by(|item| {
                        if locale_compare(path, item) == std::cmp::Ordering::Less {
                            std::cmp::Ordering::Greater
                        } else {
                            std::cmp::Ordering::Less
                        }
                    })
                    .unwrap_or_else(|idx| idx);
                top.insert(pos, path.clone());
                if top.len() > bounded_limit {
                    top.pop();
                }
            }
            return top;
        }

        ensure_search_index(entry);
        let query_non_ascii = !normalized.is_ascii();
        let query_nfc = if query_non_ascii {
            Some(normalize_nfc(&normalized))
        } else {
            None
        };

        let mut top: Vec<(String, f64)> = Vec::with_capacity(bounded_limit);
        if let Some(index) = &entry.index {
            for (i, path) in entry.files.iter().enumerate() {
                let lower = &index.lowers[i];
                let path_non_ascii = index.non_ascii[i];
                let score = score_cached(
                    path,
                    lower,
                    path_non_ascii,
                    &normalized,
                    query_non_ascii,
                    query_nfc.as_deref(),
                );
                if score < 0.0 {
                    continue;
                }
                if top.len() == bounded_limit
                    && let Some((worst_path, worst_score)) = top.last()
                    && (score < *worst_score
                        || (score == *worst_score
                            && locale_compare(path, worst_path) != std::cmp::Ordering::Less))
                {
                    continue;
                }
                let mut lo = 0usize;
                let mut hi = top.len();
                while lo < hi {
                    let mid = (lo + hi) >> 1;
                    let (item_path, item_score) = &top[mid];
                    if score > *item_score
                        || (score == *item_score
                            && locale_compare(path, item_path) == std::cmp::Ordering::Less)
                    {
                        hi = mid;
                    } else {
                        lo = mid + 1;
                    }
                }
                top.insert(lo, (path.clone(), score));
                if top.len() > bounded_limit {
                    top.pop();
                }
            }
        }
        top.into_iter().map(|(path, _)| path).collect()
    }

    /// List Markdown documents under `cwd`, newest first, capped at [`MAX_MARKDOWN_DOCUMENTS`].
    pub fn pane_documents_with(
        &self,
        cwd: &Path,
        runner: &dyn CommandRunner,
        budget_ms: u64,
        now_ms: u64,
    ) -> PaneDocuments {
        let listed = git_files(cwd, usize::MAX, &self.git_list, runner);
        let filtered: Option<Vec<String>> = listed.map(|names| {
            names
                .into_iter()
                .filter(|path| is_markdown_name(path))
                .collect()
        });
        let ReadMarkdownResult { mut documents, cut } =
            read_markdown_documents_at(cwd, filtered.as_deref(), budget_ms, now_ms);
        documents.sort_by(|left, right| {
            if left.modified == right.modified {
                locale_compare(&left.path, &right.path)
            } else if left.modified < right.modified {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Less
            }
        });
        let truncated = cut || documents.len() > MAX_MARKDOWN_DOCUMENTS;
        documents.truncate(MAX_MARKDOWN_DOCUMENTS);
        PaneDocuments {
            root: cwd.to_string_lossy().into_owned(),
            documents,
            truncated,
        }
    }

    /// Find files under `cwd` whose path equals `name` or ends with `/<name>`.
    pub fn files_named_with(
        &mut self,
        cwd: &Path,
        name: &str,
        limit: usize,
        any_form: bool,
        runner: &dyn CommandRunner,
        now_ms: u64,
    ) -> Vec<String> {
        let stripped = name.strip_prefix("./").unwrap_or(name);
        let suffix = if any_form {
            normalize_nfc(stripped)
        } else {
            stripped.to_owned()
        };
        let cwd_key = cwd.to_string_lossy().into_owned();
        let files = if let Some(hit) = self.walked.get(&cwd_key)
            && hit.expires > now_ms
        {
            hit.files.clone()
        } else {
            let begun = self.generation;
            let listed = git_files(cwd, usize::MAX, &self.git_list, runner).unwrap_or_default();
            let walked = walk_files(cwd);
            let mut seen = HashSet::with_capacity(listed.len() + walked.len());
            let mut combined = Vec::with_capacity(listed.len() + walked.len());
            for path in listed.into_iter().chain(walked) {
                if seen.insert(path.clone()) {
                    combined.push(path);
                }
            }
            if begun == self.generation {
                self.walked.shift_remove(&cwd_key);
                self.walked.insert(
                    cwd_key,
                    CachedWalk {
                        expires: now_ms.saturating_add(CACHE_MS),
                        files: combined.clone(),
                    },
                );
                if self.walked.len() > MAX_WALKED_DIRS {
                    self.walked.shift_remove_index(0);
                }
            }
            combined
        };

        let slash_suffix = format!("/{suffix}");
        let mut matched: Vec<String> = files
            .into_iter()
            .filter(|path| {
                if any_form {
                    let compared = normalize_nfc(path);
                    compared == suffix || compared.ends_with(&slash_suffix)
                } else {
                    path == &suffix || path.ends_with(&slash_suffix)
                }
            })
            .collect();
        matched.sort_by(|a, b| cmp_utf16(a, b));
        matched.truncate(limit);
        matched
    }

    fn inventory_idx(
        &mut self,
        dir: &str,
        runner: &dyn CommandRunner,
        now_ms: u64,
    ) -> Option<usize> {
        let is_hit = self
            .cache
            .get(dir)
            .is_some_and(|entry| entry.expires > now_ms);
        if is_hit && let Some(entry) = self.cache.shift_remove(dir) {
            let (idx, _) = self.cache.insert_full(dir.to_owned(), entry);
            return Some(idx);
        }

        let begun = self.generation;
        let dir_path = Path::new(dir);
        let mut files = git_files(dir_path, MAX_GIT_ENTRIES, &self.git_list, runner)
            .unwrap_or_else(|| walk_files(dir_path));
        files.sort_by(|a, b| cmp_utf16(a, b));
        let entry = CachedInventory {
            expires: now_ms.saturating_add(CACHE_MS),
            files,
            index: None,
        };
        if begun == self.generation {
            self.cache.shift_remove(dir);
            self.cache.insert(dir.to_owned(), entry);
            if self.cache.len() > MAX_CACHE_DIRS {
                self.cache.retain(|_, value| value.expires > now_ms);
                while self.cache.len() > MAX_CACHE_DIRS {
                    self.cache.shift_remove_index(0);
                }
            }
        }
        self.cache.get_index_of(dir)
    }
}

fn global_store() -> &'static Mutex<FileInventoryStore> {
    static STORE: OnceLock<Mutex<FileInventoryStore>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(FileInventoryStore::new()))
}

fn lock_store() -> std::sync::MutexGuard<'static, FileInventoryStore> {
    global_store()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Update global git listing options and clear cached file inventories.
pub fn set_git_list_options(options: GitListOptionsPatch) {
    lock_store().set_git_list_options(options);
}

/// Clear all global cached file inventories and bump the cache generation.
pub fn clear_file_cache() {
    lock_store().clear_file_cache();
}

/// Search files under `cwd` using the global inventory cache and [`SystemCommandRunner`].
#[must_use]
pub fn pane_files(cwd: &Path, query: &str, limit: i64) -> Vec<String> {
    let now_ms = current_time_ms();
    lock_store().pane_files_with(cwd, query, limit, &SystemCommandRunner, now_ms)
}

/// List Markdown files under `cwd` using the global git options and [`SystemCommandRunner`].
#[must_use]
pub fn pane_documents(cwd: &Path) -> PaneDocuments {
    let now_ms = current_time_ms();
    let opts = lock_store().git_list.clone();
    let store = FileInventoryStore {
        git_list: opts,
        ..FileInventoryStore::default()
    };
    store.pane_documents_with(cwd, &SystemCommandRunner, MARKDOWN_READ_MS, now_ms)
}

/// Find files under `cwd` whose path equals or ends with `/<name>` using the global cache.
#[must_use]
pub fn files_named(cwd: &Path, name: &str, limit: usize, any_form: bool) -> Vec<String> {
    let now_ms = current_time_ms();
    lock_store().files_named_with(cwd, name, limit, any_form, &SystemCommandRunner, now_ms)
}

/// Build the inert `git ls-files` argv matching `files.ts`.
#[must_use]
pub fn git_list_argv(git: &str, cwd: &str) -> Vec<String> {
    vec![
        git.to_owned(),
        "--no-pager".to_owned(),
        "--no-optional-locks".to_owned(),
        "--literal-pathspecs".to_owned(),
        "-c".to_owned(),
        "core.fsmonitor=".to_owned(),
        "-C".to_owned(),
        cwd.to_owned(),
        "ls-files".to_owned(),
        "-z".to_owned(),
        "-co".to_owned(),
        "--exclude-standard".to_owned(),
    ]
}

/// Split only a listing read whole: one whose last byte is not NUL was cut short, so `None`.
#[must_use]
pub fn listed_names(output: &[u8]) -> Option<Vec<String>> {
    if !output.is_empty() && output[output.len() - 1] != 0 {
        return None;
    }
    let text = String::from_utf8_lossy(output);
    let names = text
        .split('\0')
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect();
    Some(names)
}

fn git_files(
    cwd: &Path,
    limit: usize,
    options: &GitListOptions,
    runner: &dyn CommandRunner,
) -> Option<Vec<String>> {
    let cwd_str = cwd.to_string_lossy();
    let full_argv = git_list_argv(&options.git, &cwd_str);
    let (env_set, env_remove) = git_environment(true, false);
    let spec = CommandSpec {
        program: full_argv[0].clone(),
        args: full_argv[1..].to_vec(),
        cwd: None,
        env_set,
        env_remove,
        max_stdout_bytes: options.max_bytes,
        stdout_cap_mode: OutputCapMode::HeadCap,
        max_stderr_bytes: 0,
        deadline_ms: options.deadline_ms,
    };
    let output = runner.run(&spec).ok()?;
    if output.stdout_overflow || output.exit_code != Some(0) {
        return None;
    }
    let names = listed_names(&output.stdout)?;
    let mut seen = HashSet::with_capacity(names.len());
    let mut deduped = Vec::new();
    for name in names {
        if seen.insert(name.clone()) {
            deduped.push(name);
            if deduped.len() >= limit {
                break;
            }
        }
    }
    Some(deduped)
}

/// Breadth-first directory walk skipping heavy folders (`.git`, `node_modules`, `dist`, `target`, `.venv`).
#[must_use]
pub fn walk_files(cwd: &Path) -> Vec<String> {
    walk(cwd, |_| true, None).0
}

fn walk<F>(cwd: &Path, keep: F, until_ms: Option<u64>) -> (Vec<String>, bool)
where
    F: Fn(&str) -> bool,
{
    let mut files = Vec::new();
    let mut visited = 0usize;
    let mut cut = false;
    let mut level: Vec<PathBuf> = vec![cwd.to_path_buf()];

    let mut depth = 0usize;
    while depth <= MAX_DEPTH && !level.is_empty() && visited < MAX_ENTRIES {
        let mut next: Vec<PathBuf> = Vec::new();
        for directory in &level {
            if visited >= MAX_ENTRIES || until_ms.is_some_and(|until| current_time_ms() >= until) {
                cut = true;
                break;
            }
            let Ok(read_dir) = fs::read_dir(directory) else {
                continue;
            };
            let mut entries: Vec<(String, bool, bool)> = Vec::new();
            for item in read_dir.flatten() {
                let Ok(file_type) = item.file_type() else {
                    continue;
                };
                let name = item.file_name().to_string_lossy().into_owned();
                entries.push((name, file_type.is_dir(), file_type.is_file()));
            }
            entries.sort_by(|left, right| {
                left.1
                    .cmp(&right.1)
                    .then_with(|| locale_compare(&left.0, &right.0))
            });
            let mut taken = 0usize;
            for (name, is_dir, is_file) in entries {
                if visited >= MAX_ENTRIES {
                    cut = true;
                    break;
                }
                if SKIP_DIRS.contains(&name.as_str()) {
                    continue;
                }
                let path = directory.join(&name);
                if is_dir {
                    visited += 1;
                    next.push(path);
                } else if is_file && keep(&name) {
                    if taken >= MAX_FOLDER_ENTRIES {
                        cut = true;
                        continue;
                    }
                    visited += 1;
                    taken += 1;
                    if let Ok(rel) = path.strip_prefix(cwd) {
                        let rel_str = rel
                            .components()
                            .map(|c| c.as_os_str().to_string_lossy().into_owned())
                            .collect::<Vec<_>>()
                            .join("/");
                        files.push(rel_str);
                    }
                }
            }
        }
        level = next;
        depth += 1;
    }

    (files, cut || !level.is_empty())
}

/// Read file metadata for Markdown documents under `cwd`, bounded by `budget_ms`.
#[must_use]
pub fn read_markdown_documents(
    cwd: &Path,
    listed: Option<&[String]>,
    budget_ms: u64,
) -> ReadMarkdownResult {
    read_markdown_documents_at(cwd, listed, budget_ms, current_time_ms())
}

fn read_markdown_documents_at(
    cwd: &Path,
    listed: Option<&[String]>,
    budget_ms: u64,
    _now_ms: u64,
) -> ReadMarkdownResult {
    let until = current_time_ms().saturating_add(budget_ms);
    let (found_files, found_cut) = match listed {
        None => walk(cwd, is_markdown_name, Some(until)),
        Some(paths) => (paths.to_vec(), false),
    };
    let mut documents = Vec::new();
    let mut cut = found_cut;
    for path in found_files {
        if current_time_ms() >= until {
            cut = true;
            break;
        }
        if let Ok(meta) = fs::metadata(cwd.join(&path))
            && meta.is_file()
        {
            let modified = meta
                .modified()
                .ok()
                .map(format_system_time_iso)
                .unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_owned());
            documents.push(MarkdownDocument {
                path,
                size: meta.len(),
                modified,
            });
        }
    }
    ReadMarkdownResult { documents, cut }
}

fn is_markdown_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".md") || lower.ends_with(".markdown")
}

fn canonical_dir(cwd: &Path) -> String {
    if let Ok(real) = fs::canonicalize(cwd) {
        return real.to_string_lossy().into_owned();
    }
    if cwd.is_absolute() {
        return cwd.to_string_lossy().into_owned();
    }
    std::env::current_dir()
        .map(|base| base.join(cwd).to_string_lossy().into_owned())
        .unwrap_or_else(|_| cwd.to_string_lossy().into_owned())
}

fn ensure_search_index(entry: &mut CachedInventory) {
    entry.index.get_or_insert_with(|| {
        let mut lowers = Vec::with_capacity(entry.files.len());
        let mut non_ascii = Vec::with_capacity(entry.files.len());
        for path in &entry.files {
            lowers.push(path.to_lowercase());
            non_ascii.push(!path.is_ascii());
        }
        SearchIndex { lowers, non_ascii }
    });
}

fn clamp_pane_files_limit(limit: i64) -> usize {
    let effective = if limit == 0 { 20 } else { limit };
    effective.clamp(1, 100) as usize
}

fn subsequence(path: &str, query: &str, ascii: bool) -> bool {
    if query.is_empty() {
        return true;
    }
    if ascii {
        let q_bytes = query.as_bytes();
        let mut qi = 0usize;
        let mut target = q_bytes[0];
        for &b in path.as_bytes() {
            if b == target {
                qi += 1;
                if qi == q_bytes.len() {
                    return true;
                }
                target = q_bytes[qi];
            }
        }
        return false;
    }
    let query_chars: Vec<char> = query.chars().collect();
    let mut idx = 0usize;
    for ch in path.chars() {
        if ch == query_chars[idx] {
            idx += 1;
            if idx == query_chars.len() {
                return true;
            }
        }
    }
    false
}

fn utf16_len(s: &str) -> usize {
    if s.is_ascii() {
        s.len()
    } else {
        s.encode_utf16().count()
    }
}

fn utf16_index_of(haystack: &str, needle: &str) -> Option<usize> {
    let byte_idx = haystack.find(needle)?;
    Some(utf16_len(&haystack[..byte_idx]))
}

fn score_lower(lower: &str, query: &str, ascii: bool) -> f64 {
    let name = match lower.rfind('/') {
        Some(slash) => &lower[slash + 1..],
        None => lower,
    };
    if let Some(at) = utf16_index_of(lower, query) {
        let bonus = if name.contains(query) { 30.0 } else { 0.0 };
        return 300.0 - (at as f64) + bonus;
    }
    if subsequence(name, query, ascii) {
        return 200.0 - (utf16_len(name) as f64);
    }
    if subsequence(lower, query, ascii) {
        return 100.0 - (utf16_len(lower) as f64) / 1000.0;
    }
    -1.0
}

fn score_cached(
    path: &str,
    lower: &str,
    path_non_ascii: bool,
    query: &str,
    query_non_ascii: bool,
    query_nfc: Option<&str>,
) -> f64 {
    if query.is_empty() {
        return 1.0;
    }
    let ascii = !path_non_ascii && !query_non_ascii;
    let original = score_lower(lower, query, ascii);
    if original >= 0.0 || ascii {
        return original;
    }
    let path_nfc_lower = normalize_nfc(path).to_lowercase();
    score_lower(&path_nfc_lower, query_nfc.unwrap_or(query), false)
}

pub(crate) fn current_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Format a [`SystemTime`] as an ISO-8601 UTC string matching JavaScript `Date.prototype.toISOString()`.
#[must_use]
pub(crate) fn format_system_time_iso(time: SystemTime) -> String {
    let (secs, millis) = match time.duration_since(UNIX_EPOCH) {
        Ok(dur) => (
            i64::try_from(dur.as_secs()).unwrap_or(i64::MAX),
            dur.subsec_millis(),
        ),
        Err(err) => {
            let dur = err.duration();
            let sub = dur.subsec_millis();
            if sub == 0 {
                (-(i64::try_from(dur.as_secs()).unwrap_or(0)), 0)
            } else {
                (-(i64::try_from(dur.as_secs()).unwrap_or(0)) - 1, 1000 - sub)
            }
        }
    };
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// Howard Hinnant's civil-from-days algorithm (days since 1970-01-01).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365; // [0, 399]
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

/// Helper for tests/diff-driver to inspect cache stats if needed.
#[allow(dead_code)]
pub(crate) fn score_for_test(path: &str, query: &str) -> f64 {
    let normalized = js_trim(query).to_lowercase();
    let lower = path.to_lowercase();
    let query_non_ascii = !normalized.is_ascii();
    let query_nfc = if query_non_ascii {
        Some(normalize_nfc(&normalized))
    } else {
        None
    };
    score_cached(
        path,
        &lower,
        !path.is_ascii(),
        &normalized,
        query_non_ascii,
        query_nfc.as_deref(),
    )
}

/// Convenience map type alias for callers building query maps.
#[allow(dead_code)]
pub(crate) type DirMap<T> = HashMap<String, T>;
