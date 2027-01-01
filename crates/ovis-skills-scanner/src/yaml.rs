use serde_json::{Map, Number, Value};

#[derive(Debug)]
pub struct YamlError(pub String);

pub fn parse_yaml(input: &str) -> Result<Value, YamlError> {
    let input = input.strip_prefix('\u{FEFF}').unwrap_or(input);
    let lines: Vec<&str> = input
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    let mut idx = 0;
    skip_empty_and_comments(&lines, &mut idx);
    if idx >= lines.len() {
        return Ok(Value::Null);
    }
    let indent = count_indent(lines[idx]);
    parse_node(&lines, &mut idx, indent)
}

fn count_indent(line: &str) -> usize {
    line.bytes().take_while(|&b| b == b' ').count()
}

fn is_blank_or_comment(line: &str) -> bool {
    let t = line.trim();
    t.is_empty() || t.starts_with('#')
}

fn skip_empty_and_comments(lines: &[&str], idx: &mut usize) {
    while *idx < lines.len() && is_blank_or_comment(lines[*idx]) {
        *idx += 1;
    }
}

fn parse_node(lines: &[&str], idx: &mut usize, min_indent: usize) -> Result<Value, YamlError> {
    skip_empty_and_comments(lines, idx);
    if *idx >= lines.len() {
        return Ok(Value::Null);
    }
    let line = lines[*idx];
    let indent = count_indent(line);
    if indent < min_indent {
        return Ok(Value::Null);
    }
    let trimmed = &line[indent..];
    if trimmed == "-" || trimmed.starts_with("- ") {
        parse_block_sequence(lines, idx, indent)
    } else if find_mapping_colon(trimmed).is_some() {
        parse_block_mapping(lines, idx, indent)
    } else {
        *idx += 1;
        parse_inline_value(trimmed)
    }
}

fn parse_block_sequence(
    lines: &[&str],
    idx: &mut usize,
    seq_indent: usize,
) -> Result<Value, YamlError> {
    let mut items = Vec::new();
    while *idx < lines.len() {
        skip_empty_and_comments(lines, idx);
        if *idx >= lines.len() {
            break;
        }
        let line = lines[*idx];
        let indent = count_indent(line);
        if indent != seq_indent {
            if indent < seq_indent {
                break;
            }
            return Err(YamlError("unexpected indentation in sequence".into()));
        }
        let rest = &line[indent..];
        let after_dash = if rest == "-" {
            ""
        } else if let Some(s) = rest.strip_prefix("- ") {
            s
        } else {
            break;
        };
        *idx += 1;
        let after_trimmed = after_dash.trim();
        if after_trimmed.is_empty() || after_trimmed.starts_with('#') {
            skip_empty_and_comments(lines, idx);
            if *idx < lines.len() && count_indent(lines[*idx]) > seq_indent {
                let child_indent = count_indent(lines[*idx]);
                items.push(parse_node(lines, idx, child_indent)?);
            } else {
                items.push(Value::Null);
            }
        } else if let Some(header) = parse_block_scalar_header(after_trimmed) {
            items.push(Value::String(parse_block_scalar(
                lines, idx, seq_indent, header,
            )));
        } else {
            items.push(parse_inline_value(after_trimmed)?);
        }
    }
    Ok(Value::Array(items))
}

fn parse_block_mapping(
    lines: &[&str],
    idx: &mut usize,
    map_indent: usize,
) -> Result<Value, YamlError> {
    let mut map = Map::new();
    while *idx < lines.len() {
        skip_empty_and_comments(lines, idx);
        if *idx >= lines.len() {
            break;
        }
        let line = lines[*idx];
        let indent = count_indent(line);
        if indent < map_indent {
            break;
        }
        if indent > map_indent {
            return Err(YamlError("unexpected indentation in mapping".into()));
        }
        let trimmed = &line[indent..];
        let Some(colon_pos) = find_mapping_colon(trimmed) else {
            return Err(YamlError(format!("expected mapping key: {trimmed}")));
        };
        let raw_key = trimmed[..colon_pos].trim();
        let key = unquote_key(raw_key)?;
        let val_part = trimmed[colon_pos + 1..].trim();
        *idx += 1;

        let val = if val_part.is_empty() || val_part.starts_with('#') {
            skip_empty_and_comments(lines, idx);
            if *idx < lines.len() {
                let next_indent = count_indent(lines[*idx]);
                let next_trimmed = &lines[*idx][next_indent..];
                if next_indent > map_indent
                    || (next_indent == map_indent
                        && (next_trimmed == "-" || next_trimmed.starts_with("- ")))
                {
                    parse_node(lines, idx, next_indent)?
                } else {
                    Value::Null
                }
            } else {
                Value::Null
            }
        } else if let Some(header) = parse_block_scalar_header(val_part) {
            Value::String(parse_block_scalar(lines, idx, map_indent, header))
        } else {
            parse_inline_value(val_part)?
        };
        map.insert(key, val);
    }
    Ok(Value::Object(map))
}

