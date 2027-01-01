use std::sync::OnceLock;

use regex::Regex;

use crate::core_compat::shared::cached_regex;
use crate::js_blank::{is_js_blank, is_js_whitespace, js_trim, js_trim_end, js_trim_start};

// ===========================================================================
// Part 1: Chat Markdown scanner (port of work/ovis/shared/markdown.ts)
// ===========================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InlineNode {
    Text(String),
    Code(String),
    Math(String),
    Strong(Vec<InlineNode>),
    Em(Vec<InlineNode>),
    Del(Vec<InlineNode>),
    Link {
        href: String,
        children: Vec<InlineNode>,
    },
    Image {
        alt: String,
        src: String,
    },
    File {
        path: String,
        written: Option<String>,
        children: Vec<InlineNode>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListItem {
    pub content: Vec<InlineNode>,
    pub checked: Option<bool>,
    pub blocks: Vec<MarkdownBlock>,
    pub number: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkdownBlock {
    Math(String),
    Heading {
        level: usize,
        content: Vec<InlineNode>,
    },
    Paragraph {
        lines: Vec<Vec<InlineNode>>,
    },
    List {
        ordered: bool,
        start: Option<usize>,
        items: Vec<ListItem>,
    },
    Blockquote {
        blocks: Vec<MarkdownBlock>,
    },
    Code {
        language: String,
        value: String,
    },
    Table,
    Hr,
}

const LIST_NUMBER_LIMIT: usize = (1usize << 31) - 1;
const MAX_INLINE_DEPTH: usize = 16;
const MAX_QUOTE_DEPTH: usize = 32;

pub fn shown_text(nodes: &[InlineNode], addresses: bool) -> Option<String> {
    let mut out = String::new();
    for node in nodes {
        match node {
            InlineNode::Text(v) | InlineNode::Code(v) => out.push_str(v),
            InlineNode::Strong(children) | InlineNode::Em(children) | InlineNode::Del(children) => {
                out.push_str(&shown_text(children, addresses)?);
            }
            InlineNode::Link { href, children } => {
                let words = shown_text(children, false)?;
                let mailto_stripped = href.strip_prefix("mailto:").unwrap_or(href);
                if addresses && !href.is_empty() && words != *href && words != mailto_stripped {
                    out.push_str(&words);
                    out.push_str(" (");
                    out.push_str(href);
                    out.push(')');
                } else {
                    out.push_str(&words);
                }
            }
            InlineNode::File {
                path,
                written,
                children,
            } => {
                let words = shown_text(children, false)?;
                let href = written.as_deref().unwrap_or(path.as_str());
                let mailto_stripped = href.strip_prefix("mailto:").unwrap_or(href);
                if addresses && !href.is_empty() && words != href && words != mailto_stripped {
                    out.push_str(&words);
                    out.push_str(" (");
                    out.push_str(href);
                    out.push(')');
                } else {
                    out.push_str(&words);
                }
            }
            InlineNode::Math(_) | InlineNode::Image { .. } => return None,
        }
    }
    Some(out)
}

fn safe_markdown_href(href: &str) -> Option<String> {
    let value = js_trim(href);
    let lower = value.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("mailto:")
    {
        Some(value.to_string())
    } else {
        None
    }
}

fn web_like_href_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &RE,
        r"(?i)^([a-z0-9-]+(?:\.[a-z0-9-]+)*\.[a-z]{2,})(?::\d+)?(/\S*)?$",
    )
}

fn localhost_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &RE,
        r"(?i)^(?:localhost(?::\d+)?|\d{1,3}(?:\.\d{1,3}){3}:\d+|\d{1,3}(?:\.\d{1,3}){3}/)(?:\S*)?$",
    )
}

fn web_like_href(target: &str) -> Option<String> {
    let value = js_trim(target);
    if localhost_re().is_some_and(|re| re.is_match(value)) {
        return Some(format!("http://{value}"));
    }
    let caps = web_like_href_re()?.captures(value)?;
    let host = caps.get(1)?.as_str();
    let has_path = caps.get(2).is_some();
    if host
        .as_bytes()
        .get(..4)
        .is_some_and(|b| b.eq_ignore_ascii_case(b"www."))
        || has_path
    {
        Some(format!("https://{value}"))
    } else {
        None
    }
}

fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn file_uri_path(uri: &str) -> Option<String> {
    if !uri
        .as_bytes()
        .get(..8)
        .is_some_and(|b| b.eq_ignore_ascii_case(b"file:///"))
    {
        return None;
    }
    if uri.bytes().any(|b| b <= 0x1F || b == 0x7F) {
        return None;
    }
    let rest = &uri[7..]; // starts with '/'
    if rest.contains('?') || rest.contains('#') {
        return None;
    }
    let decoded = percent_decode(rest)?;
    if decoded.bytes().any(|b| b <= 0x1F || b == 0x7F)
        || decoded.starts_with("//")
        || decoded.starts_with("\\\\")
        || decoded.starts_with("/\\")
        || decoded.starts_with("\\/")
    {
        return None;
    }
    let b = decoded.as_bytes();
    if b.len() >= 4
        && b[0] == b'/'
        && b[1].is_ascii_alphabetic()
        && b[2] == b':'
        && (b[3] == b'/' || b[3] == b'\\')
    {
        Some(decoded[1..].to_string())
    } else {
        Some(decoded)
    }
}

fn scheme_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"(?i)^[a-z][a-z0-9+.-]*:")
}

fn win_drive_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"(?i)^[a-z]:[\\/]")
}

fn line_suffix_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"(?::\d+){1,2}$|#L\d+(?:-L?\d+)?$")
}

fn percent_hex_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"(?i)%[0-9a-f]{2}")
}

fn markdown_file_target(href: &str) -> Option<String> {
    let value = js_trim(href);
    if value
        .as_bytes()
        .get(..8)
        .is_some_and(|b| b.eq_ignore_ascii_case(b"file:///"))
    {
        return file_uri_path(value);
    }
    if value.is_empty() || value.starts_with('#') {
        return None;
    }
    let target = if let Some(hash_idx) = value.find('#') {
        let frag = &value[hash_idx..];
        let is_line_frag = line_suffix_re().is_some_and(|re| re.is_match(frag));
        if is_line_frag {
            value
        } else {
            &value[..hash_idx]
        }
    } else {
        value
    };
    let path = match line_suffix_re().and_then(|re| re.find(target)) {
        Some(m) => &target[..m.start()],
        None => target,
    };
    if path.is_empty()
        || (scheme_re().is_some_and(|re| re.is_match(path))
            && !win_drive_re().is_some_and(|re| re.is_match(path)))
        || (path.len() != target.len() && !path.contains('.') && !path.contains('/'))
    {
        return None;
    }
    let decoded = percent_decode(path).unwrap_or_else(|| path.to_string());
    let bad_decoded = decoded.bytes().any(|b| b <= 0x1F || b == 0x7F)
        || line_suffix_re().is_some_and(|re| re.is_match(&decoded))
        || decoded.chars().next().is_some_and(is_js_whitespace)
        || decoded.chars().next_back().is_some_and(is_js_whitespace);
    let final_path = if bad_decoded {
        path.to_string()
    } else {
        decoded
    };
    Some(format!("{final_path}{}", &target[path.len()..]))
}

fn markdown_file_node(href: &str, children: Vec<InlineNode>) -> Option<InlineNode> {
    let path = markdown_file_target(href)?;
    let written = js_trim(href);
    let has_file_prefix = written
        .as_bytes()
        .get(..5)
        .is_some_and(|b| b.eq_ignore_ascii_case(b"file:"));
    let has_pct = percent_hex_re().is_some_and(|re| re.is_match(written));
    let keep_written = !has_file_prefix && has_pct && path != written;
    Some(InlineNode::File {
        path,
        written: if keep_written {
            Some(written.to_string())
        } else {
            None
        },
        children,
    })
}

fn trim_url(url: &str) -> &str {
    const TRAILING: &str = ".,:;!?'\"*_~";
    let mut end = url.len();
    let mut opened = 0usize;
    let mut closed = 0usize;
    for ch in url.chars() {
        if ch == '(' {
            opened += 1;
        } else if ch == ')' {
            closed += 1;
        }
    }
    loop {
        let Some(last) = url[..end].chars().next_back() else {
            break;
        };
        if TRAILING.contains(last) {
            end -= last.len_utf8();
            continue;
        }
        if last == ')' && closed > opened {
            end -= 1;
            closed -= 1;
            continue;
        }
        break;
    }
    &url[..end]
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_' || is_mark_char(ch)
}

