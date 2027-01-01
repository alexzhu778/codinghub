//! Focused Markdown block/inline parser and `shown_text` renderer matching `ovis/shared/markdown.ts`
//! for Codex completed-answer matching (`completed_answer_matches` / `footed_answer_matches`).

use std::collections::HashSet;
use std::sync::OnceLock;

use js_blank::{is_js_blank, is_js_whitespace, js_trim, js_trim_start};
use regex::Regex;

const MAX_INLINE_DEPTH: usize = 16;

/// Inline Markdown node mirroring `InlineNode` in `ovis/shared/markdown.ts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InlineNode {
    Text(String),
    Code(String),
    Math {
        value: String,
        dollar: bool,
    },
    Strong(Vec<InlineNode>),
    Em(Vec<InlineNode>),
    Del(Vec<InlineNode>),
    Link {
        href: String,
        title: Option<String>,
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

/// A single item inside a Markdown list block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListItem {
    pub content: Vec<InlineNode>,
    pub checked: Option<bool>,
    pub blocks: Vec<MarkdownBlock>,
}

/// Block-level Markdown node mirroring `MarkdownBlock` in `ovis/shared/markdown.ts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkdownBlock {
    Paragraph {
        lines: Vec<Vec<InlineNode>>,
    },
    Table {
        header: Vec<Vec<InlineNode>>,
        rows: Vec<Vec<Vec<InlineNode>>>,
    },
    List {
        ordered: bool,
        start: Option<u64>,
        items: Vec<ListItem>,
    },
    Heading,
    Blockquote,
    Code,
    Math,
    Hr,
}

