//! Target-project `AGENTS.md` derivation (port of
//! `initializer/src/agents-md.mjs`, 60 lines).
//!
//! JS exports mapped here: `deriveAgentsMd(sourcePath?)` ->
//! [`derive_agents_md`] (explicit file), [`derive_agents_md_for_templates`]
//! (the scaffold's templates-driven resolution, JS `resolveAgentsSourcePath`
//! order: toolbox-root `AGENTS.md`, workspace-root `AGENTS.md` guarded by
//! `ledger/` + `工具箱自身`, bundled `templates/AGENTS.md.toolbox`, finally
//! the toolbox-root path again), and the pure text transform as
//! [`derive_agents_md_text`].

use std::path::{Path, PathBuf};

fn is_toolbox_bullet(line: &str) -> bool {
    // /^-\s+\*\*(?:CodingHub|multi_cli) 工具箱自身/
    let Some(rest) = line.strip_prefix('-') else {
        return false;
    };
    let rest = rest.trim_start();
    rest.starts_with("**CodingHub 工具箱自身") || rest.starts_with("**multi_cli 工具箱自身")
}

fn is_target_bullet(line: &str) -> bool {
    // /^-\s+\*\*目标项目/
    let Some(rest) = line.strip_prefix('-') else {
        return false;
    };
    rest.trim_start().starts_with("**目标项目")
}

/// Pure text transform of JS `deriveAgentsMd` (everything after reading the
/// source file), byte-identical for ordinary `\n` sources.
pub fn derive_agents_md_text(src: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let mut skip = false;
    for line in src.split('\n') {
        if is_toolbox_bullet(line) {
            skip = true;
            continue;
        }
        if skip {
            if is_target_bullet(line) || line.starts_with('#') || line.trim().is_empty() {
                skip = false;
            } else {
                continue;
            }
        }
        out.push(line);
    }
    let joined = out.join("\n");
    let joined = replace_title(&joined);
    let joined = replace_changelog_phrase(&joined);
    let joined = strip_d_parens(&joined);
    let joined = strip_bare_d_refs(&joined);
    let joined = collapse_blank_runs(&joined);
    format!("{}\n", joined.trim_end())
}

fn replace_title(text: &str) -> String {
    // /^# (?:CodingHub|multi_cli) 文件架构契约（AGENTS\.md）/m — first match
    // only (no /g), earliest line-start occurrence of either alternative.
    const TO: &str = "# 项目文件架构契约（AGENTS.md）";
    let froms = [
        "# CodingHub 文件架构契约（AGENTS.md）",
        "# multi_cli 文件架构契约（AGENTS.md）",
    ];
    let mut start = 0usize;
    while start <= text.len() {
        for from in froms {
            if text[start..].starts_with(from) {
                let mut s = String::with_capacity(text.len());
                s.push_str(&text[..start]);
                s.push_str(TO);
                s.push_str(&text[start + from.len()..]);
                return s;
            }
        }
        match text[start..].find('\n') {
            Some(i) => start += i + 1,
            None => break,
        }
    }
    text.to_string()
}

fn replace_changelog_phrase(text: &str) -> String {
    // /（工具箱自身为 (?:`repo\/CHANGELOG\.md`|根 `CHANGELOG\.md`)，随产物分发）/g
    text.replace(
        "（工具箱自身为 `repo/CHANGELOG.md`，随产物分发）",
        "（随产物分发）",
    )
    .replace(
        "（工具箱自身为 根 `CHANGELOG.md`，随产物分发）",
        "（随产物分发）",
    )
}

fn is_ascii_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn strip_d_parens(text: &str) -> String {
    // /[（(]\s*D-(?:\d{3}|###)(?:[，,、][^）)]*)?[）)]/g
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < text.len() {
        let ch_len = text[i..].chars().next().map(|c| c.len_utf8()).unwrap_or(0);
        let ch = &text[i..i + ch_len];
        if (ch == "（" || ch == "(")
            && let Some(end) = match_d_paren(bytes, i, ch_len) {
                i = end;
                continue;
            }
        out.push_str(ch);
        i += ch_len;
    }
    out
}

fn match_d_paren(bytes: &[u8], start: usize, open_len: usize) -> Option<usize> {
    let mut i = start + open_len;
    // \s* between the opening paren and `D-`.
    while i < bytes.len() {
        let s = std::str::from_utf8(&bytes[i..]).unwrap_or("");
        match s.chars().next() {
            Some(c) if c.is_whitespace() => i += c.len_utf8(),
            _ => break,
        }
    }
    if bytes.get(i) != Some(&b'D') || bytes.get(i + 1) != Some(&b'-') {
        return None;
    }
    i += 2;
    if bytes[i..].starts_with(b"###")
        || (bytes.get(i).is_some_and(|b| b.is_ascii_digit())
            && bytes.get(i + 1).is_some_and(|b| b.is_ascii_digit())
            && bytes.get(i + 2).is_some_and(|b| b.is_ascii_digit()))
    {
        i += 3;
    } else {
        return None;
    }
    // Optional tail: [，,、] then anything up to (but excluding) ） or )
    let tail_len = if bytes[i..].starts_with("，".as_bytes())
        || bytes[i..].starts_with("、".as_bytes())
    {
        Some("，".len())
    } else if bytes.get(i) == Some(&b',') {
        Some(1)
    } else {
        None
    };
    if let Some(tail) = tail_len {
        i += tail;
        while i < bytes.len() {
            let s = std::str::from_utf8(&bytes[i..]).unwrap_or("");
            let c = s.chars().next()?;
            if c == '）' || c == ')' {
                break;
            }
            i += c.len_utf8();
        }
    }
    // Closing paren. JS allows either kind regardless of the opener.
    if bytes[i..].starts_with("）".as_bytes()) {
        Some(i + "）".len())
    } else if bytes.get(i) == Some(&b')') {
        Some(i + 1)
    } else {
        None
    }
}