fn is_mark_char(ch: char) -> bool {
    let cp = ch as u32;
    matches!(
        cp,
        0x0300..=0x036F
            | 0x0483..=0x0489
            | 0x0591..=0x05BD
            | 0x0610..=0x061A
            | 0x064B..=0x065F
            | 0x0670
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x20D0..=0x20FF
            | 0xFE20..=0xFE2F
    )
}

fn is_math_break(ch: char) -> bool {
    matches!(ch, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

fn currency_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^\$\d[\d.,]*\s+\p{L}")
}

fn inline_link_dest(inside: &str) -> String {
    if let Some(rest) = inside.strip_prefix('<') {
        let mut out = String::new();
        let mut chars = rest.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                if let Some(next) = chars.next() {
                    if next == '<' || next == '>' {
                        out.push(next);
                    } else {
                        out.push('\\');
                        out.push(next);
                    }
                }
            } else if ch == '>' {
                return out;
            } else {
                out.push(ch);
            }
        }
    }
    match inside.find(is_js_whitespace) {
        Some(idx) => inside[..idx].to_string(),
        None => inside.to_string(),
    }
}

/// Try to match one inline markdown token starting at `source[start..]` (exact semantics of `RE_MARKER` in `shared/markdown.ts`).
fn match_inline_token(source: &str, start: usize) -> Option<usize> {
    let rest = &source[start..];
    let first = rest.chars().next()?;

    // 1. Backtick code span: `[^`\n]+`
    if first == '`' {
        let after = &rest[1..];
        let mut i = 0;
        for (idx, ch) in after.char_indices() {
            if ch == '\n' {
                return None;
            }
            if ch == '`' {
                if idx > 0 {
                    return Some(start + 1 + idx + 1);
                }
                return None;
            }
            i = idx + ch.len_utf8();
        }
        let _ = i;
        return None;
    }

    // 2. \(...\) math
    if let Some(after) = rest.strip_prefix(r"\(") {
        for (idx, ch) in after.char_indices() {
            if is_math_break(ch) {
                return None;
            }
            if idx > 0 && after[idx..].starts_with(r"\)") {
                return Some(start + 2 + idx + 2);
            }
        }
        return None;
    }

    // 3. $...$ math
    if first == '$' {
        if let Some(prev) = source[..start].chars().next_back()
            && (prev.is_ascii_alphanumeric() || prev == '\\' || prev == '$')
        {
            return None;
        }
        let after = &rest[1..];
        let first_inner = after.chars().next()?;
        if is_js_whitespace(first_inner) || first_inner == '$' || first_inner == '`' {
            return None;
        }
        let mut prev_ch = first_inner;
        let first_len = first_inner.len_utf8();
        for (idx, ch) in after.char_indices() {
            if is_math_break(ch) || ch == '`' {
                return None;
            }
            if idx > 0 && ch == '$' {
                if is_js_whitespace(prev_ch) || prev_ch == '\\' || prev_ch == '$' {
                    return None;
                }
                if idx == first_len && prev_ch == '\\' {
                    return None;
                }
                let end = start + 1 + idx + 1;
                if let Some(next_ch) = source[end..].chars().next()
                    && (next_ch.is_ascii_alphanumeric()
                        || matches!(next_ch, '_' | '$' | '{' | '#' | '@' | '*' | '(' | '`'))
                {
                    return None;
                }
                let token = &source[start..end];
                if currency_re().is_some_and(|re| re.is_match(token)) {
                    return None;
                }
                return Some(end);
            }
            prev_ch = ch;
        }
        return None;
    }

    // 4. [label](dest) link/image
    if first == '[' {
        let after = &rest[1..];
        let mut close_bracket = None;
        for (idx, ch) in after.char_indices() {
            if ch == '\n' {
                return None;
            }
            if ch == ']' {
                if idx == 0 {
                    return None;
                }
                close_bracket = Some(idx);
                break;
            }
        }
        let cb = close_bracket?;
        let after_bracket = &after[cb + 1..];
        if !after_bracket.starts_with('(') {
            return None;
        }
        let dest_start = &after_bracket[1..];
        let after_dest: &str;
        if let Some(angle_rest) = dest_start.strip_prefix('<') {
            let mut found = None;
            let mut i = 0;
            let bytes = angle_rest.as_bytes();
            while i < bytes.len() {
                if bytes[i] == b'\n' || bytes[i] == b'<' {
                    return None;
                }
                if bytes[i] == b'\\' {
                    if i + 1 < bytes.len() && bytes[i + 1] != b'\n' {
                        i += 2;
                        continue;
                    }
                    return None;
                }
                if bytes[i] == b'>' {
                    if i == 0 {
                        return None;
                    }
                    found = Some(i);
                    break;
                }
                i += 1;
            }
            let ag_end = found?;
            after_dest = &angle_rest[ag_end + 1..];
        } else {
            let first_d = dest_start.chars().next()?;
            if is_js_whitespace(first_d) || first_d == ')' || first_d == '<' {
                return None;
            }
            let mut end_d = dest_start.len();
            for (idx, ch) in dest_start.char_indices() {
                if is_js_whitespace(ch) || ch == ')' {
                    end_d = idx;
                    break;
                }
            }
            after_dest = &dest_start[end_d..];
        }
        let close_paren_offset: usize;
        if after_dest.starts_with(')') {
            close_paren_offset = source.len() - after_dest.len() + 1;
        } else if after_dest.starts_with(' ') || after_dest.starts_with('\t') {
            let trimmed_t = after_dest.trim_start_matches([' ', '\t']);
            let quote = trimmed_t.chars().next()?;
            let close_q = match quote {
                '"' => '"',
                '\'' => '\'',
                '(' => ')',
                _ => return None,
            };
            let title_rest = &trimmed_t[1..];
            let mut end_t = None;
            for (idx, ch) in title_rest.char_indices() {
                if ch == '\n' || (quote == '(' && ch == '(') {
                    return None;
                }
                if ch == close_q {
                    end_t = Some(idx);
                    break;
                }
            }
            let et = end_t?;
            let after_t = &title_rest[et + 1..];
            if !after_t.starts_with(')') {
                return None;
            }
            close_paren_offset = source.len() - after_t.len() + 1;
        } else {
            return None;
        }
        return Some(close_paren_offset);
    }

    // 5. <https?://...>
    if rest.starts_with("<http://") || rest.starts_with("<https://") {
        let after = &rest[1..];
        for (idx, ch) in after.char_indices() {
            if is_js_whitespace(ch) || ch == '<' {
                return None;
            }
            if ch == '>' {
                if idx > 8 {
                    return Some(start + 1 + idx + 1);
                }
                return None;
            }
        }
        return None;
    }

    // 6. file:///...
    if let Some(after) = rest.strip_prefix("file:///") {
        let mut len = 0;
        for (idx, ch) in after.char_indices() {
            let cp = ch as u32;
            if (0x21..=0x3B).contains(&cp)
                || cp == 0x3D
                || (0x3F..=0x5F).contains(&cp)
                || (0x61..=0x7E).contains(&cp)
            {
                len = idx + ch.len_utf8();
            } else {
                break;
            }
        }
        if len > 0 {
            return Some(start + 8 + len);
        }
        return None;
    }

    // 7. https?://...
    if rest.starts_with("http://") || rest.starts_with("https://") {
        let prefix_len = if rest.starts_with("https://") { 8 } else { 7 };
        let after = &rest[prefix_len..];
        let mut len = 0;
        for (idx, ch) in after.char_indices() {
            let cp = ch as u32;
            if (0x21..=0x3B).contains(&cp) || cp == 0x3D || (0x3F..=0x7E).contains(&cp) {
                len = idx + ch.len_utf8();
            } else {
                break;
            }
        }
        if len > 0 {
            return Some(start + prefix_len + len);
        }
        return None;
    }

    // 8. www....
    if let Some(after) = rest.strip_prefix("www.") {
        if let Some(prev) = source[..start].chars().next_back()
            && (prev.is_ascii_alphanumeric() || matches!(prev, '_' | '.' | '@' | '/' | '-'))
        {
            return None;
        }
        let mut len = 0;
        for (idx, ch) in after.char_indices() {
            let cp = ch as u32;
            if (0x21..=0x3B).contains(&cp) || cp == 0x3D || (0x3F..=0x7E).contains(&cp) {
                len = idx + ch.len_utf8();
            } else {
                break;
            }
        }
        if len > 0 {
            return Some(start + 4 + len);
        }
        return None;
    }

    // 9. **...** strong
    if let Some(after) = rest.strip_prefix("**") {
        for (idx, ch) in after.char_indices() {
            if ch == '\n' {
                return None;
            }
            if ch == '*' {
                if idx > 0 && after[idx..].starts_with("**") {
                    return Some(start + 2 + idx + 2);
                }
                return None;
            }
        }
        return None;
    }

    // 10. *...*(?!*) em
    if first == '*' {
        let prev_star = source[..start].ends_with('*');
        if prev_star {
            return None;
        }
        let after = &rest[1..];
        for (idx, ch) in after.char_indices() {
            if ch == '\n' {
                return None;
            }
            if ch == '*' {
                if idx > 0 && !after[idx + 1..].starts_with('*') {
                    return Some(start + 1 + idx + 1);
                }
                return None;
            }
        }
        return None;
    }

    // 11. ~~...~~ del
    if let Some(after) = rest.strip_prefix("~~") {
        for (idx, ch) in after.char_indices() {
            if ch == '\n' {
                return None;
            }
            if ch == '~' {
                if idx > 0 && after[idx..].starts_with("~~") {
                    return Some(start + 2 + idx + 2);
                }
                return None;
            }
        }
        return None;
    }

    // 12. __...__ or _..._
    if first == '_' {
        if let Some(prev) = source[..start].chars().next_back()
            && is_word_char(prev)
        {
            return None;
        }
        if let Some(after) = rest.strip_prefix("__")
            && let Some(fc) = after.chars().next()
            && !is_js_whitespace(fc)
            && fc != '\n'
        {
            let mut prev_ch = fc;
            for (idx, ch) in after.char_indices() {
                if ch == '\n' {
                    break;
                }
                if idx > 0 && after[idx..].starts_with("__") && !is_js_whitespace(prev_ch) {
                    let end = start + 2 + idx + 2;
                    if !source[end..].chars().next().is_some_and(is_word_char) {
                        return Some(end);
                    }
                }
                prev_ch = ch;
            }
        }
        let after = &rest[1..];
        let fc = after.chars().next()?;
        if is_js_whitespace(fc) || fc == '\n' {
            return None;
        }
        let mut prev_ch = fc;
        for (idx, ch) in after.char_indices() {
            if ch == '\n' {
                return None;
            }
            if idx > 0 && ch == '_' && !is_js_whitespace(prev_ch) {
                let end = start + 1 + idx + 1;
                if !source[end..].chars().next().is_some_and(is_word_char) {
                    return Some(end);
                }
            }
            prev_ch = ch;
        }
        return None;
    }

    None
}