#[derive(Clone, Copy)]
struct BlockScalarHeader {
    folded: bool,
    chomp: Chomp,
}

#[derive(Clone, Copy)]
enum Chomp {
    Clip,
    Strip,
    Keep,
}

fn parse_block_scalar_header(s: &str) -> Option<BlockScalarHeader> {
    let s = strip_inline_comment(s).trim();
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let folded = match bytes[0] {
        b'>' => true,
        b'|' => false,
        _ => return None,
    };
    let rest = &s[1..];
    let mut chomp = Chomp::Clip;
    let mut saw_chomp = false;
    let mut saw_digit = false;
    for ch in rest.chars() {
        match ch {
            '-' if !saw_chomp => {
                chomp = Chomp::Strip;
                saw_chomp = true;
            }
            '+' if !saw_chomp => {
                chomp = Chomp::Keep;
                saw_chomp = true;
            }
            '1'..='9' if !saw_digit => {
                saw_digit = true;
            }
            _ => return None,
        }
    }
    Some(BlockScalarHeader { folded, chomp })
}

fn parse_block_scalar(
    lines: &[&str],
    idx: &mut usize,
    parent_indent: usize,
    header: BlockScalarHeader,
) -> String {
    let mut raw_lines: Vec<Option<String>> = Vec::new();
    let mut content_indent: Option<usize> = None;

    while *idx < lines.len() {
        let line = lines[*idx];
        if line.trim().is_empty() {
            raw_lines.push(None);
            *idx += 1;
            continue;
        }
        let indent = count_indent(line);
        if indent <= parent_indent {
            break;
        }
        let ci = *content_indent.get_or_insert(indent);
        if indent < ci {
            break;
        }
        raw_lines.push(Some(line[ci..].to_string()));
        *idx += 1;
    }

    let mut trailing_empty = 0usize;
    while raw_lines.last().is_some_and(Option::is_none) {
        raw_lines.pop();
        trailing_empty += 1;
    }

    let mut out = String::new();
    if header.folded {
        let mut prev_non_empty = false;
        let mut empty_run = 0usize;
        for entry in &raw_lines {
            match entry {
                None => {
                    empty_run += 1;
                }
                Some(text) => {
                    if prev_non_empty {
                        if empty_run > 0 {
                            for _ in 0..empty_run {
                                out.push('\n');
                            }
                        } else {
                            out.push(' ');
                        }
                    } else if empty_run > 0 {
                        for _ in 0..empty_run {
                            out.push('\n');
                        }
                    }
                    out.push_str(text);
                    prev_non_empty = true;
                    empty_run = 0;
                }
            }
        }
    } else {
        for (i, entry) in raw_lines.iter().enumerate() {
            if i > 0 {
                out.push('\n');
            }
            if let Some(text) = entry {
                out.push_str(text);
            }
        }
    }

    match header.chomp {
        Chomp::Strip => {}
        Chomp::Clip => {
            if !out.is_empty() {
                out.push('\n');
            }
        }
        Chomp::Keep => {
            if !out.is_empty() {
                out.push('\n');
            }
            for _ in 0..trailing_empty {
                out.push('\n');
            }
        }
    }
    out
}