fn strip_bare_d_refs(text: &str) -> String {
    // /\bD-(?:\d{3}|###)\b/g with JS ASCII \b semantics.
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < text.len() {
        if bytes.get(i) == Some(&b'D') && bytes.get(i + 1) == Some(&b'-') {
            let before_ok = i == 0 || !is_ascii_word_byte(bytes[i - 1]);
            let token_end = if bytes[i + 2..].starts_with(b"###")
                || (bytes.get(i + 2).is_some_and(|b| b.is_ascii_digit())
                    && bytes.get(i + 3).is_some_and(|b| b.is_ascii_digit())
                    && bytes.get(i + 4).is_some_and(|b| b.is_ascii_digit()))
            {
                Some(i + 5)
            } else {
                None
            };
            if before_ok
                && let Some(end) = token_end {
                    // JS `\b` after the token: a word boundary exists iff
                    // exactly one side is a word char. Digit tokens end in
                    // a word char; `###` tokens end in `#` (non-word), so
                    // the boundary condition flips for them.
                    let last_is_word = bytes[end - 1].is_ascii_digit();
                    let next_is_word =
                        end < bytes.len() && is_ascii_word_byte(bytes[end]);
                    if last_is_word != next_is_word {
                        i = end;
                        continue;
                    }
                }
        }
        let ch_len = text[i..].chars().next().map(|c| c.len_utf8()).unwrap_or(1);
        out.push_str(&text[i..i + ch_len]);
        i += ch_len;
    }
    out
}

fn collapse_blank_runs(text: &str) -> String {
    // /\n{3,}/g -> '\n\n'
    let mut out = String::with_capacity(text.len());
    let mut run = 0usize;
    for c in text.chars() {
        if c == '\n' {
            run += 1;
            if run <= 2 {
                out.push(c);
            }
        } else {
            run = 0;
            out.push(c);
        }
    }
    out
}

/// Resolve the agents source path exactly like JS `resolveAgentsSourcePath`,
/// given the toolbox root and the bundled template path. `source_path` wins
/// when given (JS returns it verbatim).
pub fn resolve_agents_source_path(
    source_path: Option<&Path>,
    toolbox_root: &Path,
    bundled_path: &Path,
) -> PathBuf {
    if let Some(p) = source_path {
        return p.to_path_buf();
    }
    let repo_root_agents = toolbox_root.join("AGENTS.md");
    if repo_root_agents.exists() {
        return repo_root_agents;
    }
    let workspace_root = toolbox_root.parent().map(Path::to_path_buf);
    if let Some(ws) = workspace_root {
        let workspace_agents = ws.join("AGENTS.md");
        if workspace_agents.exists()
            && ws.join("ledger").exists()
            && std::fs::read_to_string(&workspace_agents)
                .map(|s| s.contains("工具箱自身"))
                .unwrap_or(false)
        {
            return workspace_agents;
        }
    }
    if bundled_path.exists() {
        return bundled_path.to_path_buf();
    }
    repo_root_agents
}

/// JS `deriveAgentsMd(sourcePath)` with an explicit source file.
pub fn derive_agents_md(source_path: &Path) -> std::io::Result<String> {
    let src = std::fs::read_to_string(source_path)?;
    Ok(derive_agents_md_text(&src))
}

/// Derive using the JS resolution order rooted at `toolbox_root`, with the
/// bundled template at `bundled_path` (typically
/// `<toolbox>/initializer/templates/AGENTS.md.toolbox`).
pub fn derive_agents_md_from_toolbox(
    toolbox_root: &Path,
    bundled_path: &Path,
) -> std::io::Result<String> {
    let src_path = resolve_agents_source_path(None, toolbox_root, bundled_path);
    derive_agents_md(&src_path)
}

/// Derive for a scaffold templates directory (`initializer/templates`):
/// toolbox root is two levels up, bundled file is
/// `<templates_dir>/AGENTS.md.toolbox`. This is the form the scaffold
/// applier uses, so no host home directory is ever consulted.
pub fn derive_agents_md_for_templates(templates_dir: &Path) -> std::io::Result<String> {
    let bundled = templates_dir.join("AGENTS.md.toolbox");
    let toolbox_root = templates_dir
        .parent()
        .and_then(|p| p.parent())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| templates_dir.to_path_buf());
    derive_agents_md_from_toolbox(&toolbox_root, &bundled)
}