pub fn parse_inline(source: &str, links: bool, depth: usize) -> Vec<InlineNode> {
    if depth > MAX_INLINE_DEPTH {
        return if source.is_empty() {
            Vec::new()
        } else {
            vec![InlineNode::Text(source.to_string())]
        };
    }

    let mut nodes: Vec<InlineNode> = Vec::new();
    let mut offset = 0usize;
    let mut pos = 0usize;

    while pos < source.len() {
        let ch = match source[pos..].chars().next() {
            Some(c) => c,
            None => break,
        };
        let could_open = matches!(ch, '`' | '[' | '<' | '*' | '_' | '~' | '$' | '\\')
            || source[pos..].starts_with("file:///")
            || source[pos..].starts_with("http://")
            || source[pos..].starts_with("https://")
            || source[pos..].starts_with("www.");

        if !could_open {
            pos += ch.len_utf8();
            continue;
        }

        let Some(end) = match_inline_token(source, pos) else {
            pos += ch.len_utf8();
            continue;
        };

        let index = pos;
        let mut token = &source[index..end];
        let is_image = token.starts_with('[') && index > offset && source[..index].ends_with('!');
        let text_end = if is_image { index - 1 } else { index };
        if text_end > offset {
            nodes.push(InlineNode::Text(source[offset..text_end].to_string()));
        }

        if token.starts_with("file:///") {
            token = trim_url(token);
            let path = file_uri_path(token);
            if links && let Some(p) = path {
                nodes.push(InlineNode::File {
                    path: p,
                    written: None,
                    children: vec![InlineNode::Text(token.to_string())],
                });
            } else {
                nodes.push(InlineNode::Text(token.to_string()));
            }
        } else if token.starts_with('<') {
            let url = &token[1..token.len() - 1];
            if links {
                nodes.push(InlineNode::Link {
                    href: url.to_string(),
                    children: vec![InlineNode::Text(url.to_string())],
                });
            } else {
                nodes.push(InlineNode::Text(token.to_string()));
            }
        } else if token.starts_with("http://")
            || token.starts_with("https://")
            || token.starts_with("www.")
        {
            token = trim_url(token);
            let href = if token.starts_with("www.") {
                format!("https://{token}")
            } else {
                token.to_string()
            };
            if links {
                nodes.push(InlineNode::Link {
                    href,
                    children: vec![InlineNode::Text(token.to_string())],
                });
            } else {
                nodes.push(InlineNode::Text(token.to_string()));
            }
        } else if token.starts_with('`') {
            nodes.push(InlineNode::Code(token[1..token.len() - 1].to_string()));
        } else if token.starts_with(r"\(") {
            nodes.push(InlineNode::Math(token[2..token.len() - 2].to_string()));
        } else if token.starts_with('$') {
            nodes.push(InlineNode::Math(token[1..token.len() - 1].to_string()));
        } else if token.starts_with('[') {
            if let Some(close) = token.find(']') {
                let label = &token[1..close];
                let target = inline_link_dest(&token[close + 2..token.len() - 1]);
                let href = safe_markdown_href(&target).or_else(|| web_like_href(&target));
                let children = parse_inline(label, false, depth);
                let shown = if let Some(h) = href {
                    InlineNode::Link { href: h, children }
                } else if let Some(file_node) = markdown_file_node(&target, children) {
                    file_node
                } else {
                    InlineNode::Text(label.to_string())
                };
                if is_image {
                    nodes.push(InlineNode::Image {
                        alt: label.to_string(),
                        src: target,
                    });
                } else {
                    nodes.push(shown);
                }
            }
        } else if token.starts_with("**") || token.starts_with("__") {
            nodes.push(InlineNode::Strong(parse_inline(
                &token[2..token.len() - 2],
                links,
                depth + 1,
            )));
        } else if token.starts_with("~~") {
            nodes.push(InlineNode::Del(parse_inline(
                &token[2..token.len() - 2],
                links,
                depth + 1,
            )));
        } else {
            nodes.push(InlineNode::Em(parse_inline(
                &token[1..token.len() - 1],
                links,
                depth + 1,
            )));
        }

        offset = index + token.len();
        pos = offset;
    }

    if offset < source.len() {
        nodes.push(InlineNode::Text(source[offset..].to_string()));
    }
    nodes
}

fn is_table_separator(line: &str) -> bool {
    let mut row = js_trim(line);
    if let Some(r) = row.strip_prefix('|') {
        row = r;
    }
    if let Some(r) = row.strip_suffix('|') {
        row = r;
    }
    let cols: Vec<&str> = row.split('|').collect();
    cols.len() >= 2
        && cols.iter().all(|c| {
            let t = js_trim(c);
            let inner = t
                .strip_prefix(':')
                .unwrap_or(t)
                .strip_suffix(':')
                .unwrap_or_else(|| t.strip_prefix(':').unwrap_or(t));
            !inner.is_empty() && inner.bytes().all(|b| b == b'-')
        })
}

fn starts_table(lines: &[&str], index: usize) -> bool {
    lines.get(index).is_some_and(|l| l.contains('|'))
        && lines.get(index + 1).is_some_and(|l| is_table_separator(l))
}

fn leading_ws_len(line: &str) -> usize {
    line.len() - js_trim_start(line).len()
}

fn leading_ws_chars(line: &str) -> usize {
    line.chars().take_while(|&c| is_js_whitespace(c)).count()
}

