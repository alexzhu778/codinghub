use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::js_blank::{is_js_whitespace, js_trim};

/// A radio or checkbox group parsed from an omp 19 `ask` form's HTML.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormChoiceGroup {
    pub multi: bool,
    pub labels: Vec<String>,
    pub disabled: bool,
    pub other: bool,
}

fn is_skipped_tag(tag: &str) -> bool {
    matches!(
        tag,
        "select" | "textarea" | "svg" | "script" | "style" | "template"
    )
}

fn is_raw_text_tag(tag: &str) -> bool {
    matches!(tag, "script" | "style" | "textarea")
}

fn is_void_tag(tag: &str) -> bool {
    matches!(
        tag,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

fn is_spaced_tag(tag: &str) -> bool {
    matches!(
        tag,
        "address"
            | "article"
            | "aside"
            | "blockquote"
            | "dd"
            | "details"
            | "dialog"
            | "div"
            | "dl"
            | "dt"
            | "fieldset"
            | "figcaption"
            | "figure"
            | "footer"
            | "form"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "header"
            | "hr"
            | "li"
            | "main"
            | "nav"
            | "ol"
            | "p"
            | "pre"
            | "section"
            | "summary"
            | "table"
            | "tbody"
            | "td"
            | "tfoot"
            | "th"
            | "thead"
            | "tr"
            | "ul"
    )
}

/// Decode HTML entities matching `omp-form-html.ts` `decode()`.
pub fn decode_html_entities(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'&'
            && let Some((replacement, end_idx)) = try_decode_entity(text, i)
        {
            out.push_str(&replacement);
            i = end_idx;
            continue;
        }
        if let Some(ch) = text[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn try_decode_entity(text: &str, amp_idx: usize) -> Option<(String, usize)> {
    let rest = &text[amp_idx + 1..];
    let semi = rest.find(';')?;
    let body = &rest[..semi];
    if body.is_empty() {
        return None;
    }
    let end_idx = amp_idx + 1 + semi + 1;
    if let Some(num) = body.strip_prefix('#') {
        if let Some(hex) = num.strip_prefix('x').or_else(|| num.strip_prefix('X')) {
            if !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                let code = u32::from_str_radix(hex, 16).ok()?;
                if code > 0
                    && code <= 0x10_FFFF
                    && let Some(ch) = char::from_u32(code)
                {
                    return Some((ch.to_string(), end_idx));
                }
                return Some((text[amp_idx..end_idx].to_string(), end_idx));
            }
            return None;
        }
        if !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()) {
            let code = num.parse::<u32>().ok()?;
            if code > 0
                && code <= 0x10_FFFF
                && let Some(ch) = char::from_u32(code)
            {
                return Some((ch.to_string(), end_idx));
            }
            return Some((text[amp_idx..end_idx].to_string(), end_idx));
        }
        return None;
    }
    if body.bytes().all(|b| b.is_ascii_alphabetic()) {
        let lower = body.to_ascii_lowercase();
        let decoded = match lower.as_str() {
            "amp" => "&",
            "lt" => "<",
            "gt" => ">",
            "quot" => "\"",
            "apos" => "'",
            "nbsp" => " ",
            _ => return Some((text[amp_idx..end_idx].to_string(), end_idx)),
        };
        return Some((decoded.to_string(), end_idx));
    }
    None
}

fn collapse_js_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_ws = false;
    for ch in s.chars() {
        if is_js_whitespace(ch) {
            if !in_ws {
                out.push(' ');
                in_ws = true;
            }
        } else {
            out.push(ch);
            in_ws = false;
        }
    }
    js_trim(&out).to_string()
}

fn words(text: Option<&str>) -> String {
    match text {
        None => String::new(),
        Some(t) => collapse_js_ws(&decode_html_entities(t)),
    }
}

/// Match `/^\s*other\b/iu` (JS whitespace at start, ASCII word boundary after `other`).
pub(crate) fn starts_with_other_word(label: &str) -> bool {
    let trimmed = label.trim_start_matches(is_js_whitespace);
    const OTHER: &str = "other";
    if trimmed.len() < OTHER.len() {
        return false;
    }
    let Some(head) = trimmed.get(..OTHER.len()) else {
        return false;
    };
    if !head.eq_ignore_ascii_case(OTHER) {
        return false;
    }
    match trimmed[OTHER.len()..].chars().next() {
        None => true,
        Some(ch) => !(ch.is_ascii_alphanumeric() || ch == '_'),
    }
}

struct HtmlLabel {
    text: String,
    for_attr: Option<String>,
}

struct Control {
    r#type: String,
    name: String,
    id: Option<String>,
    value: Option<String>,
    named: Option<String>,
    disabled: bool,
    label: Option<usize>,
}

struct OpenElem {
    tag: String,
    skipped: bool,
    spaced: bool,
    label_idx: Option<usize>,
}

fn parse_attributes(raw: &str) -> Vec<(String, Option<String>)> {
    let bytes = raw.as_bytes();
    let mut attrs = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'>'
            && bytes[i] != b'/'
        {
            i += 1;
        }
        if i == name_start {
            i += 1;
            continue;
        }
        let name = raw[name_start..i].to_ascii_lowercase();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut value = None;
        if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let quote = bytes[i];
                i += 1;
                let val_start = i;
                while i < bytes.len() && bytes[i] != quote {
                    i += 1;
                }
                value = Some(raw[val_start..i].to_string());
                if i < bytes.len() && bytes[i] == quote {
                    i += 1;
                }
            } else {
                let val_start = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                    i += 1;
                }
                value = Some(raw[val_start..i].to_string());
            }
        }
        attrs.push((name, value));
    }
    attrs
}