fn find_mapping_colon(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut in_single = false;
    let mut in_double = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_double {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_double = false;
            }
        } else if in_single {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
        } else {
            match b {
                b'"' => in_double = true,
                b'\'' => in_single = true,
                b'#' if i == 0 || bytes[i - 1].is_ascii_whitespace() => return None,
                b':' => {
                    if i + 1 == bytes.len() || bytes[i + 1] == b' ' || bytes[i + 1] == b'\t' {
                        return Some(i);
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    None
}

fn unquote_key(s: &str) -> Result<String, YamlError> {
    if s.starts_with('"') {
        let (val, rest) = parse_double_quoted(s)?;
        if !rest.trim().is_empty() {
            return Err(YamlError("trailing chars after quoted key".into()));
        }
        Ok(val)
    } else if s.starts_with('\'') {
        let (val, rest) = parse_single_quoted(s)?;
        if !rest.trim().is_empty() {
            return Err(YamlError("trailing chars after quoted key".into()));
        }
        Ok(val)
    } else {
        Ok(s.to_string())
    }
}

fn parse_inline_value(s: &str) -> Result<Value, YamlError> {
    let s = s.trim();
    if s.is_empty() {
        return Ok(Value::Null);
    }
    if s.starts_with('[') {
        let (val, rest) = parse_flow_seq(s)?;
        let rest = strip_inline_comment(rest).trim();
        if !rest.is_empty() {
            return Err(YamlError(format!(
                "trailing tokens after flow sequence: {rest}"
            )));
        }
        return Ok(val);
    }
    if s.starts_with('{') {
        let (val, rest) = parse_flow_map(s)?;
        let rest = strip_inline_comment(rest).trim();
        if !rest.is_empty() {
            return Err(YamlError(format!("trailing tokens after flow map: {rest}")));
        }
        return Ok(val);
    }
    if s.starts_with('"') {
        let (val, rest) = parse_double_quoted(s)?;
        let rest = strip_inline_comment(rest).trim();
        if !rest.is_empty() {
            return Err(YamlError(format!(
                "trailing tokens after double-quoted string: {rest}"
            )));
        }
        return Ok(Value::String(val));
    }
    if s.starts_with('\'') {
        let (val, rest) = parse_single_quoted(s)?;
        let rest = strip_inline_comment(rest).trim();
        if !rest.is_empty() {
            return Err(YamlError(format!(
                "trailing tokens after single-quoted string: {rest}"
            )));
        }
        return Ok(Value::String(val));
    }

    let plain = strip_inline_comment(s).trim();
    // Reject unquoted ": " inside plain scalar (matches YAML spec / Bun.YAML.parse)
    if plain.contains(": ") || plain.ends_with(':') {
        return Err(YamlError(
            "mapping values not allowed in plain scalar".into(),
        ));
    }
    Ok(parse_plain_scalar(plain))
}

fn strip_inline_comment(s: &str) -> &str {
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut in_single = false;
    let mut in_double = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_double {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_double = false;
            }
        } else if in_single {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
        } else {
            match b {
                b'"' => in_double = true,
                b'\'' => in_single = true,
                b'#' if i == 0 || bytes[i - 1] == b' ' || bytes[i - 1] == b'\t' => {
                    return &s[..i];
                }
                _ => {}
            }
        }
        i += 1;
    }
    s
}

fn parse_plain_scalar(s: &str) -> Value {
    match s {
        "" | "null" | "Null" | "NULL" | "~" => Value::Null,
        "true" | "True" | "TRUE" => Value::Bool(true),
        "false" | "False" | "FALSE" => Value::Bool(false),
        _ => {
            if let Ok(i) = s.parse::<i64>() {
                return Value::Number(Number::from(i));
            }
            if let Ok(f) = s.parse::<f64>()
                && f.is_finite()
                && let Some(n) = Number::from_f64(f)
            {
                return Value::Number(n);
            }
            Value::String(s.to_string())
        }
    }
}

fn parse_double_quoted(s: &str) -> Result<(String, &str), YamlError> {
    let bytes = s.as_bytes();
    if bytes.first() != Some(&b'"') {
        return Err(YamlError("expected '\"'".into()));
    }
    let mut out = String::new();
    let mut i = 1;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' {
            return Ok((out, &s[i + 1..]));
        }
        if b == b'\\' {
            i += 1;
            if i >= bytes.len() {
                return Err(YamlError("unterminated escape".into()));
            }
            match bytes[i] {
                b'"' => out.push('"'),
                b'\\' => out.push('\\'),
                b'/' => out.push('/'),
                b'n' => out.push('\n'),
                b'r' => out.push('\r'),
                b't' => out.push('\t'),
                b'b' => out.push('\u{0008}'),
                b'f' => out.push('\u{000C}'),
                b'0' => out.push('\0'),
                b'u' => {
                    let Some(hex_bytes) = bytes.get(i + 1..i + 5) else {
                        return Err(YamlError("short unicode escape".into()));
                    };
                    if !hex_bytes.iter().all(u8::is_ascii_hexdigit) {
                        return Err(YamlError("invalid unicode escape".into()));
                    }
                    let hex = std::str::from_utf8(hex_bytes)
                        .map_err(|_| YamlError("invalid unicode escape".into()))?;
                    let code = u32::from_str_radix(hex, 16)
                        .map_err(|_| YamlError("invalid unicode escape".into()))?;
                    let ch = char::from_u32(code)
                        .ok_or_else(|| YamlError("invalid unicode scalar".into()))?;
                    out.push(ch);
                    i += 5;
                    continue;
                }
                _ => {
                    let ch = s[i..]
                        .chars()
                        .next()
                        .ok_or_else(|| YamlError("unterminated escape".into()))?;
                    out.push(ch);
                    i += ch.len_utf8();
                    continue;
                }
            }
            i += 1;
        } else {
            let ch = s[i..]
                .chars()
                .next()
                .ok_or_else(|| YamlError("unexpected EOF".into()))?;
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    Err(YamlError("unterminated double-quoted string".into()))
}

fn parse_single_quoted(s: &str) -> Result<(String, &str), YamlError> {
    let bytes = s.as_bytes();
    if bytes.first() != Some(&b'\'') {
        return Err(YamlError("expected '\''".into()));
    }
    let mut out = String::new();
    let mut i = 1;
    while i < bytes.len() {
        if bytes[i] == b'\'' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                out.push('\'');
                i += 2;
                continue;
            }
            return Ok((out, &s[i + 1..]));
        }
        let ch = s[i..]
            .chars()
            .next()
            .ok_or_else(|| YamlError("unexpected EOF".into()))?;
        out.push(ch);
        i += ch.len_utf8();
    }
    Err(YamlError("unterminated single-quoted string".into()))
}