fn parse_list_line(line: &str) -> Option<(usize, bool, usize, &str)> {
    let ws_bytes = leading_ws_len(line);
    let indent = leading_ws_chars(line);
    let rest = &line[ws_bytes..];
    if rest.starts_with('-') || rest.starts_with('*') {
        let after = &rest[1..];
        let trimmed = js_trim_start(after);
        if trimmed.len() < after.len() && !trimmed.is_empty() {
            return Some((indent, false, 1, trimmed));
        }
        return None;
    }
    let digits_len = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits_len > 0 && rest.as_bytes().get(digits_len) == Some(&b'.') {
        let after = &rest[digits_len + 1..];
        let trimmed = js_trim_start(after);
        if trimmed.len() < after.len() && !trimmed.is_empty() {
            let num = rest[..digits_len].parse::<usize>().unwrap_or(1);
            return Some((indent, true, num, trimmed));
        }
    }
    None
}

fn closes_fence(line: &str, length: usize, indented: bool) -> bool {
    let ws = leading_ws_chars(line);
    if !indented && ws > 3 {
        return false;
    }
    let trimmed = js_trim(line);
    trimmed.len() >= length && trimmed.bytes().all(|b| b == b'`')
}

fn is_hr_line(line: &str) -> bool {
    let mut count = 0usize;
    for ch in line.chars() {
        if is_js_whitespace(ch) {
            continue;
        }
        if matches!(ch, '-' | '*' | '_') {
            count += 1;
        } else {
            return false;
        }
    }
    count >= 3
}

fn is_heading_line(line: &str) -> Option<(usize, &str)> {
    let hashes = line.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let after = &line[hashes..];
    let trimmed = js_trim_start(after);
    if trimmed.len() < after.len() && !trimmed.is_empty() {
        Some((hashes, trimmed))
    } else {
        None
    }
}

fn starts_block(lines: &[&str], index: usize) -> bool {
    let line = lines.get(index).copied().unwrap_or("");
    let trimmed = js_trim_start(line);
    let ws = leading_ws_chars(line);
    trimmed.starts_with(r"\[")
        || trimmed.starts_with("$$")
        || (ws <= 3 && trimmed.starts_with("```"))
        || is_heading_line(line).is_some()
        || trimmed.starts_with('>')
        || is_hr_line(line)
        || parse_list_line(line).is_some()
        || starts_table(lines, index)
}

fn parse_table_block(lines: &[&str], start: usize, within: usize) -> (MarkdownBlock, usize) {
    let mut index = start + 2;
    while index < lines.len() {
        let line = lines[index];
        if !line.contains('|') || is_js_blank(line) {
            break;
        }
        if within > 0 && (leading_ws_chars(line) < within || parse_list_line(line).is_some()) {
            break;
        }
        index += 1;
    }
    (MarkdownBlock::Table, index)
}

fn make_list_item(text: &str) -> ListItem {
    let bytes = text.as_bytes();
    if bytes.len() >= 3
        && bytes[0] == b'['
        && matches!(bytes[1], b' ' | b'x' | b'X')
        && bytes[2] == b']'
    {
        let after = &text[3..];
        if after.is_empty() {
            return ListItem {
                content: Vec::new(),
                checked: Some(bytes[1] != b' '),
                blocks: Vec::new(),
                number: None,
            };
        }
        let trimmed = js_trim_start(after);
        if trimmed.len() < after.len() {
            return ListItem {
                content: parse_inline(trimmed, true, 0),
                checked: Some(bytes[1] != b' '),
                blocks: Vec::new(),
                number: None,
            };
        }
    }
    ListItem {
        content: parse_inline(text, true, 0),
        checked: None,
        blocks: Vec::new(),
        number: None,
    }
}

fn parse_list_block(lines: &[&str], start: usize) -> (MarkdownBlock, usize) {
    let Some((base_indent, ordered, first_number, _)) = parse_list_line(lines[start]) else {
        return (
            MarkdownBlock::List {
                ordered: false,
                start: None,
                items: Vec::new(),
            },
            start + 1,
        );
    };
    let list_start = if ordered && first_number != 1 {
        Some(first_number)
    } else {
        None
    };
    let mut items: Vec<ListItem> = Vec::new();
    let mut numbers: Vec<usize> = Vec::new();
    let mut index = start;

    while index < lines.len() {
        if !items.is_empty() && parse_list_line(lines[index]).is_none() {
            let mut ahead = index;
            while ahead < lines.len() && is_js_blank(lines[ahead]) {
                ahead += 1;
            }
            let line = lines.get(ahead).copied().unwrap_or("");
            let indent = leading_ws_chars(line);
            let sibling = parse_list_line(line);
            if let Some((sib_indent, sib_ord, _, _)) = sibling {
                if sib_indent == base_indent && sib_ord == ordered {
                    index = ahead;
                    continue;
                }
                if sib_indent >= base_indent + 2 {
                    index = ahead;
                    continue;
                }
            }
            if ahead < lines.len()
                && sibling.is_none()
                && indent >= base_indent + 2
                && starts_table(lines, ahead)
            {
                let (tbl, next) = parse_table_block(lines, ahead, base_indent + 2);
                if let Some(last) = items.last_mut() {
                    last.blocks.push(tbl);
                }
                index = next;
                continue;
            }
            if ahead < lines.len() && sibling.is_none() && indent >= base_indent + 2 && indent > 3 {
                let ws_bytes = leading_ws_len(line);
                let pad = &line[..ws_bytes];
                let rest = &line[ws_bytes..];
                let ticks = rest.bytes().take_while(|&b| b == b'`').count();
                if ticks >= 3 && !rest[ticks..].contains('`') {
                    let language = js_trim(&rest[ticks..]).to_string();
                    let mut body = Vec::new();
                    let mut at = ahead + 1;
                    while at < lines.len() && !closes_fence(lines[at], ticks, true) {
                        let bl = lines[at];
                        body.push(if let Some(s) = bl.strip_prefix(pad) {
                            s.to_string()
                        } else {
                            js_trim_start(bl).to_string()
                        });
                        at += 1;
                    }
                    if at < lines.len() {
                        at += 1;
                    }
                    if let Some(last) = items.last_mut() {
                        last.blocks.push(MarkdownBlock::Code {
                            language,
                            value: body.join("\n"),
                        });
                    }
                    index = at;
                    continue;
                }
            }
            if ahead < lines.len()
                && sibling.is_none()
                && indent >= base_indent + 2
                && !js_trim_start(line).starts_with("```")
            {
                if let Some(last_item) = items.last_mut() {
                    if last_item.blocks.is_empty() {
                        last_item.content.push(InlineNode::Text(" ".to_string()));
                        last_item
                            .content
                            .extend(parse_inline(js_trim(line), true, 0));
                    } else {
                        if starts_block(lines, ahead) {
                            break;
                        }
                        if ahead == index
                            && let Some(MarkdownBlock::Paragraph { lines: plines }) =
                                last_item.blocks.last_mut()
                        {
                            plines.push(parse_inline(js_trim(line), true, 0));
                        } else {
                            last_item.blocks.push(MarkdownBlock::Paragraph {
                                lines: vec![parse_inline(js_trim(line), true, 0)],
                            });
                        }
                    }
                }
                index = ahead + 1;
                continue;
            }
            break;
        }

        let Some((indent, item_ord, num, text)) = parse_list_line(lines[index]) else {
            break;
        };
        if indent < base_indent {
            break;
        }
        if indent >= base_indent + 2 {
            let Some(parent) = items.last_mut() else {
                break;
            };
            let (nested, next) = parse_list_block(lines, index);
            parent.blocks.push(nested);
            index = next;
            continue;
        }
        if indent != base_indent || item_ord != ordered {
            break;
        }
        items.push(make_list_item(text));
        if ordered {
            numbers.push(num);
        }
        index += 1;
    }

    if ordered {
        let counts = numbers
            .iter()
            .enumerate()
            .all(|(at, &written)| written == first_number + at);
        let lazy = numbers.len() > 1 && numbers[1] == first_number;
        let drawable = numbers.iter().all(|&written| written <= LIST_NUMBER_LIMIT);
        if !counts && !lazy && drawable {
            for (item, &num) in items.iter_mut().zip(&numbers) {
                item.number = Some(num);
            }
        }
    }

    (
        MarkdownBlock::List {
            ordered,
            start: list_start,
            items,
        },
        index,
    )
}