fn get_attr<'a>(attrs: &'a [(String, Option<String>)], name: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_deref().unwrap_or(""))
}

fn has_attr(attrs: &[(String, Option<String>)], name: &str) -> bool {
    attrs.iter().any(|(k, _)| k == name)
}

/// Find the end `>` of an HTML start tag, respecting quoted attribute values.
fn find_tag_end(s: &str, start: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = start;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b'>' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn find_raw_end_tag(html: &str, from: usize, tag: &str) -> Option<usize> {
    let bytes = html.as_bytes();
    let tag_bytes = tag.as_bytes();
    let mut i = from;
    while i + 2 + tag_bytes.len() <= bytes.len() {
        if bytes[i] == b'<'
            && bytes[i + 1] == b'/'
            && bytes[i + 2..i + 2 + tag_bytes.len()].eq_ignore_ascii_case(tag_bytes)
        {
            let after = i + 2 + tag_bytes.len();
            if after >= bytes.len()
                || bytes[after] == b'>'
                || bytes[after].is_ascii_whitespace()
                || bytes[after] == b'/'
            {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

#[must_use]
pub fn form_choice_groups(html: &str) -> Vec<FormChoiceGroup> {
    let mut labels: Vec<HtmlLabel> = Vec::new();
    let mut controls: Vec<Control> = Vec::new();
    let mut open_labels: Vec<usize> = Vec::new();
    let mut elem_stack: Vec<OpenElem> = Vec::new();
    let mut skipping: usize = 0;

    let append_text =
        |text: &str, skipping: usize, open_labels: &[usize], labels: &mut [HtmlLabel]| {
            if skipping > 0 {
                return;
            }
            for &idx in open_labels {
                if let Some(lbl) = labels.get_mut(idx) {
                    lbl.text.push_str(text);
                }
            }
        };

    let bytes = html.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            let start = i;
            while i < bytes.len() && bytes[i] != b'<' {
                i += 1;
            }
            append_text(&html[start..i], skipping, &open_labels, &mut labels);
            continue;
        }

        // Comment: <!-- ... -->
        if html[i..].starts_with("<!--") {
            if let Some(rel) = html[i + 4..].find("-->") {
                i = i + 4 + rel + 3;
            } else {
                break;
            }
            continue;
        }

        // DOCTYPE or processing instruction: <! ... > or <? ... >
        if i + 1 < bytes.len() && (bytes[i + 1] == b'!' || bytes[i + 1] == b'?') {
            if let Some(rel) = html[i + 2..].find('>') {
                i = i + 2 + rel + 1;
            } else {
                break;
            }
            continue;
        }

        // End tag: </tag...>
        if i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            let tag_start = i + 2;
            let mut j = tag_start;
            while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'-') {
                j += 1;
            }
            let close_end = html[j..].find('>').map(|rel| j + rel + 1);
            if j > tag_start
                && let Some(next_i) = close_end
            {
                let close_tag = html[tag_start..j].to_ascii_lowercase();
                if let Some(pos) = elem_stack.iter().rposition(|e| e.tag == close_tag) {
                    while elem_stack.len() > pos {
                        if let Some(popped) = elem_stack.pop() {
                            if popped.skipped {
                                skipping = skipping.saturating_sub(1);
                            }
                            if popped.spaced {
                                append_text(" ", skipping, &open_labels, &mut labels);
                            }
                            if let Some(lbl_idx) = popped.label_idx
                                && let Some(p) = open_labels.iter().position(|&x| x == lbl_idx)
                            {
                                open_labels.remove(p);
                            }
                        }
                    }
                }
                i = next_i;
                continue;
            }
            // Malformed `</` - treat `<` as text
            append_text("<", skipping, &open_labels, &mut labels);
            i += 1;
            continue;
        }

        // Start tag: <tag ...>
        let tag_start = i + 1;
        if tag_start < bytes.len() && bytes[tag_start].is_ascii_alphabetic() {
            let mut j = tag_start;
            while j < bytes.len()
                && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'-' || bytes[j] == b':')
            {
                j += 1;
            }
            if let Some(gt) = find_tag_end(html, j) {
                let tag = html[tag_start..j].to_ascii_lowercase();
                let attrs = parse_attributes(&html[j..gt]);
                let next_i = gt + 1;

                if tag == "input" {
                    controls.push(Control {
                        r#type: get_attr(&attrs, "type")
                            .unwrap_or("text")
                            .to_ascii_lowercase(),
                        name: get_attr(&attrs, "name").unwrap_or("").to_string(),
                        id: get_attr(&attrs, "id").map(str::to_string),
                        value: get_attr(&attrs, "value").map(str::to_string),
                        named: get_attr(&attrs, "aria-label")
                            .or_else(|| get_attr(&attrs, "title"))
                            .map(str::to_string),
                        disabled: has_attr(&attrs, "disabled"),
                        label: open_labels.last().copied(),
                    });
                    i = next_i;
                    continue;
                }
                if tag == "img" {
                    if let Some(alt) = get_attr(&attrs, "alt") {
                        append_text(alt, skipping, &open_labels, &mut labels);
                    }
                    i = next_i;
                    continue;
                }
                if tag == "br" {
                    append_text("\n", skipping, &open_labels, &mut labels);
                    i = next_i;
                    continue;
                }
                if is_void_tag(&tag) {
                    i = next_i;
                    continue;
                }

                if is_skipped_tag(&tag) {
                    if is_raw_text_tag(&tag) {
                        if let Some(end_tag_start) = find_raw_end_tag(html, next_i, &tag) {
                            if let Some(end_gt) = html[end_tag_start..].find('>') {
                                i = end_tag_start + end_gt + 1;
                            } else {
                                break;
                            }
                        } else {
                            break;
                        }
                        continue;
                    }
                    skipping += 1;
                    elem_stack.push(OpenElem {
                        tag,
                        skipped: true,
                        spaced: false,
                        label_idx: None,
                    });
                    i = next_i;
                    continue;
                }

                let spaced = is_spaced_tag(&tag);
                if spaced {
                    append_text(" ", skipping, &open_labels, &mut labels);
                }
                let mut label_idx = None;
                if tag == "label" {
                    let idx = labels.len();
                    labels.push(HtmlLabel {
                        text: String::new(),
                        for_attr: get_attr(&attrs, "for").map(str::to_string),
                    });
                    open_labels.push(idx);
                    label_idx = Some(idx);
                }
                elem_stack.push(OpenElem {
                    tag,
                    skipped: false,
                    spaced,
                    label_idx,
                });
                i = next_i;
                continue;
            }
        }

        // Fallback: literal `<`
        append_text("<", skipping, &open_labels, &mut labels);
        i += 1;
    }

    let mut groups: IndexMap<String, FormChoiceGroup> = IndexMap::new();
    for control in controls {
        if control.r#type != "radio" && control.r#type != "checkbox" {
            continue;
        }
        let mut label = words(
            control
                .label
                .and_then(|idx| labels.get(idx))
                .map(|l| l.text.as_str()),
        );
        if label.is_empty()
            && let Some(ref cid) = control.id
        {
            label = words(
                labels
                    .iter()
                    .find(|l| l.for_attr.as_deref() == Some(cid.as_str()))
                    .map(|l| l.text.as_str()),
            );
        }
        if label.is_empty() {
            label = words(control.named.as_deref());
        }
        if label.is_empty() {
            label = words(control.value.as_deref().or(Some(control.name.as_str())));
        }

        let key = format!("{}\0{}", control.r#type, control.name);
        let group = groups.entry(key).or_insert_with(|| FormChoiceGroup {
            multi: control.r#type == "checkbox",
            labels: Vec::new(),
            disabled: false,
            other: false,
        });
        group.labels.push(label);
        group.disabled |= control.disabled;
    }

    let mut out = Vec::with_capacity(groups.len());
    for (_, mut group) in groups {
        group.other =
            group.labels.len() > 1 && !group.labels.iter().any(|l| starts_with_other_word(l));
        out.push(group);
    }
    out
}