/// Renders inline Markdown nodes to plain text, matching `shownText` in `ovis/shared/markdown.ts`.
#[must_use]
pub fn shown_text(nodes: &[InlineNode], addresses: bool) -> Option<String> {
    let mut out = String::new();
    for node in nodes {
        match node {
            InlineNode::Text(v) | InlineNode::Code(v) => out.push_str(v),
            InlineNode::Strong(children) | InlineNode::Em(children) | InlineNode::Del(children) => {
                out.push_str(&shown_text(children, addresses)?);
            }
            InlineNode::Link { href, children, .. } => {
                let words = shown_text(children, false)?;
                let stripped = href.strip_prefix("mailto:").unwrap_or(href.as_str());
                if addresses && !href.is_empty() && words != *href && words != stripped {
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
                let stripped = href.strip_prefix("mailto:").unwrap_or(href);
                if addresses && !href.is_empty() && words != href && words != stripped {
                    out.push_str(&words);
                    out.push_str(" (");
                    out.push_str(href);
                    out.push(')');
                } else {
                    out.push_str(&words);
                }
            }
            InlineNode::Math { .. } | InlineNode::Image { .. } => return None,
        }
    }
    Some(out)
}

/// Codex-specific inline rendering (`codexShownText` in `ovis/server/codex.ts`).
///
/// Codex repeats a bare URL's destination even when its label is already that URL,
/// and (Codex 0.174+) can hide a Markdown document's path when its label is present.
#[must_use]
pub fn codex_shown_text(
    nodes: &[InlineNode],
    document_labels: Option<&HashSet<String>>,
) -> Option<String> {
    let mapped: Vec<InlineNode> = nodes
        .iter()
        .map(|node| transform_codex_node(node, document_labels))
        .collect();
    shown_text(&mapped, true)
}

fn transform_codex_node(
    node: &InlineNode,
    document_labels: Option<&HashSet<String>>,
) -> InlineNode {
    match node {
        InlineNode::Link { href, children, .. } => {
            if let Some(label) = shown_text(children, false)
                && label == *href
            {
                return InlineNode::Text(format!("{label} ({href})"));
            }
            node.clone()
        }
        InlineNode::File {
            path,
            written,
            children,
        } => {
            let target = written.as_deref().unwrap_or(path.as_str());
            if let Some(label) = shown_text(children, false) {
                if !is_js_blank(&label)
                    && document_labels.is_some_and(|labels| labels.contains(target))
                {
                    return InlineNode::Text(label);
                }
                if label == target {
                    return InlineNode::Text(format!("{label} ({target})"));
                }
            }
            node.clone()
        }
        InlineNode::Strong(children) => InlineNode::Strong(
            children
                .iter()
                .map(|c| transform_codex_node(c, document_labels))
                .collect(),
        ),
        InlineNode::Em(children) => InlineNode::Em(
            children
                .iter()
                .map(|c| transform_codex_node(c, document_labels))
                .collect(),
        ),
        InlineNode::Del(children) => InlineNode::Del(
            children
                .iter()
                .map(|c| transform_codex_node(c, document_labels))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn normalize_newlines(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let bytes = source.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\r' {
            out.push('\n');
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                i += 2;
            } else {
                i += 1;
            }
        } else {
            let ch = source[i..].chars().next().unwrap_or('\0');
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Parses Markdown source into block-level nodes, matching `parseMarkdown` in `ovis/shared/markdown.ts`.
#[must_use]
pub fn parse_markdown(source: &str) -> Vec<MarkdownBlock> {
    let normalized = normalize_newlines(source);
    let lines: Vec<&str> = normalized.split('\n').collect();
    let mut blocks = Vec::new();
    let mut index = 0usize;
    let mut unclosed_math_bracket = 0usize;
    let mut unclosed_math_dollar = 0usize;

    while index < lines.len() {
        let line = lines[index];
        if is_js_blank(line) {
            index += 1;
            continue;
        }

        if let Some((fence_len, _)) = parse_fence_open(line) {
            index += 1;
            while index < lines.len() && !closes_fence(lines[index], fence_len, false) {
                index += 1;
            }
            if index < lines.len() {
                index += 1;
            }
            blocks.push(MarkdownBlock::Code);
            continue;
        }

        if let Some((is_dollar, rest)) = parse_display_math_open(line) {
            let unclosed_at = if is_dollar {
                unclosed_math_dollar
            } else {
                unclosed_math_bracket
            };
            if index >= unclosed_at {
                let close = if is_dollar { "$$" } else { "\\]" };
                let mut next = index;
                let mut part = rest;
                let mut complete = false;
                loop {
                    if let Some(at) = part.find(close) {
                        let after = &part[at + 2..];
                        if next == index && !is_js_blank(after) {
                            break;
                        }
                        if is_js_blank(after) {
                            blocks.push(MarkdownBlock::Math);
                            index = next + 1;
                            complete = true;
                            break;
                        }
                    }
                    next += 1;
                    if next >= lines.len()
                        || is_js_blank(lines[next])
                        || starts_top_fence(lines[next])
                        || whole_formula(lines[next])
                        || (if is_dollar {
                            starts_bracket_math(lines[next])
                        } else {
                            starts_dollar_math(lines[next])
                        })
                    {
                        break;
                    }
                    part = lines[next];
                }
                if complete {
                    continue;
                }
                if is_dollar {
                    unclosed_math_dollar = next;
                } else {
                    unclosed_math_bracket = next;
                }
            }
        }

        if is_heading(line) {
            blocks.push(MarkdownBlock::Heading);
            index += 1;
            continue;
        }

        if is_hr(line) {
            blocks.push(MarkdownBlock::Hr);
            index += 1;
            continue;
        }

        if js_trim_start(line).starts_with('>') {
            while index < lines.len() && js_trim_start(lines[index]).starts_with('>') {
                index += 1;
            }
            blocks.push(MarkdownBlock::Blockquote);
            continue;
        }

        if parse_list_line(line).is_some() {
            let (block, next) = parse_list(&lines, index);
            blocks.push(block);
            index = next;
            continue;
        }

        if starts_table(&lines, index) {
            let (block, next) = parse_table(&lines, index, 0);
            blocks.push(block);
            index = next;
            continue;
        }

        let mut paragraph = Vec::new();
        while index < lines.len()
            && !is_js_blank(lines[index])
            && (paragraph.is_empty() || !starts_block(&lines, index))
        {
            paragraph.push(parse_inline(lines[index], true, 0));
            index += 1;
        }
        blocks.push(MarkdownBlock::Paragraph { lines: paragraph });
    }

    blocks
}

fn parse_fence_open(line: &str) -> Option<(usize, &str)> {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() && i < 3 && bytes[i] == b' ' {
        i += 1;
    }
    let start = i;
    while i < bytes.len() && bytes[i] == b'`' {
        i += 1;
    }
    let count = i - start;
    if count >= 3 {
        let rest = &line[i..];
        if !rest.contains('`') {
            return Some((count, js_trim(rest)));
        }
    }
    None
}

fn starts_top_fence(line: &str) -> bool {
    let mut chars = line.chars();
    let mut ws = 0;
    while let Some(c) = chars.clone().next() {
        if is_js_whitespace(c) && ws < 3 {
            chars.next();
            ws += 1;
        } else {
            break;
        }
    }
    chars.as_str().starts_with("```")
}

fn closes_fence(line: &str, min_len: usize, indented: bool) -> bool {
    let trimmed = if indented {
        js_trim_start(line)
    } else {
        let mut s = line;
        for _ in 0..3 {
            if let Some(c) = s.chars().next()
                && is_js_whitespace(c)
            {
                s = &s[c.len_utf8()..];
            } else {
                break;
            }
        }
        s
    };
    let count = trimmed.bytes().take_while(|&b| b == b'`').count();
    count >= min_len && is_js_blank(&trimmed[count..])
}

fn parse_display_math_open(line: &str) -> Option<(bool, &str)> {
    let trimmed = js_trim_start(line);
    if let Some(rest) = trimmed.strip_prefix("$$") {
        Some((true, rest))
    } else if let Some(rest) = trimmed.strip_prefix("\\[") {
        Some((false, rest))
    } else {
        None
    }
}

fn starts_bracket_math(line: &str) -> bool {
    js_trim_start(line).starts_with("\\[")
}

fn starts_dollar_math(line: &str) -> bool {
    js_trim_start(line).starts_with("$$")
}

fn whole_formula(line: &str) -> bool {
    let Some((is_dollar, rest)) = parse_display_math_open(line) else {
        return false;
    };
    let close = if is_dollar { "$$" } else { "\\]" };
    rest.find(close)
        .is_some_and(|at| is_js_blank(&rest[at + 2..]))
}

fn is_heading(line: &str) -> bool {
    let hashes = line.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return false;
    }
    let rest = &line[hashes..];
    let Some(first) = rest.chars().next() else {
        return false;
    };
    if !is_js_whitespace(first) {
        return false;
    }
    let after_ws = js_trim_start(rest);
    !after_ws.is_empty()
}

fn is_hr(line: &str) -> bool {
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

struct ParsedListLine<'a> {
    indent: usize,
    ordered: bool,
    number: u64,
    content: &'a str,
}

fn parse_list_line(line: &str) -> Option<ParsedListLine<'_>> {
    let mut indent = 0usize;
    let mut byte_idx = 0usize;
    for ch in line.chars() {
        if is_js_whitespace(ch) {
            indent += ch.len_utf16();
            byte_idx += ch.len_utf8();
        } else {
            break;
        }
    }
    let rest = &line[byte_idx..];
    let (ordered, number, after_marker) =
        if let Some(after) = rest.strip_prefix('-').or_else(|| rest.strip_prefix('*')) {
            (false, 1u64, after)
        } else {
            let digits_len = rest.bytes().take_while(u8::is_ascii_digit).count();
            if digits_len == 0 || !rest[digits_len..].starts_with('.') {
                return None;
            }
            let num = rest[..digits_len].parse::<u64>().unwrap_or(1);
            (true, num, &rest[digits_len + 1..])
        };

    let first = after_marker.chars().next()?;
    if !is_js_whitespace(first) {
        return None;
    }
    let content = js_trim_start(after_marker);
    if content.is_empty() {
        return None;
    }
    Some(ParsedListLine {
        indent,
        ordered,
        number,
        content,
    })
}

fn leading_ws_utf16(line: &str) -> usize {
    line.chars()
        .take_while(|&c| is_js_whitespace(c))
        .map(char::len_utf16)
        .sum()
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
    cols.len() >= 2 && cols.iter().all(|col| is_separator_cell(js_trim(col)))
}

fn is_separator_cell(cell: &str) -> bool {
    let s = cell.strip_prefix(':').unwrap_or(cell);
    let s = s.strip_suffix(':').unwrap_or(s);
    !s.is_empty() && s.bytes().all(|b| b == b'-')
}

fn table_cells(line: &str) -> Vec<&str> {
    let mut trimmed = js_trim(line);
    if let Some(r) = trimmed.strip_prefix('|') {
        trimmed = r;
    }
    if let Some(r) = trimmed.strip_suffix('|') {
        trimmed = r;
    }
    trimmed.split('|').map(js_trim).collect()
}

fn starts_table(lines: &[&str], index: usize) -> bool {
    lines.get(index).is_some_and(|l| l.contains('|'))
        && lines.get(index + 1).is_some_and(|l| is_table_separator(l))
}

fn parse_table(lines: &[&str], start: usize, within: usize) -> (MarkdownBlock, usize) {
    let header: Vec<Vec<InlineNode>> = table_cells(lines[start])
        .into_iter()
        .map(|cell| parse_inline(cell, true, 0))
        .collect();
    let mut index = start + 2;
    let mut rows = Vec::new();
    while index < lines.len() {
        let line = lines[index];
        if !line.contains('|') || is_js_blank(line) {
            break;
        }
        if within > 0 && (leading_ws_utf16(line) < within || parse_list_line(line).is_some()) {
            break;
        }
        rows.push(
            table_cells(line)
                .into_iter()
                .map(|cell| parse_inline(cell, true, 0))
                .collect(),
        );
        index += 1;
    }
    (MarkdownBlock::Table { header, rows }, index)
}

fn starts_block(lines: &[&str], index: usize) -> bool {
    let line = lines.get(index).copied().unwrap_or("");
    parse_display_math_open(line).is_some()
        || starts_top_fence(line)
        || is_heading(line)
        || js_trim_start(line).starts_with('>')
        || is_hr(line)
        || parse_list_line(line).is_some()
        || starts_table(lines, index)
}

fn make_list_item(text: &str) -> ListItem {
    let bytes = text.as_bytes();
    if bytes.len() >= 3
        && bytes[0] == b'['
        && matches!(bytes[1], b' ' | b'x' | b'X')
        && bytes[2] == b']'
    {
        let rest = &text[3..];
        if rest.is_empty() {
            return ListItem {
                content: Vec::new(),
                checked: Some(bytes[1] != b' '),
                blocks: Vec::new(),
            };
        }
        if let Some(first) = rest.chars().next()
            && is_js_whitespace(first)
        {
            return ListItem {
                content: parse_inline(js_trim_start(rest), true, 0),
                checked: Some(bytes[1] != b' '),
                blocks: Vec::new(),
            };
        }
    }
    ListItem {
        content: parse_inline(text, true, 0),
        checked: None,
        blocks: Vec::new(),
    }
}

fn parse_list(lines: &[&str], start: usize) -> (MarkdownBlock, usize) {
    let Some(first) = parse_list_line(lines[start]) else {
        return (
            MarkdownBlock::List {
                ordered: false,
                start: None,
                items: Vec::new(),
            },
            start + 1,
        );
    };
    let base_indent = first.indent;
    let ordered = first.ordered;
    let start_num = if ordered && first.number != 1 {
        Some(first.number)
    } else {
        None
    };
    let mut items: Vec<ListItem> = Vec::new();
    let mut index = start;

    while index < lines.len() {
        if !items.is_empty() && parse_list_line(lines[index]).is_none() {
            let mut ahead = index;
            while ahead < lines.len() && is_js_blank(lines[ahead]) {
                ahead += 1;
            }
            if ahead >= lines.len() {
                break;
            }
            let line = lines[ahead];
            let indent = leading_ws_utf16(line);
            let sibling = parse_list_line(line);
            if let Some(ref s) = sibling {
                if s.indent == base_indent && s.ordered == ordered {
                    index = ahead;
                    continue;
                }
                if s.indent >= base_indent + 2 {
                    index = ahead;
                    continue;
                }
            }
            if sibling.is_none() && indent >= base_indent + 2 && starts_table(lines, ahead) {
                let (table, next) = parse_table(lines, ahead, base_indent + 2);
                if let Some(last) = items.last_mut() {
                    last.blocks.push(table);
                }
                index = next;
                continue;
            }
            if sibling.is_none()
                && indent >= base_indent + 2
                && indent > 3
                && let Some(fence_len) = item_fence_open_len(line)
            {
                let mut at = ahead + 1;
                while at < lines.len() && !closes_fence(lines[at], fence_len, true) {
                    at += 1;
                }
                if at < lines.len() {
                    at += 1;
                }
                if let Some(last) = items.last_mut() {
                    last.blocks.push(MarkdownBlock::Code);
                }
                index = at;
                continue;
            }
            if sibling.is_none()
                && indent >= base_indent + 2
                && !js_trim_start(line).starts_with("```")
            {
                if let Some(item) = items.last_mut() {
                    if item.blocks.is_empty() {
                        item.content.push(InlineNode::Text(" ".to_string()));
                        item.content.extend(parse_inline(js_trim(line), true, 0));
                    } else {
                        if starts_block(lines, ahead) {
                            break;
                        }
                        if ahead == index
                            && let Some(MarkdownBlock::Paragraph { lines: plines }) =
                                item.blocks.last_mut()
                        {
                            plines.push(parse_inline(js_trim(line), true, 0));
                        } else {
                            item.blocks.push(MarkdownBlock::Paragraph {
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

        let Some(parsed) = parse_list_line(lines[index]) else {
            break;
        };
        if parsed.indent < base_indent {
            break;
        }
        if parsed.indent >= base_indent + 2 {
            let (nested, next) = parse_list(lines, index);
            if let Some(parent) = items.last_mut() {
                parent.blocks.push(nested);
            } else {
                break;
            }
            index = next;
            continue;
        }
        if parsed.indent != base_indent || parsed.ordered != ordered {
            break;
        }
        items.push(make_list_item(parsed.content));
        index += 1;
    }

    (
        MarkdownBlock::List {
            ordered,
            start: start_num,
            items,
        },
        index,
    )
}

fn item_fence_open_len(line: &str) -> Option<usize> {
    let trimmed = js_trim_start(line);
    let count = trimmed.bytes().take_while(|&b| b == b'`').count();
    if count >= 3 && !trimmed[count..].contains('`') {
        Some(count)
    } else {
        None
    }
}

fn trim_url(url: &str) -> &str {
    let trailing = b".,:;!?'\"*_~";
    let mut end = url.len();
    let mut opened = 0usize;
    let mut closed = 0usize;
    for &b in url.as_bytes() {
        if b == b'(' {
            opened += 1;
        } else if b == b')' {
            closed += 1;
        }
    }
    while end > 0 {
        let last = url.as_bytes()[end - 1];
        if trailing.contains(&last) {
            end -= 1;
            continue;
        }
        if last == b')' && closed > opened {
            end -= 1;
            closed -= 1;
            continue;
        }
        break;
    }
    &url[..end]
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

fn web_like_href(target: &str) -> Option<String> {
    static LOCAL_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static DOMAIN_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let value = js_trim(target);
    if let Some(re) = LOCAL_RE
        .get_or_init(|| {
            Regex::new(
                r"(?i)^(?:localhost(?::\d+)?|\d{1,3}(?:\.\d{1,3}){3}:\d+|\d{1,3}(?:\.\d{1,3}){3}/)(?:\S*)$",
            )
            .ok()
        })
        .as_ref()
        && re.is_match(value)
    {
        return Some(format!("http://{value}"));
    }
    if let Some(re) = DOMAIN_RE
        .get_or_init(|| {
            Regex::new(r"(?i)^([a-z0-9-]+(?:\.[a-z0-9-]+)*\.[a-z]{2,})(?::\d+)?(/\S*)?$").ok()
        })
        .as_ref()
        && let Some(caps) = re.captures(value)
    {
        let host = caps.get(1).map_or("", |m| m.as_str());
        if host.to_ascii_lowercase().starts_with("www.") || caps.get(2).is_some() {
            return Some(format!("https://{value}"));
        }
    }
    None
}

fn file_uri_path(uri: &str) -> Option<String> {
    let rest = uri
        .strip_prefix("file:///")
        .or_else(|| uri.strip_prefix("FILE:///"))?;
    let decoded = percent_decode(rest).unwrap_or_else(|| rest.to_string());
    if decoded.len() >= 2
        && decoded.as_bytes()[0].is_ascii_alphabetic()
        && decoded.as_bytes()[1] == b':'
    {
        Some(decoded)
    } else {
        Some(format!("/{decoded}"))
    }
}

fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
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

fn markdown_file_target(href: &str) -> Option<String> {
    static FRAG_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static LINE_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static SCHEME_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static WIN_DRIVE_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let value = js_trim(href);
    if value.to_ascii_lowercase().starts_with("file:///") {
        return file_uri_path(value);
    }
    if value.is_empty() || value.starts_with('#') {
        return None;
    }
    // Strip fragment unless it is #L<digits>(-L?<digits>)?
    let target = if let Some(hash) = value.find('#') {
        let frag = &value[hash..];
        let is_line_frag = FRAG_RE
            .get_or_init(|| Regex::new(r"^#L\d+(?:-L?\d+)?$").ok())
            .as_ref()
            .is_some_and(|re| re.is_match(frag));
        if is_line_frag { value } else { &value[..hash] }
    } else {
        value
    };
    let path = LINE_RE
        .get_or_init(|| Regex::new(r"(?:(?::\d+){1,2}|#L\d+(?:-L?\d+)?)$").ok())
        .as_ref()
        .map_or(target, |re| {
            re.find(target).map_or(target, |m| &target[..m.start()])
        });
    let is_scheme = SCHEME_RE
        .get_or_init(|| Regex::new(r"(?i)^[a-z][a-z0-9+.-]*:").ok())
        .as_ref()
        .is_some_and(|re| re.is_match(path));
    let is_win_drive = WIN_DRIVE_RE
        .get_or_init(|| Regex::new(r"(?i)^[a-z]:[\\/]").ok())
        .as_ref()
        .is_some_and(|re| re.is_match(path));
    if path.is_empty()
        || (is_scheme && !is_win_drive)
        || (path != target && !path.contains('.') && !path.contains('/'))
    {
        return None;
    }
    let suffix = &target[path.len()..];
    let mut decoded = percent_decode(path).unwrap_or_else(|| path.to_string());
    let bad_decoded = decoded.chars().any(|c| (c as u32) <= 0x1f || c == '\x7f')
        || decoded.chars().next().is_some_and(is_js_whitespace)
        || decoded.chars().next_back().is_some_and(is_js_whitespace)
        || LINE_RE
            .get()
            .and_then(Option::as_ref)
            .is_some_and(|re| re.is_match(&decoded));
    if bad_decoded {
        decoded = path.to_string();
    }
    Some(format!("{decoded}{suffix}"))
}

fn markdown_file_node(href: &str, children: Vec<InlineNode>) -> Option<InlineNode> {
    let path = markdown_file_target(href)?;
    let written = js_trim(href);
    let has_pct = written
        .as_bytes()
        .windows(3)
        .any(|w| w[0] == b'%' && w[1].is_ascii_hexdigit() && w[2].is_ascii_hexdigit());
    let keep_written =
        !written.to_ascii_lowercase().starts_with("file:") && has_pct && path != written;
    Some(InlineNode::File {
        path,
        written: keep_written.then(|| written.to_string()),
        children,
    })
}

fn is_word_char(c: char) -> bool {
    c.is_alphabetic() || c.is_numeric() || c == '_'
}

fn prev_char(s: &str, byte_idx: usize) -> Option<char> {
    s[..byte_idx].chars().next_back()
}

fn parse_inline(source: &str, links: bool, depth: usize) -> Vec<InlineNode> {
    if depth > MAX_INLINE_DEPTH {
        return if source.is_empty() {
            Vec::new()
        } else {
            vec![InlineNode::Text(source.to_string())]
        };
    }

    let mut nodes = Vec::new();
    let mut offset = 0usize;
    let mut i = 0usize;
    let bytes = source.as_bytes();

    while i < bytes.len() {
        let ch = source[i..].chars().next().unwrap_or('\0');
        let matched = match ch {
            '`' => match_backtick_code(source, i),
            '[' => match_bracket_link(source, i),
            '<' => match_angle_url(source, i),
            'h' | 'H' => match_bare_http(source, i),
            'w' | 'W' => match_bare_www(source, i),
            'f' | 'F' => match_bare_file_uri(source, i),
            '*' => match_star_emph(source, i),
            '_' => match_under_emph(source, i),
            '~' => match_tilde_del(source, i),
            '$' => match_dollar_math(source, i),
            '\\' => match_paren_math(source, i),
            _ => None,
        };

        if let Some((token_len, kind)) = matched {
            let is_image = matches!(kind, TokenKind::Link) && i > offset && bytes[i - 1] == b'!';
            let text_end = if is_image { i - 1 } else { i };
            if text_end > offset {
                nodes.push(InlineNode::Text(source[offset..text_end].to_string()));
            }
            let raw_token = &source[i..i + token_len];
            let actual_len = match kind {
                TokenKind::Code => {
                    nodes.push(InlineNode::Code(
                        raw_token[1..raw_token.len() - 1].to_string(),
                    ));
                    token_len
                }
                TokenKind::MathDollar => {
                    nodes.push(InlineNode::Math {
                        value: raw_token[1..raw_token.len() - 1].to_string(),
                        dollar: true,
                    });
                    token_len
                }
                TokenKind::MathParen => {
                    nodes.push(InlineNode::Math {
                        value: raw_token[2..raw_token.len() - 2].to_string(),
                        dollar: false,
                    });
                    token_len
                }
                TokenKind::AngleUrl => {
                    let url = &raw_token[1..raw_token.len() - 1];
                    if links {
                        nodes.push(InlineNode::Link {
                            href: url.to_string(),
                            title: None,
                            children: vec![InlineNode::Text(url.to_string())],
                        });
                    } else {
                        nodes.push(InlineNode::Text(raw_token.to_string()));
                    }
                    token_len
                }
                TokenKind::BareUrl => {
                    let trimmed = trim_url(raw_token);
                    let href = if trimmed.to_ascii_lowercase().starts_with("www.") {
                        format!("https://{trimmed}")
                    } else {
                        trimmed.to_string()
                    };
                    if links {
                        nodes.push(InlineNode::Link {
                            href,
                            title: None,
                            children: vec![InlineNode::Text(trimmed.to_string())],
                        });
                    } else {
                        nodes.push(InlineNode::Text(trimmed.to_string()));
                    }
                    trimmed.len()
                }
                TokenKind::BareFileUri => {
                    let trimmed = trim_url(raw_token);
                    if links && let Some(path) = file_uri_path(trimmed) {
                        nodes.push(InlineNode::File {
                            path,
                            written: None,
                            children: vec![InlineNode::Text(trimmed.to_string())],
                        });
                    } else {
                        nodes.push(InlineNode::Text(trimmed.to_string()));
                    }
                    trimmed.len()
                }
                TokenKind::Link => {
                    if let Some(close) = raw_token.find(']') {
                        let label = &raw_token[1..close];
                        let inside = &raw_token[close + 2..raw_token.len() - 1];
                        let (target, title) = parse_inline_link_dest(inside);
                        let href = safe_markdown_href(&target).or_else(|| web_like_href(&target));
                        let children = parse_inline(label, false, depth);
                        let shown = if let Some(href) = href {
                            InlineNode::Link {
                                href,
                                title,
                                children,
                            }
                        } else {
                            markdown_file_node(&target, children)
                                .unwrap_or_else(|| InlineNode::Text(label.to_string()))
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
                    token_len
                }
                TokenKind::Strong => {
                    let inner = &raw_token[2..raw_token.len() - 2];
                    nodes.push(InlineNode::Strong(parse_inline(inner, links, depth + 1)));
                    token_len
                }
                TokenKind::Del => {
                    let inner = &raw_token[2..raw_token.len() - 2];
                    nodes.push(InlineNode::Del(parse_inline(inner, links, depth + 1)));
                    token_len
                }
                TokenKind::Em => {
                    let inner = &raw_token[1..raw_token.len() - 1];
                    nodes.push(InlineNode::Em(parse_inline(inner, links, depth + 1)));
                    token_len
                }
            };
            i += actual_len;
            offset = i;
        } else {
            i += ch.len_utf8();
        }
    }

    if offset < source.len() {
        nodes.push(InlineNode::Text(source[offset..].to_string()));
    }
    nodes
}

#[derive(Debug, Clone, Copy)]
enum TokenKind {
    Code,
    Link,
    AngleUrl,
    BareUrl,
    BareFileUri,
    Strong,
    Em,
    Del,
    MathDollar,
    MathParen,
}

fn match_backtick_code(source: &str, start: usize) -> Option<(usize, TokenKind)> {
    let rest = &source[start + 1..];
    for (idx, ch) in rest.char_indices() {
        if ch == '\n' {
            return None;
        }
        if ch == '`' {
            if idx == 0 {
                return None;
            }
            return Some((idx + 2, TokenKind::Code));
        }
    }
    None
}

fn match_angle_url(source: &str, start: usize) -> Option<(usize, TokenKind)> {
    let rest = &source[start + 1..];
    if !rest.starts_with("http://") && !rest.starts_with("https://") {
        return None;
    }
    for (idx, ch) in rest.char_indices() {
        if ch == '>' {
            return (idx > 7).then_some((idx + 2, TokenKind::AngleUrl));
        }
        if ch == '<' || is_js_whitespace(ch) {
            return None;
        }
    }
    None
}

fn is_url_body_char(b: u8) -> bool {
    (0x21..=0x3b).contains(&b) || b == b'=' || (0x3f..=0x7e).contains(&b)
}

fn match_bare_http(source: &str, start: usize) -> Option<(usize, TokenKind)> {
    let rest = &source[start..];
    let prefix_len = if rest.starts_with("https://") {
        8
    } else if rest.starts_with("http://") {
        7
    } else {
        return None;
    };
    let tail = &rest[prefix_len..];
    let len = tail.bytes().take_while(|&b| is_url_body_char(b)).count();
    if len == 0 {
        return None;
    }
    Some((prefix_len + len, TokenKind::BareUrl))
}

fn match_bare_www(source: &str, start: usize) -> Option<(usize, TokenKind)> {
    let rest = &source[start..];
    if !rest.starts_with("www.") {
        return None;
    }
    if let Some(prev) = prev_char(source, start)
        && (prev.is_ascii_alphanumeric() || matches!(prev, '_' | '.' | '@' | '/' | '-'))
    {
        return None;
    }
    let tail = &rest[4..];
    let len = tail.bytes().take_while(|&b| is_url_body_char(b)).count();
    if len == 0 {
        return None;
    }
    Some((4 + len, TokenKind::BareUrl))
}

fn match_bare_file_uri(source: &str, start: usize) -> Option<(usize, TokenKind)> {
    let rest = &source[start..];
    if !rest.starts_with("file:///") {
        return None;
    }
    let tail = &rest[8..];
    let len = tail
        .bytes()
        .take_while(|&b| is_url_body_char(b) && b != b'`')
        .count();
    if len == 0 {
        return None;
    }
    Some((8 + len, TokenKind::BareFileUri))
}

fn match_bracket_link(source: &str, start: usize) -> Option<(usize, TokenKind)> {
    let bytes = source.as_bytes();
    let mut i = start + 1;
    while i < bytes.len() && bytes[i] != b']' && bytes[i] != b'\n' {
        i += 1;
    }
    if i == start + 1 || i + 1 >= bytes.len() || bytes[i] != b']' || bytes[i + 1] != b'(' {
        return None;
    }
    let target_start = i + 2;
    if target_start >= bytes.len() {
        return None;
    }
    let end_after_dest = if bytes[target_start] == b'<' {
        let mut j = target_start + 1;
        while j < bytes.len() && bytes[j] != b'\n' {
            if bytes[j] == b'\\' && j + 1 < bytes.len() && bytes[j + 1] != b'\n' {
                j += 2;
                continue;
            }
            if bytes[j] == b'<' {
                return None;
            }
            if bytes[j] == b'>' {
                break;
            }
            j += 1;
        }
        if j <= target_start + 1 || j >= bytes.len() || bytes[j] != b'>' {
            return None;
        }
        j + 1
    } else {
        let mut j = target_start;
        while j < bytes.len() && bytes[j] != b')' {
            let ch = source[j..].chars().next()?;
            if is_js_whitespace(ch) {
                break;
            }
            j += ch.len_utf8();
        }
        if j == target_start {
            return None;
        }
        j
    };

    if end_after_dest >= bytes.len() {
        return None;
    }
    if bytes[end_after_dest] == b')' {
        return Some((end_after_dest + 1 - start, TokenKind::Link));
    }
    // Optional title: [ \t]+ ("..." | '...' | (...)) )
    if bytes[end_after_dest] != b' ' && bytes[end_after_dest] != b'\t' {
        return None;
    }
    let mut j = end_after_dest;
    while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') {
        j += 1;
    }
    if j >= bytes.len() {
        return None;
    }
    let close_quote = match bytes[j] {
        b'"' => b'"',
        b'\'' => b'\'',
        b'(' => b')',
        _ => return None,
    };
    j += 1;
    while j < bytes.len() && bytes[j] != close_quote && bytes[j] != b'\n' {
        if close_quote == b')' && bytes[j] == b'(' {
            return None;
        }
        j += 1;
    }
    if j + 1 < bytes.len() && bytes[j] == close_quote && bytes[j + 1] == b')' {
        return Some((j + 2 - start, TokenKind::Link));
    }
    None
}

fn parse_inline_link_dest(inside: &str) -> (String, Option<String>) {
    if let Some(rest) = inside.strip_prefix('<') {
        let mut j = 0usize;
        let bytes = rest.as_bytes();
        while j < bytes.len() && bytes[j] != b'\n' {
            if bytes[j] == b'\\' && j + 1 < bytes.len() && bytes[j + 1] != b'\n' {
                j += 2;
                continue;
            }
            if bytes[j] == b'>' {
                let raw_dest = &rest[..j];
                let dest = raw_dest.replace("\\<", "<").replace("\\>", ">");
                let tail = js_trim(&rest[j + 1..]);
                let title = if tail.len() >= 2 {
                    Some(tail[1..tail.len() - 1].to_string())
                } else {
                    None
                };
                return (dest, title);
            }
            j += 1;
        }
    }
    if let Some((ws_idx, _)) = inside.char_indices().find(|&(_, c)| is_js_whitespace(c)) {
        let dest = inside[..ws_idx].to_string();
        let tail = js_trim(&inside[ws_idx..]);
        let title = if tail.len() >= 2 {
            Some(tail[1..tail.len() - 1].to_string())
        } else {
            None
        };
        (dest, title)
    } else {
        (inside.to_string(), None)
    }
}

fn match_star_emph(source: &str, start: usize) -> Option<(usize, TokenKind)> {
    let rest = &source[start..];
    if let Some(inner) = rest.strip_prefix("**") {
        for (idx, ch) in inner.char_indices() {
            if ch == '\n' || ch == '*' {
                if ch == '*' && idx > 0 && inner[idx..].starts_with("**") {
                    return Some((idx + 4, TokenKind::Strong));
                }
                return None;
            }
        }
        return None;
    }
    if start > 0 && source.as_bytes()[start - 1] == b'*' {
        return None;
    }
    let inner = &rest[1..];
    for (idx, ch) in inner.char_indices() {
        if ch == '\n' {
            return None;
        }
        if ch == '*' {
            if idx == 0 {
                return None;
            }
            if inner[idx + 1..].starts_with('*') {
                return None;
            }
            return Some((idx + 2, TokenKind::Em));
        }
    }
    None
}

fn match_under_emph(source: &str, start: usize) -> Option<(usize, TokenKind)> {
    if prev_char(source, start).is_some_and(is_word_char) {
        return None;
    }
    let rest = &source[start..];
    if let Some(inner) = rest.strip_prefix("__") {
        if inner.chars().next().is_none_or(is_js_whitespace) {
            return None;
        }
        for (idx, ch) in inner.char_indices() {
            if ch == '\n' {
                return None;
            }
            if ch == '_' && idx > 0 && inner[idx..].starts_with("__") {
                let prev = prev_char(inner, idx);
                let after = inner[idx + 2..].chars().next();
                if prev.is_some_and(|c| !is_js_whitespace(c)) && !after.is_some_and(is_word_char) {
                    return Some((idx + 4, TokenKind::Strong));
                }
            }
        }
    }
    let inner = &rest[1..];
    if inner.chars().next().is_none_or(is_js_whitespace) {
        return None;
    }
    for (idx, ch) in inner.char_indices() {
        if ch == '\n' {
            return None;
        }
        if ch == '_' && idx > 0 {
            let prev = prev_char(inner, idx);
            let after = inner[idx + 1..].chars().next();
            if prev.is_some_and(|c| !is_js_whitespace(c)) && !after.is_some_and(is_word_char) {
                return Some((idx + 2, TokenKind::Em));
            }
        }
    }
    None
}

fn match_tilde_del(source: &str, start: usize) -> Option<(usize, TokenKind)> {
    let rest = &source[start..];
    if !rest.starts_with("~~") {
        return None;
    }
    let inner = &rest[2..];
    for (idx, ch) in inner.char_indices() {
        if ch == '\n' || ch == '~' {
            if ch == '~' && idx > 0 && inner[idx..].starts_with("~~") {
                return Some((idx + 4, TokenKind::Del));
            }
            return None;
        }
    }
    None
}

fn match_dollar_math(source: &str, start: usize) -> Option<(usize, TokenKind)> {
    if let Some(prev) = prev_char(source, start)
        && (prev.is_ascii_alphanumeric() || prev == '\\' || prev == '$')
    {
        return None;
    }
    let inner = &source[start + 1..];
    let first = inner.chars().next()?;
    if is_js_whitespace(first) || first == '$' || first == '\\' || first == '`' {
        return None;
    }
    for (idx, ch) in inner.char_indices() {
        if matches!(ch, '\n' | '\r' | '\u{2028}' | '\u{2029}' | '`') {
            return None;
        }
        if ch == '$' {
            if idx == 0 {
                return None;
            }
            let last = prev_char(inner, idx)?;
            if is_js_whitespace(last) || last == '\\' || last == '`' {
                return None;
            }
            let after = inner[idx + 1..].chars().next();
            if after.is_some_and(|c| {
                c.is_ascii_alphanumeric()
                    || matches!(c, '_' | '$' | '{' | '#' | '@' | '*' | '(' | '`')
            }) {
                return None;
            }
            // Reject currency like `$100 dollars`
            let token = &source[start..start + idx + 2];
            if is_currency_span(token) {
                return None;
            }
            return Some((idx + 2, TokenKind::MathDollar));
        }
    }
    None
}

fn is_currency_span(token: &str) -> bool {
    let Some(rest) = token.strip_prefix('$') else {
        return false;
    };
    let mut chars = rest.chars().peekable();
    if !chars.next().is_some_and(|c| c.is_ascii_digit()) {
        return false;
    }
    while chars
        .peek()
        .is_some_and(|&c| c.is_ascii_digit() || c == '.' || c == ',')
    {
        chars.next();
    }
    let mut saw_ws = false;
    while chars.peek().is_some_and(|&c| is_js_whitespace(c)) {
        saw_ws = true;
        chars.next();
    }
    saw_ws && chars.next().is_some_and(char::is_alphabetic)
}

fn match_paren_math(source: &str, start: usize) -> Option<(usize, TokenKind)> {
    let rest = &source[start..];
    if !rest.starts_with("\\(") {
        return None;
    }
    let inner = &rest[2..];
    for (idx, ch) in inner.char_indices() {
        if matches!(ch, '\n' | '\r' | '\u{2028}' | '\u{2029}') {
            return None;
        }
        if ch == '\\' && idx > 0 && inner[idx..].starts_with("\\)") {
            return Some((idx + 4, TokenKind::MathParen));
        }
    }
    None
}