fn whole_formula(line: &str) -> bool {
    let trimmed = js_trim_start(line);
    let (close, after) = if let Some(a) = trimmed.strip_prefix("$$") {
        ("$$", a)
    } else if let Some(a) = trimmed.strip_prefix(r"\[") {
        (r"\]", a)
    } else {
        return false;
    };
    after
        .find(close)
        .is_some_and(|at| is_js_blank(&after[at + 2..]))
}

pub fn parse_markdown(source: &str, depth: usize) -> Vec<MarkdownBlock> {
    let normalized = source.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    let mut blocks: Vec<MarkdownBlock> = Vec::new();
    let mut index = 0usize;
    let mut unclosed_bracket = 0usize;
    let mut unclosed_dollar = 0usize;

    while index < lines.len() {
        let line = lines[index];
        if is_js_blank(line) {
            index += 1;
            continue;
        }

        // Top-level code fence: ^( {0,3})(`{3,})\s*([^`]*)
        let spaces = line.bytes().take_while(|&b| b == b' ').count();
        if spaces <= 3 {
            let after_sp = &line[spaces..];
            let ticks = after_sp.bytes().take_while(|&b| b == b'`').count();
            if ticks >= 3 && !after_sp[ticks..].contains('`') {
                let indent = &line[..spaces];
                let language = js_trim(&after_sp[ticks..]).to_string();
                let mut body = Vec::new();
                index += 1;
                while index < lines.len() && !closes_fence(lines[index], ticks, false) {
                    let bl = lines[index];
                    body.push(if let Some(s) = bl.strip_prefix(indent) {
                        s.to_string()
                    } else {
                        js_trim_start(bl).to_string()
                    });
                    index += 1;
                }
                if index < lines.len() {
                    index += 1;
                }
                blocks.push(MarkdownBlock::Code {
                    language,
                    value: body.join("\n"),
                });
                continue;
            }
        }

        // Display math: \[ or $$
        let trimmed = js_trim_start(line);
        let math_open = if let Some(rest) = trimmed.strip_prefix("$$") {
            Some(("$$", "$$", rest, true))
        } else {
            trimmed
                .strip_prefix(r"\[")
                .map(|rest| (r"\[", r"\]", rest, false))
        };
        if let Some((_, close, first_part, is_dollar)) = math_open {
            let unclosed_at = if is_dollar {
                unclosed_dollar
            } else {
                unclosed_bracket
            };
            if index >= unclosed_at {
                let mut body = Vec::new();
                let mut next = index;
                let mut part = first_part;
                let mut complete = false;
                loop {
                    if let Some(at) = part.find(close) {
                        if next == index && !is_js_blank(&part[at + 2..]) {
                            break;
                        }
                        if is_js_blank(&part[at + 2..]) {
                            body.push(&part[..at]);
                            blocks.push(MarkdownBlock::Math(body.join("\n")));
                            index = next + 1;
                            complete = true;
                            break;
                        }
                    }
                    body.push(part);
                    next += 1;
                    if next >= lines.len() {
                        break;
                    }
                    let nl = lines[next];
                    let nl_trim = js_trim_start(nl);
                    let nl_ws = leading_ws_chars(nl);
                    if is_js_blank(nl)
                        || (nl_ws <= 3 && nl_trim.starts_with("```"))
                        || whole_formula(nl)
                        || (is_dollar && nl_trim.starts_with(r"\["))
                        || (!is_dollar && nl_trim.starts_with("$$"))
                    {
                        break;
                    }
                    part = nl;
                }
                if complete {
                    continue;
                }
                if is_dollar {
                    unclosed_dollar = next;
                } else {
                    unclosed_bracket = next;
                }
            }
        }

        // Heading
        if let Some((level, content)) = is_heading_line(line) {
            blocks.push(MarkdownBlock::Heading {
                level,
                content: parse_inline(content, true, 0),
            });
            index += 1;
            continue;
        }

        // HR
        if is_hr_line(line) {
            blocks.push(MarkdownBlock::Hr);
            index += 1;
            continue;
        }

        // Blockquote
        if trimmed.starts_with('>') {
            let mut quoted = Vec::new();
            while index < lines.len() && js_trim_start(lines[index]).starts_with('>') {
                let t = js_trim_start(lines[index]);
                let after = &t[1..];
                let stripped = match after.chars().next() {
                    Some(c) if is_js_whitespace(c) => &after[c.len_utf8()..],
                    _ => after,
                };
                quoted.push(stripped);
                index += 1;
            }
            let inner_blocks = if depth < MAX_QUOTE_DEPTH {
                parse_markdown(&quoted.join("\n"), depth + 1)
            } else {
                vec![MarkdownBlock::Paragraph {
                    lines: quoted.iter().map(|ql| parse_inline(ql, true, 0)).collect(),
                }]
            };
            blocks.push(MarkdownBlock::Blockquote {
                blocks: inner_blocks,
            });
            continue;
        }

        // List
        if parse_list_line(line).is_some() {
            let (list_block, next) = parse_list_block(&lines, index);
            blocks.push(list_block);
            index = next;
            continue;
        }

        // Table
        if starts_table(&lines, index) {
            let (table_block, next) = parse_table_block(&lines, index, 0);
            blocks.push(table_block);
            index = next;
            continue;
        }

        // Paragraph
        let mut para_lines = Vec::new();
        while index < lines.len()
            && !is_js_blank(lines[index])
            && (para_lines.is_empty() || !starts_block(&lines, index))
        {
            para_lines.push(parse_inline(lines[index], true, 0));
            index += 1;
        }
        blocks.push(MarkdownBlock::Paragraph { lines: para_lines });
    }

    blocks
}

// ===========================================================================
// Part 2: CommonMark + GFM strikethrough renderer (matching Bun.markdown.render
//         in work/ovis/server/omp-ask.ts `ompDrawn`)
// ===========================================================================

fn html_entity_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"(?i)&(?:#\d+|#x[0-9a-f]+|[a-z][a-z0-9]*);")
}

/// Detect `/(?<!~)~(?!~)[^~\n]*(?<!~)~(?!~)/`.
fn has_single_tilde_pair(s: &str) -> bool {
    for line in s.split('\n') {
        let bytes = line.as_bytes();
        let mut single_positions = 0usize;
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'~' {
                let start = i;
                while i < bytes.len() && bytes[i] == b'~' {
                    i += 1;
                }
                if i - start == 1 {
                    single_positions += 1;
                    if single_positions >= 2 {
                        return true;
                    }
                }
            } else {
                i += 1;
            }
        }
    }
    false
}

fn is_ascii_punct(ch: char) -> bool {
    ch.is_ascii_punctuation()
}

fn is_cm_whitespace(ch: char) -> bool {
    ch.is_whitespace()
}

fn is_cm_punct(ch: char) -> bool {
    ch.is_ascii_punctuation() || (!ch.is_ascii() && !ch.is_alphanumeric() && !ch.is_whitespace())
}

fn is_raw_html_tag_at(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    if bytes.len() < 3 || bytes[0] != b'<' {
        return None;
    }
    if let Some(after) = s.strip_prefix("<!--") {
        return after.find("-->").map(|p| 4 + p + 3);
    }
    if bytes[1] == b'/' {
        if bytes.len() < 4 || !bytes[2].is_ascii_alphabetic() {
            return None;
        }
        let mut i = 3;
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-') {
            i += 1;
        }
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\n' | b'\r') {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'>' {
            return Some(i + 1);
        }
        return None;
    }
    if bytes[1].is_ascii_alphabetic() {
        let mut i = 2;
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-') {
            i += 1;
        }
        // Check not autolink scheme (`http://`, `mailto:`, etc.)
        if i < bytes.len() && bytes[i] == b':' {
            return None;
        }
        // Scan attributes until `>`
        let mut quote: Option<u8> = None;
        while i < bytes.len() {
            let b = bytes[i];
            if let Some(q) = quote {
                if b == q {
                    quote = None;
                }
            } else if b == b'"' || b == b'\'' {
                quote = Some(b);
            } else if b == b'<' {
                return None;
            } else if b == b'>' {
                return Some(i + 1);
            }
            i += 1;
        }
    }
    None
}

