use std::fs;
use std::path::{Path, PathBuf};

use regex::Regex;

/// Lightweight glob matcher & directory scanner matching Bun.Glob semantics used by `pi` and `omp`.
#[derive(Debug, Clone)]
pub struct Glob {
    pattern: String,
    regex: Regex,
}

const MAX_GLOB_FOLDERS: usize = 1000;
const MAX_GLOB_DEPTH: usize = 32;

fn static_abs_prefix(norm_pat: &str) -> PathBuf {
    let mut prefix = PathBuf::from("/");
    for seg in norm_pat.trim_start_matches('/').split('/') {
        if seg.is_empty()
            || seg.contains('*')
            || seg.contains('?')
            || seg.contains('[')
            || seg.contains('{')
        {
            break;
        }
        prefix.push(seg);
    }
    prefix
}

impl Glob {
    pub fn new(pattern: &str) -> Result<Self, regex::Error> {
        let re_str = glob_to_regex(pattern);
        let regex = Regex::new(&format!("^{re_str}$"))?;
        Ok(Self {
            pattern: pattern.to_string(),
            regex,
        })
    }

    pub fn is_match(&self, text: &str) -> bool {
        let normalized = text.replace('\\', "/");
        self.regex.is_match(&normalized)
    }

    /// Scans `cwd` for files and directories matching the glob pattern (matching `Bun.Glob.scanSync({ cwd, absolute: true, onlyFiles: false })`).
    pub fn scan_sync(&self, cwd: &Path) -> Vec<PathBuf> {
        let mut results = Vec::new();
        let norm_pat = self.pattern.replace('\\', "/");
        let is_abs = Path::new(&norm_pat).is_absolute();
        let base = if is_abs {
            static_abs_prefix(&norm_pat)
        } else {
            cwd.to_path_buf()
        };
        if is_abs && self.is_match(&base.to_string_lossy().replace('\\', "/")) && base.exists() {
            results.push(base.clone());
        }
        let mut visited = std::collections::HashSet::new();
        let mut folders_left = MAX_GLOB_FOLDERS;
        self.scan_dir(&base, &base, is_abs, 0, &mut folders_left, &mut visited, &mut results);
        results
    }

    #[allow(clippy::too_many_arguments)]
    fn scan_dir(
        &self,
        root: &Path,
        dir: &Path,
        is_abs: bool,
        depth: usize,
        folders_left: &mut usize,
        visited: &mut std::collections::HashSet<PathBuf>,
        results: &mut Vec<PathBuf>,
    ) {
        if depth > MAX_GLOB_DEPTH || *folders_left == 0 {
            return;
        }
        let Ok(canon) = fs::canonicalize(dir) else {
            return;
        };
        if !visited.insert(canon) {
            return;
        }
        *folders_left -= 1;
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let candidate = if is_abs {
                path.to_string_lossy().replace('\\', "/")
            } else {
                path.strip_prefix(root)
                    .map(|p| p.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_default()
            };
            if self.is_match(&candidate) {
                results.push(path.clone());
            }
            if let Ok(meta) = fs::metadata(&path)
                && meta.is_dir()
            {
                self.scan_dir(root, &path, is_abs, depth + 1, folders_left, visited, results);
            }
        }
    }
}

fn glob_to_regex(pattern: &str) -> String {
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        match ch {
            '\\' if i + 1 < chars.len() => {
                i += 1;
                out.push_str(&regex::escape(&chars[i].to_string()));
            }
            '*' => {
                if i + 1 < chars.len() && chars[i + 1] == '*' {
                    i += 1;
                    if i + 1 < chars.len() && chars[i + 1] == '/' {
                        i += 1;
                        out.push_str("(?:.*/)?");
                    } else {
                        out.push_str(".*");
                    }
                } else {
                    out.push_str("[^/]*");
                }
            }
            '?' => out.push_str("[^/]"),
            '[' => {
                if let Some(end) = chars[i + 1..].iter().position(|&c| c == ']') {
                    let body: String = chars[i + 1..i + 1 + end].iter().collect();
                    let body = if let Some(rest) = body.strip_prefix('!') {
                        format!("^{rest}")
                    } else {
                        body
                    };
                    out.push('[');
                    out.push_str(&body);
                    out.push(']');
                    i = i + 1 + end;
                } else {
                    out.push_str("\\[");
                }
            }
            '{' => {
                if let Some(end) = find_matching_brace(&chars, i) {
                    let inner: String = chars[i + 1..end].iter().collect();
                    let alts: Vec<String> = inner.split(',').map(glob_to_regex).collect();
                    out.push_str("(?:");
                    out.push_str(&alts.join("|"));
                    out.push(')');
                    i = end;
                } else {
                    out.push_str("\\{");
                }
            }
            _ => out.push_str(&regex::escape(&ch.to_string())),
        }
        i += 1;
    }
    out
}

fn find_matching_brace(chars: &[char], start: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (offset, &ch) in chars[start..].iter().enumerate() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(start + offset);
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod carbon_007_m10_regression {
    use super::*;

    #[test]
    fn abs_glob_uses_static_prefix_instead_of_root() {
        let base = std::env::temp_dir().join(format!("ovis-glob-m10-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let skills = base.join("skills");
        fs::create_dir_all(&skills).expect("mkdir");
        fs::write(skills.join("a.md"), "ok").expect("write");
        let pat = format!("{}/*.md", skills.to_string_lossy().replace('\\', "/"));
        assert_eq!(static_abs_prefix(&pat), skills);
        let g = Glob::new(&pat).expect("glob");
        let found = g.scan_sync(&base);
        assert_eq!(found, vec![skills.join("a.md")]);
        let _ = fs::remove_dir_all(&base);
    }
}