fn parse_flow_seq(s: &str) -> Result<(Value, &str), YamlError> {
    let mut rest = s
        .strip_prefix('[')
        .ok_or_else(|| YamlError("expected '['".into()))?
        .trim_start();
    let mut items = Vec::new();
    if let Some(after) = rest.strip_prefix(']') {
        return Ok((Value::Array(items), after));
    }
    loop {
        rest = rest.trim_start();
        if let Some(after) = rest.strip_prefix(']') {
            return Ok((Value::Array(items), after));
        }
        let (val, next) = parse_flow_element(rest)?;
        items.push(val);
        rest = next.trim_start();
        if let Some(after) = rest.strip_prefix(',') {
            rest = after;
        } else if let Some(after) = rest.strip_prefix(']') {
            return Ok((Value::Array(items), after));
        } else {
            return Err(YamlError("unterminated flow sequence".into()));
        }
    }
}

fn parse_flow_map(s: &str) -> Result<(Value, &str), YamlError> {
    let mut rest = s
        .strip_prefix('{')
        .ok_or_else(|| YamlError("expected '{'".into()))?
        .trim_start();
    let mut map = Map::new();
    if let Some(after) = rest.strip_prefix('}') {
        return Ok((Value::Object(map), after));
    }
    loop {
        rest = rest.trim_start();
        if let Some(after) = rest.strip_prefix('}') {
            return Ok((Value::Object(map), after));
        }
        let (key, after_key) = if rest.starts_with('"') {
            parse_double_quoted(rest)?
        } else if rest.starts_with('\'') {
            parse_single_quoted(rest)?
        } else {
            let end = rest
                .find(':')
                .ok_or_else(|| YamlError("expected ':' in flow map".into()))?;
            (rest[..end].trim().to_string(), &rest[end..])
        };
        let after_colon = after_key
            .trim_start()
            .strip_prefix(':')
            .ok_or_else(|| YamlError("expected ':' in flow map".into()))?
            .trim_start();
        let (val, next) = parse_flow_element(after_colon)?;
        map.insert(key, val);
        rest = next.trim_start();
        if let Some(after) = rest.strip_prefix(',') {
            rest = after;
        } else if let Some(after) = rest.strip_prefix('}') {
            return Ok((Value::Object(map), after));
        } else {
            return Err(YamlError("unterminated flow map".into()));
        }
    }
}

fn parse_flow_element(s: &str) -> Result<(Value, &str), YamlError> {
    let s = s.trim_start();
    if s.starts_with('[') {
        return parse_flow_seq(s);
    }
    if s.starts_with('{') {
        return parse_flow_map(s);
    }
    if s.starts_with('"') {
        let (val, rest) = parse_double_quoted(s)?;
        return Ok((Value::String(val), rest));
    }
    if s.starts_with('\'') {
        let (val, rest) = parse_single_quoted(s)?;
        return Ok((Value::String(val), rest));
    }
    let end = s
        .find([',', ']', '}'])
        .ok_or_else(|| YamlError("unterminated flow element".into()))?;
    let token = s[..end].trim();
    if token.is_empty() {
        return Err(YamlError("empty flow element".into()));
    }
    Ok((parse_plain_scalar(token), &s[end..]))
}

#[cfg(test)]
mod carbon_007_m11_regression {
    use super::*;

    #[test]
    fn non_ascii_escapes_do_not_panic() {
        assert!(parse_double_quoted("\"\\u中文\"").is_err());
        let ok = parse_double_quoted("\"\\中x\"").expect("unknown non-ascii escape must not panic");
        assert_eq!(ok.0, "中x");
    }
}