fn try_cm_autolink(s: &str) -> Option<(String, usize)> {
    let bytes = s.as_bytes();
    if bytes.first() != Some(&b'<') {
        return None;
    }
    let close = s[1..].find('>')?;
    let inner = &s[1..1 + close];
    if inner.is_empty() || inner.chars().any(|c| c.is_whitespace() || c == '<') {
        return None;
    }
    // URI autolink: scheme `:[...]`
    if let Some(colon) = inner.find(':') {
        let scheme = &inner[..colon];
        if (2..=32).contains(&scheme.len())
            && scheme.as_bytes()[0].is_ascii_alphabetic()
            && scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-'))
        {
            return Some((inner.to_string(), close + 2));
        }
    }
    // Email autolink
    if let Some(at) = inner.find('@')
        && at > 0
        && at + 1 < inner.len()
        && inner[at + 1..].contains('.')
    {
        return Some((format!("mailto:{inner}"), close + 2));
    }
    None
}

fn parse_cm_link_dest(s: &str) -> Option<(String, usize)> {
    let trimmed = s.trim_start_matches([' ', '\t', '\n']);
    let lead = s.len() - trimmed.len();
    let (dest, after_dest_rel) = if let Some(rest) = trimmed.strip_prefix('<') {
        let mut out = String::new();
        let mut chars = rest.char_indices();
        let mut end = None;
        while let Some((idx, ch)) = chars.next() {
            if ch == '\n' || ch == '<' {
                return None;
            }
            if ch == '\\' {
                if let Some((_, next)) = chars.next() {
                    if is_ascii_punct(next) {
                        out.push(next);
                    } else {
                        out.push('\\');
                        out.push(next);
                    }
                    continue;
                }
                return None;
            }
            if ch == '>' {
                end = Some(idx + 1);
                break;
            }
            out.push(ch);
        }
        (out, 1 + end?)
    } else {
        let mut out = String::new();
        let mut parens = 0usize;
        let mut i = 0usize;
        let mut chars = trimmed.char_indices().peekable();
        while let Some((idx, ch)) = chars.next() {
            if ch.is_whitespace() || ch.is_control() {
                i = idx;
                break;
            }
            if ch == '\\' {
                if let Some((_, next)) = chars.next() {
                    if is_ascii_punct(next) {
                        out.push(next);
                    } else {
                        out.push('\\');
                        out.push(next);
                    }
                    i = chars.peek().map_or(trimmed.len(), |&(ni, _)| ni);
                    continue;
                }
            } else if ch == '(' {
                parens += 1;
                out.push(ch);
            } else if ch == ')' {
                if parens == 0 {
                    i = idx;
                    break;
                }
                parens -= 1;
                out.push(ch);
            } else {
                out.push(ch);
            }
            i = chars.peek().map_or(trimmed.len(), |&(ni, _)| ni);
        }
        if parens != 0 {
            return None;
        }
        (out, i)
    };

    let rest = &trimmed[after_dest_rel..];
    let rest_trim = rest.trim_start_matches([' ', '\t', '\n']);
    if let Some(after_paren) = rest_trim.strip_prefix(')') {
        let consumed = s.len() - after_paren.len();
        return Some((dest, consumed));
    }
    // Optional title
    let had_ws = rest_trim.len() < rest.len();
    if !had_ws {
        return None;
    }
    let quote = rest_trim.chars().next()?;
    let close_q = match quote {
        '"' => '"',
        '\'' => '\'',
        '(' => ')',
        _ => return None,
    };
    let mut chars = rest_trim[1..].char_indices();
    let mut title_end = None;
    while let Some((idx, ch)) = chars.next() {
        if ch == '\\' {
            chars.next();
            continue;
        }
        if ch == close_q {
            title_end = Some(idx + 1);
            break;
        }
    }
    let te = title_end?;
    let after_title = rest_trim[1 + te..].trim_start_matches([' ', '\t', '\n']);
    let after_paren = after_title.strip_prefix(')')?;
    let consumed = s.len() - after_paren.len();
    let _ = lead;
    Some((dest, consumed))
}

#[derive(Clone)]
enum CmToken {
    Text(String),
    Delim {
        ch: char,
        len: usize,
        orig_len: usize,
        can_open: bool,
        can_close: bool,
    },
}

fn render_cm_inline(input: &str, question: bool) -> Option<String> {
    let mut tokens: Vec<CmToken> = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        let rest = &input[i..];
        let ch = rest.chars().next()?;

        // Backslash escape
        if ch == '\\' {
            if let Some(next_ch) = rest[1..].chars().next() {
                if is_ascii_punct(next_ch) {
                    tokens.push(CmToken::Text(next_ch.to_string()));
                    i += 1 + next_ch.len_utf8();
                    continue;
                }
                if next_ch == '\n' {
                    tokens.push(CmToken::Text("\n".to_string()));
                    i += 2;
                    continue;
                }
            }
            tokens.push(CmToken::Text("\\".to_string()));
            i += 1;
            continue;
        }

        // Code span (1 or more backticks)
        if ch == '`' {
            let ticks = rest.bytes().take_while(|&b| b == b'`').count();
            let search = &rest[ticks..];
            let mut found = None;
            let mut j = 0;
            let sb = search.as_bytes();
            while j < sb.len() {
                if sb[j] == b'`' {
                    let run_start = j;
                    while j < sb.len() && sb[j] == b'`' {
                        j += 1;
                    }
                    if j - run_start == ticks {
                        found = Some((run_start, j));
                        break;
                    }
                } else {
                    j += 1;
                }
            }
            if let Some((content_end, run_end)) = found {
                let mut code = search[..content_end].replace('\n', " ");
                if code.len() >= 2
                    && code.starts_with(' ')
                    && code.ends_with(' ')
                    && code.bytes().any(|b| b != b' ')
                {
                    code = code[1..code.len() - 1].to_string();
                }
                tokens.push(CmToken::Text(code));
                i += ticks + run_end;
                continue;
            }
            tokens.push(CmToken::Text("`".repeat(ticks)));
            i += ticks;
            continue;
        }

        // Autolink or inline HTML
        if ch == '<' {
            if let Some((href, consumed)) = try_cm_autolink(rest) {
                let shown = href.strip_prefix("mailto:").unwrap_or(&href);
                tokens.push(CmToken::Text(shown.to_string()));
                i += consumed;
                continue;
            }
            if is_raw_html_tag_at(rest).is_some() {
                return None;
            }
            tokens.push(CmToken::Text("<".to_string()));
            i += 1;
            continue;
        }

        // Image ![alt](dest) or Link [text](dest)
        if ch == '!' && rest.starts_with("![") {
            if let Some((alt_raw, after_bracket)) = find_matching_bracket(&rest[2..])
                && after_bracket.starts_with('(')
                && let Some((_src, dest_consumed)) = parse_cm_link_dest(&after_bracket[1..])
            {
                let rendered_alt = render_cm_inline(alt_raw, question)?;
                tokens.push(CmToken::Text(rendered_alt));
                let consumed = (rest.len() - after_bracket.len()) + 1 + dest_consumed;
                i += consumed;
                continue;
            }
            tokens.push(CmToken::Text("!".to_string()));
            i += 1;
            continue;
        }

        if ch == '[' {
            if let Some((label_raw, after_bracket)) = find_matching_bracket(&rest[1..])
                && after_bracket.starts_with('(')
                && let Some((href, dest_consumed)) = parse_cm_link_dest(&after_bracket[1..])
            {
                let children = render_cm_inline(label_raw, question)?;
                let mailto_stripped = href.strip_prefix("mailto:").unwrap_or(&href);
                let out = if question
                    && !href.is_empty()
                    && children != href
                    && children != mailto_stripped
                {
                    format!("{children} ({href})")
                } else {
                    children
                };
                tokens.push(CmToken::Text(out));
                let consumed = (rest.len() - after_bracket.len()) + 1 + dest_consumed;
                i += consumed;
                continue;
            }
            tokens.push(CmToken::Text("[".to_string()));
            i += 1;
            continue;
        }

        // Delimiter runs: *, _, ~
        if matches!(ch, '*' | '_' | '~') {
            let run_len = rest.bytes().take_while(|&b| b == ch as u8).count();
            let before = input[..i].chars().next_back();
            let after = rest[run_len..].chars().next();

            let before_ws = before.is_none_or(is_cm_whitespace);
            let after_ws = after.is_none_or(is_cm_whitespace);
            let before_punct = before.is_some_and(is_cm_punct);
            let after_punct = after.is_some_and(is_cm_punct);

            let left_flanking = !after_ws && (!after_punct || before_ws || before_punct);
            let right_flanking = !before_ws && (!before_punct || after_ws || after_punct);

            let (can_open, can_close) = match ch {
                '*' => (left_flanking, right_flanking),
                '_' => (
                    left_flanking && (!right_flanking || before_punct),
                    right_flanking && (!left_flanking || after_punct),
                ),
                '~' => (
                    run_len == 2 && left_flanking,
                    run_len == 2 && right_flanking,
                ),
                _ => (false, false),
            };

            tokens.push(CmToken::Delim {
                ch,
                len: run_len,
                orig_len: run_len,
                can_open,
                can_close,
            });
            i += run_len;
            continue;
        }

        // Plain text
        let start = i;
        i += ch.len_utf8();
        while i < bytes.len() {
            let next = input[i..].chars().next();
            if next.is_some_and(|c| matches!(c, '\\' | '`' | '<' | '!' | '[' | '*' | '_' | '~')) {
                break;
            }
            if let Some(c) = next {
                i += c.len_utf8();
            } else {
                break;
            }
        }
        tokens.push(CmToken::Text(input[start..i].to_string()));
    }

    // Resolve CommonMark emphasis/strong/strikethrough delimiters (since all callbacks return `children`,
    // matching an opener and closer simply consumes those delimiter characters!).
    let mut closer_idx = 0usize;
    while closer_idx < tokens.len() {
        let (c_ch, c_len, c_orig, c_open, c_close) = match tokens[closer_idx] {
            CmToken::Delim {
                ch,
                len,
                orig_len,
                can_open,
                can_close,
            } if len > 0 && can_close => (ch, len, orig_len, can_open, can_close),
            _ => {
                closer_idx += 1;
                continue;
            }
        };

        let mut matched_opener = None;
        for opener_idx in (0..closer_idx).rev() {
            let (o_ch, o_len, o_orig, o_open, o_close) = match tokens[opener_idx] {
                CmToken::Delim {
                    ch,
                    len,
                    orig_len,
                    can_open,
                    can_close,
                } if len > 0 && can_open && ch == c_ch => (ch, len, orig_len, can_open, can_close),
                _ => continue,
            };
            let _ = (o_ch, o_open, c_close);
            if c_ch == '~' {
                if o_len == 2 && c_len == 2 {
                    matched_opener = Some(opener_idx);
                    break;
                }
                continue;
            }
            // Rule of 3
            if (o_close || c_open)
                && (o_orig + c_orig) % 3 == 0
                && !(o_orig % 3 == 0 && c_orig % 3 == 0)
            {
                continue;
            }
            matched_opener = Some(opener_idx);
            break;
        }

        if let Some(opener_idx) = matched_opener {
            let use_delims = if c_ch == '~' {
                2
            } else {
                let o_len = match tokens[opener_idx] {
                    CmToken::Delim { len, .. } => len,
                    _ => 0,
                };
                if o_len >= 2 && c_len >= 2 { 2 } else { 1 }
            };
            if let CmToken::Delim { ref mut len, .. } = tokens[opener_idx] {
                *len -= use_delims;
            }
            if let CmToken::Delim { ref mut len, .. } = tokens[closer_idx] {
                *len -= use_delims;
            }
            // Deactivate any delimiters strictly between opener and closer
            for tok in tokens.iter_mut().take(closer_idx).skip(opener_idx + 1) {
                if let CmToken::Delim {
                    ref mut can_open,
                    ref mut can_close,
                    ..
                } = *tok
                {
                    *can_open = false;
                    *can_close = false;
                }
            }
            // Stay on closer_idx in case more delimiters remain
            continue;
        }
        closer_idx += 1;
    }

    let mut out = String::new();
    for tok in tokens {
        match tok {
            CmToken::Text(t) => out.push_str(&t),
            CmToken::Delim { ch, len, .. } => {
                for _ in 0..len {
                    out.push(ch);
                }
            }
        }
    }
    Some(out)
}

