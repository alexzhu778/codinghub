//! Read-only handoff archive search (rotate.mjs:5827-5882).

use super::*;
use codinghub_rpc_types::{RotateSearchHit, RotateSearchParams, RotateSearchResult};
use std::path::Path;

/// Snippet cap (JS `SEARCH_SNIPPET_MAX`).
pub const SEARCH_SNIPPET_MAX: usize = 160;
/// Default hit limit (JS `SEARCH_DEFAULT_LIMIT`).
pub const SEARCH_DEFAULT_LIMIT: i64 = 20;

fn escape_regexp(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for c in s.chars() {
        if matches!(c, '.' | '*' | '+' | '?' | '^' | '$' | '{' | '}' | '(' | ')' | '|' | '[' | ']' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn search_snippet(line_text: &str, re: &regex::Regex) -> String {
    let compressed: String = line_text.split_whitespace().collect::<Vec<_>>().join(" ");
    // JS compresses all whitespace runs (incl. leading/trailing trim).
    let idx = re.find(&compressed).map(|m| m.start()).unwrap_or(0);
    let len = compressed.chars().count();
    if len <= SEARCH_SNIPPET_MAX {
        return compressed;
    }
    // Work in char indices (JS string indices are UTF-16 units;
    // archive snippets are display text, char windows keep the
    // ≤160-char contract).
    let chars: Vec<char> = compressed.chars().collect();
    let idx_char = compressed[..idx.min(compressed.len())].chars().count();
    let max_start = len.saturating_sub(SEARCH_SNIPPET_MAX);
    let start = idx_char.saturating_sub(20).min(max_start);
    let mut window: String = chars[start..(start + SEARCH_SNIPPET_MAX).min(len)].iter().collect();
    let mut out_chars: Vec<char> = window.chars().collect();
    if start > 0 && !out_chars.is_empty() {
        out_chars[0] = '…';
    }
    if start + SEARCH_SNIPPET_MAX < len && !out_chars.is_empty() {
        let last = out_chars.len() - 1;
        out_chars[last] = '…';
    }
    window = out_chars.into_iter().collect();
    window
}

/// JS `searchArchive(root, role, keyword, opts)` (rotate.mjs:5852):
/// reverse-scan `archive/INDEX.md` then `archive/*.md` (filename
/// descending = newest first, file lines bottom-up), returning at
/// most `limit` hits of `{file, line, snippet}`.
pub fn search_archive(
    root: &Path,
    role: &str,
    keyword: &str,
    limit: i64,
) -> RotateSearchResult {
    let limit = if limit == 0 {
        SEARCH_DEFAULT_LIMIT
    } else {
        limit.clamp(1, 200)
    };
    let empty_result = |keyword: &str, limit: i64| RotateSearchResult {
        keyword: Some(keyword.to_string()),
        limit: Some(limit),
        hits: Vec::new(),
        items: Vec::new(),
        results: Vec::new(),
        total: None,
        extra: Default::default(),
    };
    let archive_dir = match handoff::get_handoff_dir(root, role) {
        Ok(d) => d.join("archive"),
        Err(_) => return empty_result(keyword, limit),
    };
    let pattern = format!("(?i){}", escape_regexp(keyword));
    let Ok(re) = regex::Regex::new(&pattern) else {
        return empty_result(keyword, limit);
    };
    let mut hits: Vec<RotateSearchHit> = Vec::new();
    let scan_file = |file_path: &Path, hits: &mut Vec<RotateSearchHit>| {
        if hits.len() as i64 >= limit {
            return;
        }
        let Ok(text) = std::fs::read_to_string(file_path) else {
            return;
        };
        let lines: Vec<&str> = text.split('\n').collect();
        let basename = file_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        for i in (0..lines.len()).rev() {
            if hits.len() as i64 >= limit {
                break;
            }
            if !re.is_match(lines[i]) {
                continue;
            }
            hits.push(RotateSearchHit {
                file: basename.clone(),
                line: (i + 1) as i64,
                snippet: search_snippet(lines[i], &re),
                extra: Default::default(),
            });
        }
    };
    scan_file(&archive_dir.join("INDEX.md"), &mut hits);
    let mut names: Vec<String> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&archive_dir) {
        names = entries
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|f| f.ends_with(".md") && f != "INDEX.md")
            .collect();
    }
    names.sort();
    names.reverse();
    for name in &names {
        if hits.len() as i64 >= limit {
            break;
        }
        scan_file(&archive_dir.join(name), &mut hits);
    }
    RotateSearchResult {
        keyword: Some(keyword.to_string()),
        limit: Some(limit),
        hits,
        items: Vec::new(),
        results: Vec::new(),
        total: None,
        extra: Default::default(),
    }
}

/// RPC-shaped search: resolves role/keyword/limit from
/// [`RotateSearchParams`] against `root` (JS CLI `--search` shape).
pub fn search_archive_params(
    root: &Path,
    params: &RotateSearchParams,
) -> RotateSearchResult {
    let role = params
        .role
        .as_deref()
        .map(str::trim)
        .unwrap_or_default();
    let keyword = params
        .query
        .clone()
        .flatten()
        .or_else(|| params.keyword.clone().flatten())
        .unwrap_or_default();
    let limit = params.limit.unwrap_or(0);
    search_archive(root, role, &keyword, limit)
}
