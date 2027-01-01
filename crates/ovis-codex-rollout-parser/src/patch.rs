//! Port of `ovis/shared/patch.ts` for Codex `apply_patch` payloads.

use js_blank::{is_js_whitespace, js_trim, js_trim_start};

const BEGIN: &str = "*** Begin Patch";
const CALL: &str = "tools.apply_patch(";

/// Returns the `"..."` or `` `...` `` literal opening at byte offset `at`, quotes included,
/// or `None` when none closes.
fn literal_at(input: &str, at: usize) -> Option<&str> {
    let bytes = input.as_bytes();
    let quote = *bytes.get(at)?;
    if quote != b'"' && quote != b'`' {
        return None;
    }
    let mut search = at + 1;
    while let Some(rel) = input[search..].find(quote as char) {
        let end = search + rel;
        let mut slash = end;
        while slash > 0 && bytes[slash - 1] == b'\\' {
            slash -= 1;
        }
        // An odd run of backslashes escapes this quote; an even one is escaped pairs.
        if (end - slash).is_multiple_of(2) {
            return Some(&input[at..=end]);
        }
        search = end + 1;
    }
    None
}

/// Extracts a Codex `*** Begin Patch` block from an `apply_patch` input or `tools.apply_patch(...)` call.
#[must_use]
pub fn patch_text(input: &str) -> Option<String> {
    let trimmed = js_trim_start(input);
    if trimmed.starts_with(BEGIN) {
        return Some(trimmed.to_string());
    }
    let mut literal: Option<&str> = None;
    let mut search = 0usize;
    while let Some(rel) = input[search..].find(CALL) {
        let call = search + rel;
        let mut at = call + CALL.len();
        while let Some(ch) = input[at..].chars().next() {
            if is_js_whitespace(ch) {
                at += ch.len_utf8();
            } else {
                break;
            }
        }
        if let Some(found) = literal_at(input, at) {
            literal = Some(found);
            break;
        }
        search = call + CALL.len();
    }
    let literal = literal?;
    let text = if let Some(inner) = literal.strip_prefix('`').and_then(|s| s.strip_suffix('`')) {
        inner.replace("\\`", "`")
    } else {
        serde_json::from_str::<String>(literal).ok()?
    };
    let text_trimmed = js_trim_start(&text);
    text_trimmed
        .starts_with(BEGIN)
        .then(|| text_trimmed.to_string())
}

/// Extracts deduplicated file paths from `*** (Update|Add|Delete) File: <path>` headers.
#[must_use]
pub fn patch_files(patch: &str) -> Vec<String> {
    let mut files = Vec::new();
    for raw_line in patch.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let rest = line
            .strip_prefix("*** Update File: ")
            .or_else(|| line.strip_prefix("*** Add File: "))
            .or_else(|| line.strip_prefix("*** Delete File: "));
        if let Some(target) = rest {
            if target.is_empty() {
                continue;
            }
            let file = js_trim(target).to_string();
            if !files.contains(&file) {
                files.push(file);
            }
        }
    }
    files
}