fn find_matching_bracket(s: &str) -> Option<(&str, &str)> {
    let mut depth = 1usize;
    let mut chars = s.char_indices();
    while let Some((idx, ch)) = chars.next() {
        if ch == '\\' {
            chars.next();
            continue;
        }
        if ch == '`' {
            // Skip code span inside brackets
            let rest = &s[idx..];
            let ticks = rest.bytes().take_while(|&b| b == b'`').count();
            let search = &rest[ticks..];
            let mut j = 0;
            let sb = search.as_bytes();
            while j < sb.len() {
                if sb[j] == b'`' {
                    let rs = j;
                    while j < sb.len() && sb[j] == b'`' {
                        j += 1;
                    }
                    if j - rs == ticks {
                        let advance_to = idx + ticks + j;
                        while let Some(&(next_i, _)) = chars.as_str().char_indices().next().as_ref()
                        {
                            let cur = s.len() - chars.as_str().len();
                            if cur + next_i >= advance_to {
                                break;
                            }
                            chars.next();
                        }
                        break;
                    }
                } else {
                    j += 1;
                }
            }
            continue;
        }
        if ch == '[' {
            depth += 1;
        } else if ch == ']' {
            depth -= 1;
            if depth == 0 {
                return Some((&s[..idx], &s[idx + 1..]));
            }
        }
    }
    None
}

fn is_cm_thematic_break(line: &str) -> bool {
    let spaces = line.bytes().take_while(|&b| b == b' ').count();
    if spaces > 3 {
        return false;
    }
    let rest = &line[spaces..];
    let mut marker: Option<char> = None;
    let mut count = 0usize;
    for ch in rest.chars() {
        if ch == ' ' || ch == '\t' {
            continue;
        }
        if matches!(ch, '-' | '_' | '*') {
            match marker {
                None => marker = Some(ch),
                Some(m) if m != ch => return false,
                _ => {}
            }
            count += 1;
        } else {
            return false;
        }
    }
    count >= 3
}

fn parse_cm_atx_heading(line: &str) -> Option<(usize, &str)> {
    let spaces = line.bytes().take_while(|&b| b == b' ').count();
    if spaces > 3 {
        return None;
    }
    let rest = &line[spaces..];
    let hashes = rest.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let after = &rest[hashes..];
    if !after.is_empty() && !after.starts_with(' ') && !after.starts_with('\t') {
        return None;
    }
    let mut content = after.trim_matches([' ', '\t']);
    // Strip optional closing `#`s preceded by space/tab (or whole content is `#`s)
    let without_hashes = content.trim_end_matches('#');
    if without_hashes.len() < content.len()
        && (without_hashes.is_empty()
            || without_hashes.ends_with(' ')
            || without_hashes.ends_with('\t'))
    {
        content = without_hashes.trim_end_matches([' ', '\t']);
    }
    Some((hashes, content))
}

fn parse_cm_fence_open(line: &str) -> Option<(usize, u8, usize)> {
    let spaces = line.bytes().take_while(|&b| b == b' ').count();
    if spaces > 3 {
        return None;
    }
    let rest = &line[spaces..];
    let fence_char = *rest.as_bytes().first()?;
    if fence_char != b'`' && fence_char != b'~' {
        return None;
    }
    let count = rest.bytes().take_while(|&b| b == fence_char).count();
    if count < 3 {
        return None;
    }
    if fence_char == b'`' && rest[count..].contains('`') {
        return None;
    }
    Some((spaces, fence_char, count))
}

fn is_cm_fence_close(line: &str, fence_char: u8, min_len: usize) -> bool {
    let spaces = line.bytes().take_while(|&b| b == b' ').count();
    if spaces > 3 {
        return false;
    }
    let trimmed = line[spaces..].trim_end_matches([' ', '\t']);
    trimmed.len() >= min_len && trimmed.bytes().all(|b| b == fence_char)
}

fn parse_cm_list_marker(line: &str) -> Option<(usize, bool, usize, usize, &str)> {
    let spaces = line.bytes().take_while(|&b| b == b' ').count();
    if spaces > 3 {
        return None;
    }
    let rest = &line[spaces..];
    let first = *rest.as_bytes().first()?;
    if matches!(first, b'-' | b'*' | b'+') {
        let after = &rest[1..];
        if after.is_empty() {
            return Some((spaces, false, 1, spaces + 2, ""));
        }
        if after.starts_with(' ') || after.starts_with('\t') {
            let content = after.trim_start_matches([' ', '\t']);
            let content_indent = spaces + 1 + (after.len() - content.len()).min(4);
            return Some((spaces, false, 1, content_indent, content));
        }
        return None;
    }
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if (1..=9).contains(&digits)
        && let Some(&delim) = rest.as_bytes().get(digits)
        && (delim == b'.' || delim == b')')
    {
        let after = &rest[digits + 1..];
        let num = rest[..digits].parse::<usize>().ok()?;
        if after.is_empty() {
            return Some((spaces, true, num, spaces + digits + 2, ""));
        }
        if after.starts_with(' ') || after.starts_with('\t') {
            let content = after.trim_start_matches([' ', '\t']);
            let content_indent = spaces + digits + 1 + (after.len() - content.len()).min(4);
            return Some((spaces, true, num, content_indent, content));
        }
    }
    None
}

fn is_cm_html_block_start(line: &str) -> bool {
    let spaces = line.bytes().take_while(|&b| b == b' ').count();
    if spaces > 3 {
        return false;
    }
    let rest = &line[spaces..];
    if !rest.starts_with('<') {
        return false;
    }
    if rest.starts_with("<!--") || rest.starts_with("<?") || rest.starts_with("<!") {
        return true;
    }
    is_raw_html_tag_at(rest).is_some()
}

fn is_task_item_prefix(text: &str) -> bool {
    let b = text.as_bytes();
    b.len() >= 4
        && b[0] == b'['
        && matches!(b[1], b' ' | b'x' | b'X')
        && b[2] == b']'
        && (b[3] == b' ' || b[3] == b'\t')
}

fn render_cm_blocks(lines: &[&str], question: bool) -> Option<String> {
    let mut out = String::new();
    let mut i = 0usize;

    while i < lines.len() {
        let line = lines[i];
        if line.trim_matches([' ', '\t']).is_empty() {
            i += 1;
            continue;
        }

        // Indented code block (4+ spaces)
        if line.starts_with("    ") || line.starts_with('\t') {
            if !question {
                return None;
            }
            let mut code_lines = Vec::new();
            while i < lines.len() {
                let l = lines[i];
                if let Some(s) = l.strip_prefix("    ") {
                    code_lines.push(s);
                    i += 1;
                } else if let Some(s) = l.strip_prefix('\t') {
                    code_lines.push(s);
                    i += 1;
                } else if l.trim_matches([' ', '\t']).is_empty() {
                    code_lines.push("");
                    i += 1;
                } else {
                    break;
                }
            }
            while code_lines.last() == Some(&"") {
                code_lines.pop();
            }
            out.push_str(&code_lines.join("\n"));
            out.push('\n');
            continue;
        }

        // Blockquote
        let spaces = line.bytes().take_while(|&b| b == b' ').count();
        if spaces <= 3 && line[spaces..].starts_with('>') {
            return None;
        }

        // Thematic break
        if is_cm_thematic_break(line) {
            return None;
        }

        // ATX heading
        if let Some((level, content)) = parse_cm_atx_heading(line) {
            if !question {
                return None;
            }
            let rendered = render_cm_inline(content, question)?;
            if level > 2 {
                out.push_str(&"#".repeat(level));
                out.push(' ');
            }
            out.push_str(&rendered);
            out.push('\n');
            i += 1;
            continue;
        }

        // Fenced code block
        if let Some((indent, fence_char, fence_len)) = parse_cm_fence_open(line) {
            if !question {
                return None;
            }
            i += 1;
            let mut code_lines = Vec::new();
            while i < lines.len() && !is_cm_fence_close(lines[i], fence_char, fence_len) {
                let bl = lines[i];
                let strip = bl.bytes().take_while(|&b| b == b' ').count().min(indent);
                code_lines.push(&bl[strip..]);
                i += 1;
            }
            if i < lines.len() {
                i += 1;
            }
            out.push_str(&code_lines.join("\n"));
            if !code_lines.is_empty() {
                out.push('\n');
            }
            continue;
        }

        // HTML block
        if is_cm_html_block_start(line) {
            return None;
        }

        // GFM Table
        if starts_table(lines, i) {
            return None;
        }

        // List
        if let Some((_, ordered, start_num, _, _)) = parse_cm_list_marker(line) {
            if !question {
                return None;
            }
            let mut item_idx = 0usize;
            while i < lines.len() {
                let Some((_, item_ord, _, content_indent, first_content)) =
                    parse_cm_list_marker(lines[i])
                else {
                    break;
                };
                if item_ord != ordered {
                    break;
                }
                if is_task_item_prefix(first_content) {
                    return None;
                }
                let mut item_lines: Vec<&str> = vec![first_content];
                i += 1;
                while i < lines.len() {
                    let nl = lines[i];
                    if nl.trim_matches([' ', '\t']).is_empty() {
                        // Look ahead to see if continuation is indented
                        let mut ahead = i + 1;
                        while ahead < lines.len()
                            && lines[ahead].trim_matches([' ', '\t']).is_empty()
                        {
                            ahead += 1;
                        }
                        if ahead < lines.len()
                            && lines[ahead].bytes().take_while(|&b| b == b' ').count()
                                >= content_indent
                        {
                            item_lines.push("");
                            i += 1;
                            continue;
                        }
                        if ahead < lines.len()
                            && parse_cm_list_marker(lines[ahead])
                                .is_some_and(|(_, o, _, _, _)| o == ordered)
                        {
                            i = ahead;
                        }
                        break;
                    }
                    let nl_spaces = nl.bytes().take_while(|&b| b == b' ').count();
                    if nl_spaces >= content_indent {
                        item_lines.push(&nl[content_indent.min(nl.len())..]);
                        i += 1;
                        continue;
                    }
                    if parse_cm_list_marker(nl).is_some()
                        || is_cm_thematic_break(nl)
                        || parse_cm_atx_heading(nl).is_some()
                        || parse_cm_fence_open(nl).is_some()
                        || (nl_spaces <= 3 && nl[nl_spaces..].starts_with('>'))
                    {
                        break;
                    }
                    // Lazy continuation line
                    item_lines.push(nl.trim_start_matches([' ', '\t']));
                    i += 1;
                }
                let item_rendered = render_cm_blocks(&item_lines, question)?;
                let item_body = item_rendered.trim_end_matches('\n');
                if ordered {
                    out.push_str(&format!("{}. {item_body}\n", start_num + item_idx));
                } else {
                    out.push_str(&format!("- {item_body}\n"));
                }
                item_idx += 1;
            }
            continue;
        }

        // Paragraph (with optional Setext underline)
        let mut para = Vec::new();
        while i < lines.len() {
            let l = lines[i];
            if l.trim_matches([' ', '\t']).is_empty() {
                break;
            }
            if !para.is_empty() {
                let l_sp = l.bytes().take_while(|&b| b == b' ').count();
                let l_rest = l[l_sp.min(3)..].trim_end_matches([' ', '\t']);
                if l_sp <= 3
                    && !l_rest.is_empty()
                    && (l_rest.bytes().all(|b| b == b'=') || l_rest.bytes().all(|b| b == b'-'))
                {
                    if !question {
                        return None;
                    }
                    let text = para.join("\n");
                    let rendered = render_cm_inline(js_trim_end(&text), question)?;
                    out.push_str(&rendered);
                    out.push('\n');
                    para.clear();
                    i += 1;
                    break;
                }
                if is_cm_thematic_break(l)
                    || parse_cm_atx_heading(l).is_some()
                    || parse_cm_fence_open(l).is_some()
                    || (l_sp <= 3 && l[l_sp..].starts_with('>'))
                    || parse_cm_list_marker(l).is_some()
                    || starts_table(lines, i)
                {
                    break;
                }
            }
            para.push(l.trim_start_matches([' ', '\t']));
            i += 1;
        }
        if !para.is_empty() {
            let text = para.join("\n");
            let rendered = render_cm_inline(js_trim_end(&text), question)?;
            out.push_str(&rendered);
            out.push('\n');
        }
    }

    Some(out)
}

#[must_use]
pub fn omp_drawn(markdown: &str, question: bool) -> Option<String> {
    if html_entity_re()?.is_match(markdown) || has_single_tilde_pair(markdown) {
        return None;
    }
    let normalized = markdown.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    render_cm_blocks(&lines, question)
}
