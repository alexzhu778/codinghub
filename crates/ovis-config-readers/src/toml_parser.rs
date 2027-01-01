//! Minimal, spec-compliant TOML 1.0 parser producing `serde_json::Value`.
//!
//! Designed for parsing herdr `config.toml` documents without external TOML crates.

use serde_json::{Map, Number, Value};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TomlError {
    pub message: String,
    pub pos: usize,
}

impl std::fmt::Display for TomlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "TOML parse error at byte {}: {}", self.pos, self.message)
    }
}

impl std::error::Error for TomlError {}

pub fn parse_toml(input: &str) -> Result<Value, TomlError> {
    let mut parser = Parser::new(input);
    parser.parse_document()
}

struct Parser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
        }
    }

    fn err(&self, msg: impl Into<String>) -> TomlError {
        TomlError {
            message: msg.into(),
            pos: self.pos,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<u8> {
        self.bytes.get(self.pos + offset).copied()
    }

    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if b == b' ' || b == b'\t' {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn skip_ws_and_comments(&mut self) {
        loop {
            self.skip_ws();
            match self.peek() {
                Some(b'#') => {
                    while let Some(b) = self.peek() {
                        self.pos += 1;
                        if b == b'\n' {
                            break;
                        }
                    }
                }
                Some(b'\n') => {
                    self.pos += 1;
                }
                Some(b'\r') if self.peek_at(1) == Some(b'\n') => {
                    self.pos += 2;
                }
                _ => break,
            }
        }
    }

    fn expect_line_end(&mut self) -> Result<(), TomlError> {
        self.skip_ws();
        match self.peek() {
            None => Ok(()),
            Some(b'#') => {
                while let Some(b) = self.peek() {
                    self.pos += 1;
                    if b == b'\n' {
                        break;
                    }
                }
                Ok(())
            }
            Some(b'\n') => {
                self.pos += 1;
                Ok(())
            }
            Some(b'\r') if self.peek_at(1) == Some(b'\n') => {
                self.pos += 2;
                Ok(())
            }
            Some(b) => Err(self.err(format!("unexpected byte 0x{b:02x} at end of line"))),
        }
    }

    fn parse_document(&mut self) -> Result<Value, TomlError> {
        let mut root = Map::new();
        let mut current_table: Vec<String> = Vec::new();
        let mut defined_tables: std::collections::HashSet<Vec<String>> =
            std::collections::HashSet::new();
        let mut array_tables: std::collections::HashSet<Vec<String>> =
            std::collections::HashSet::new();

        loop {
            self.skip_ws_and_comments();
            let Some(b) = self.peek() else {
                break;
            };

            if b == b'[' {
                if self.peek_at(1) == Some(b'[') {
                    // Array of tables: [[a.b]]
                    self.pos += 2;
                    let key_path = self.parse_key_path()?;
                    self.skip_ws();
                    if !self.rest().starts_with("]]") {
                        return Err(self.err("expected ']]' closing array table header"));
                    }
                    self.pos += 2;
                    self.expect_line_end()?;

                    if defined_tables.contains(&key_path) && !array_tables.contains(&key_path) {
                        return Err(self.err("cannot redefine standard table as array of tables"));
                    }
                    array_tables.insert(key_path.clone());
                    push_array_table(&mut root, &key_path, self.pos)?;
                    current_table = key_path;
                } else {
                    // Standard table: [a.b]
                    self.pos += 1;
                    let key_path = self.parse_key_path()?;
                    self.skip_ws();
                    if self.peek() != Some(b']') {
                        return Err(self.err("expected ']' closing table header"));
                    }
                    self.pos += 1;
                    self.expect_line_end()?;

                    if defined_tables.contains(&key_path) || array_tables.contains(&key_path) {
                        return Err(self.err("duplicate table definition"));
                    }
                    defined_tables.insert(key_path.clone());
                    ensure_table_path(&mut root, &key_path, self.pos)?;
                    current_table = key_path;
                }
            } else {
                let key_path = self.parse_key_path()?;
                self.skip_ws();
                if self.peek() != Some(b'=') {
                    return Err(self.err("expected '=' after key"));
                }
                self.pos += 1;
                self.skip_ws();
                let value = self.parse_value()?;
                self.expect_line_end()?;

                let target = navigate_to_current_table(&mut root, &current_table, self.pos)?;
                insert_key_path(target, &key_path, value, self.pos)?;
            }
        }

        Ok(Value::Object(root))
    }

    fn parse_key_path(&mut self) -> Result<Vec<String>, TomlError> {
        let mut parts = Vec::new();
        loop {
            self.skip_ws();
            let part = self.parse_single_key()?;
            parts.push(part);
            self.skip_ws();
            if self.peek() == Some(b'.') {
                self.pos += 1;
            } else {
                break;
            }
        }
        Ok(parts)
    }

    fn parse_single_key(&mut self) -> Result<String, TomlError> {
        match self.peek() {
            Some(b'"') => self.parse_basic_string(),
            Some(b'\'') => self.parse_literal_string(),
            Some(b) if is_bare_key_byte(b) => {
                let start = self.pos;
                while let Some(ch) = self.peek() {
                    if is_bare_key_byte(ch) {
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
                Ok(self.src[start..self.pos].to_string())
            }
            _ => Err(self.err("expected key")),
        }
    }

    fn parse_value(&mut self) -> Result<Value, TomlError> {
        match self.peek() {
            Some(b'"') => {
                if self.rest().starts_with("\"\"\"") {
                    self.parse_multiline_basic_string().map(Value::String)
                } else {
                    self.parse_basic_string().map(Value::String)
                }
            }
            Some(b'\'') => {
                if self.rest().starts_with("'''") {
                    self.parse_multiline_literal_string().map(Value::String)
                } else {
                    self.parse_literal_string().map(Value::String)
                }
            }
            Some(b'[') => self.parse_array(),
            Some(b'{') => self.parse_inline_table(),
            Some(b't') if self.rest().starts_with("true") && is_val_delim(self.peek_at(4)) => {
                self.pos += 4;
                Ok(Value::Bool(true))
            }
            Some(b'f') if self.rest().starts_with("false") && is_val_delim(self.peek_at(5)) => {
                self.pos += 5;
                Ok(Value::Bool(false))
            }
            Some(_) => self.parse_number_or_datetime(),
            None => Err(self.err("unexpected end of input while parsing value")),
        }
    }

    fn parse_basic_string(&mut self) -> Result<String, TomlError> {
        if self.peek() != Some(b'"') {
            return Err(self.err("expected '\"'"));
        }
        self.pos += 1;
        let mut out = String::new();
        while let Some(ch) = self.rest().chars().next() {
            match ch {
                '"' => {
                    self.pos += 1;
                    return Ok(out);
                }
                '\\' => {
                    self.pos += 1;
                    out.push(self.parse_escape()?);
                }
                '\n' | '\r' => {
                    return Err(self.err("unescaped newline in basic string"));
                }
                c => {
                    self.pos += c.len_utf8();
                    out.push(c);
                }
            }
        }
        Err(self.err("unterminated basic string"))
    }

    fn parse_multiline_basic_string(&mut self) -> Result<String, TomlError> {
        if !self.rest().starts_with("\"\"\"") {
            return Err(self.err("expected '\"\"\"'"));
        }
        self.pos += 3;
        // Trim immediate newline after opening delimiter.
        if self.peek() == Some(b'\n') {
            self.pos += 1;
        } else if self.peek() == Some(b'\r') && self.peek_at(1) == Some(b'\n') {
            self.pos += 2;
        }

        let mut out = String::new();
        while let Some(ch) = self.rest().chars().next() {
            if ch == '"' && self.rest().starts_with("\"\"\"") {
                // Count consecutive quotes (3, 4, or 5 valid; >= 6 invalid in TOML 1.0).
                let mut count = 0;
                while self.peek_at(count) == Some(b'"') {
                    count += 1;
                }
                if count > 5 {
                    return Err(self.err("too many consecutive quotes in multiline basic string"));
                }
                for _ in 0..(count - 3) {
                    out.push('"');
                }
                self.pos += count;
                return Ok(out);
            }
            if ch == '\\' {
                self.pos += 1;
                // Line-ending backslash trims following whitespace and newlines.
                let mut look = 0;
                while let Some(b) = self.peek_at(look) {
                    if b == b' ' || b == b'\t' {
                        look += 1;
                    } else {
                        break;
                    }
                }
                if self.peek_at(look) == Some(b'\n')
                    || (self.peek_at(look) == Some(b'\r') && self.peek_at(look + 1) == Some(b'\n'))
                {
                    self.pos += look;
                    while let Some(b) = self.peek() {
                        if b == b' ' || b == b'\t' || b == b'\n' || b == b'\r' {
                            self.pos += 1;
                        } else {
                            break;
                        }
                    }
                } else {
                    out.push(self.parse_escape()?);
                }
            } else if ch == '\r' && self.peek_at(1) == Some(b'\n') {
                // Normalize CRLF to LF inside multiline strings (matches Bun.TOML.parse).
                self.pos += 2;
                out.push('\n');
            } else {
                self.pos += ch.len_utf8();
                out.push(ch);
            }
        }
        Err(self.err("unterminated multiline basic string"))
    }

    fn parse_escape(&mut self) -> Result<char, TomlError> {
        let Some(b) = self.peek() else {
            return Err(self.err("unterminated escape sequence"));
        };
        self.pos += 1;
        match b {
            b'b' => Ok('\u{0008}'),
            b't' => Ok('\t'),
            b'n' => Ok('\n'),
            b'f' => Ok('\u{000C}'),
            b'r' => Ok('\r'),
            b'"' => Ok('"'),
            b'\\' => Ok('\\'),
            b'u' => self.parse_unicode_escape(4),
            b'U' => self.parse_unicode_escape(8),
            other => Err(self.err(format!("invalid escape \\{}", other as char))),
        }
    }

    fn parse_unicode_escape(&mut self, len: usize) -> Result<char, TomlError> {
        let Some(hex_bytes) = self.bytes.get(self.pos..self.pos + len) else {
            return Err(self.err("truncated unicode escape"));
        };
        if !hex_bytes.iter().all(u8::is_ascii_hexdigit) {
            return Err(self.err("invalid hex in unicode escape"));
        }
        let hex = std::str::from_utf8(hex_bytes)
            .map_err(|_| self.err("invalid hex in unicode escape"))?;
        let code =
            u32::from_str_radix(hex, 16).map_err(|_| self.err("invalid hex in unicode escape"))?;
        self.pos += len;
        char::from_u32(code).ok_or_else(|| self.err("invalid unicode scalar value"))
    }

    fn parse_literal_string(&mut self) -> Result<String, TomlError> {
        if self.peek() != Some(b'\'') {
            return Err(self.err("expected '\''"));
        }
        self.pos += 1;
        let start = self.pos;
        while let Some(b) = self.peek() {
            if b == b'\'' {
                let s = self.src[start..self.pos].to_string();
                self.pos += 1;
                return Ok(s);
            }
            if b == b'\n' || b == b'\r' {
                return Err(self.err("newline in literal string"));
            }
            self.pos += 1;
        }
        Err(self.err("unterminated literal string"))
    }

    fn parse_multiline_literal_string(&mut self) -> Result<String, TomlError> {
        if !self.rest().starts_with("'''") {
            return Err(self.err("expected '''"));
        }
        self.pos += 3;
        if self.peek() == Some(b'\n') {
            self.pos += 1;
        } else if self.peek() == Some(b'\r') && self.peek_at(1) == Some(b'\n') {
            self.pos += 2;
        }

        let mut out = String::new();
        while let Some(ch) = self.rest().chars().next() {
            if ch == '\'' && self.rest().starts_with("'''") {
                let mut count = 0;
                while self.peek_at(count) == Some(b'\'') {
                    count += 1;
                }
                if count > 5 {
                    return Err(self.err("too many consecutive quotes in multiline literal string"));
                }
                for _ in 0..(count - 3) {
                    out.push('\'');
                }
                self.pos += count;
                return Ok(out);
            }
            if ch == '\r' && self.peek_at(1) == Some(b'\n') {
                self.pos += 2;
                out.push('\n');
            } else {
                self.pos += ch.len_utf8();
                out.push(ch);
            }
        }
        Err(self.err("unterminated multiline literal string"))
    }

    fn parse_array(&mut self) -> Result<Value, TomlError> {
        self.pos += 1; // '['
        let mut items = Vec::new();
        loop {
            self.skip_ws_and_comments();
            if self.peek() == Some(b']') {
                self.pos += 1;
                return Ok(Value::Array(items));
            }
            let val = self.parse_value()?;
            items.push(val);
            self.skip_ws_and_comments();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b']') => {
                    self.pos += 1;
                    return Ok(Value::Array(items));
                }
                _ => return Err(self.err("expected ',' or ']' in array")),
            }
        }
    }

    fn parse_inline_table(&mut self) -> Result<Value, TomlError> {
        self.pos += 1; // '{'
        let mut map = Map::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(Value::Object(map));
        }
        loop {
            self.skip_ws();
            let key_path = self.parse_key_path()?;
            self.skip_ws();
            if self.peek() != Some(b'=') {
                return Err(self.err("expected '=' in inline table"));
            }
            self.pos += 1;
            self.skip_ws();
            let value = self.parse_value()?;
            insert_key_path(&mut map, &key_path, value, self.pos)?;
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(Value::Object(map));
                }
                _ => return Err(self.err("expected ',' or '}' in inline table")),
            }
        }
    }

    fn parse_number_or_datetime(&mut self) -> Result<Value, TomlError> {
        let start = self.pos;
        while let Some(b) = self.peek() {
            if is_val_delim(Some(b)) {
                break;
            }
            self.pos += 1;
        }
        let raw = &self.src[start..self.pos];
        if raw.is_empty() {
            return Err(self.err("empty value"));
        }

        // Special float literals (inf / nan) -> represent as null or fail?
        // In TOML they are valid floats; JSON cannot represent non-finite f64, so store as string/null
        // (token_rule rejects non-finite numbers anyway).
        if matches!(raw, "inf" | "+inf" | "-inf" | "nan" | "+nan" | "-nan") {
            return Ok(Value::Null);
        }

        // Prefixed integers: 0x, 0o, 0b
        if let Some(hex) = raw.strip_prefix("0x") {
            let cleaned = strip_underscores(hex, self.pos)?;
            let n =
                i64::from_str_radix(&cleaned, 16).map_err(|_| self.err("invalid hex integer"))?;
            return Ok(Value::Number(Number::from(n)));
        }
        if let Some(oct) = raw.strip_prefix("0o") {
            let cleaned = strip_underscores(oct, self.pos)?;
            let n =
                i64::from_str_radix(&cleaned, 8).map_err(|_| self.err("invalid octal integer"))?;
            return Ok(Value::Number(Number::from(n)));
        }
        if let Some(bin) = raw.strip_prefix("0b") {
            let cleaned = strip_underscores(bin, self.pos)?;
            let n =
                i64::from_str_radix(&cleaned, 2).map_err(|_| self.err("invalid binary integer"))?;
            return Ok(Value::Number(Number::from(n)));
        }

        // Decimal float vs integer
        let is_float = raw.contains('.') || raw.contains('e') || raw.contains('E');
        let cleaned = strip_underscores(raw, self.pos)?;
        if !is_float && let Ok(n) = cleaned.parse::<i64>() {
            return Ok(Value::Number(Number::from(n)));
        }
        if is_float
            && let Ok(f) = cleaned.parse::<f64>()
            && f.is_finite()
            && let Some(num) = Number::from_f64(f)
        {
            return Ok(Value::Number(num));
        }

        // Fallback: ISO-8601 date/time literal (e.g. 2024-01-01 or 2024-01-01T00:00:00Z)
        if looks_like_datetime(raw) {
            return Ok(Value::String(raw.to_string()));
        }

        Err(self.err(format!("invalid value '{raw}'")))
    }
}

fn is_bare_key_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn is_val_delim(b: Option<u8>) -> bool {
    matches!(
        b,
        None | Some(b' ' | b'\t' | b'\n' | b'\r' | b'#' | b',' | b']' | b'}')
    )
}

fn strip_underscores(s: &str, pos: usize) -> Result<String, TomlError> {
    if s.starts_with('_') || s.ends_with('_') || s.contains("__") {
        return Err(TomlError {
            message: format!("invalid underscore placement in '{s}'"),
            pos,
        });
    }
    Ok(s.replace('_', ""))
}

fn looks_like_datetime(s: &str) -> bool {
    let bytes = s.as_bytes();
    (bytes.len() >= 10
        && bytes[0..4].iter().all(u8::is_ascii_digit)
        && bytes[4] == b'-'
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[7] == b'-'
        && bytes[8..10].iter().all(u8::is_ascii_digit))
        || (bytes.len() >= 8
            && bytes[0..2].iter().all(u8::is_ascii_digit)
            && bytes[2] == b':'
            && bytes[3..5].iter().all(u8::is_ascii_digit)
            && bytes[5] == b':'
            && bytes[6..8].iter().all(u8::is_ascii_digit))
}

fn ensure_table_path(
    root: &mut Map<String, Value>,
    path: &[String],
    pos: usize,
) -> Result<(), TomlError> {
    let mut cur = root;
    for key in path {
        let entry = cur
            .entry(key.clone())
            .or_insert_with(|| Value::Object(Map::new()));
        cur = match entry {
            Value::Object(map) => map,
            Value::Array(arr) => match arr.last_mut() {
                Some(Value::Object(map)) => map,
                _ => {
                    return Err(TomlError {
                        message: format!("expected table at '{key}'"),
                        pos,
                    });
                }
            },
            _ => {
                return Err(TomlError {
                    message: format!("key '{key}' is not a table"),
                    pos,
                });
            }
        };
    }
    Ok(())
}

fn push_array_table(
    root: &mut Map<String, Value>,
    path: &[String],
    pos: usize,
) -> Result<(), TomlError> {
    let Some((last, parents)) = path.split_last() else {
        return Err(TomlError {
            message: "empty array table path".to_string(),
            pos,
        });
    };
    let mut cur = root;
    for key in parents {
        let entry = cur
            .entry(key.clone())
            .or_insert_with(|| Value::Object(Map::new()));
        cur = match entry {
            Value::Object(map) => map,
            Value::Array(arr) => match arr.last_mut() {
                Some(Value::Object(map)) => map,
                _ => {
                    return Err(TomlError {
                        message: format!("expected table at '{key}'"),
                        pos,
                    });
                }
            },
            _ => {
                return Err(TomlError {
                    message: format!("key '{key}' is not a table"),
                    pos,
                });
            }
        };
    }
    let entry = cur
        .entry(last.clone())
        .or_insert_with(|| Value::Array(Vec::new()));
    match entry {
        Value::Array(arr) => {
            arr.push(Value::Object(Map::new()));
            Ok(())
        }
        _ => Err(TomlError {
            message: format!("key '{last}' is not an array of tables"),
            pos,
        }),
    }
}

fn navigate_to_current_table<'a>(
    root: &'a mut Map<String, Value>,
    path: &[String],
    pos: usize,
) -> Result<&'a mut Map<String, Value>, TomlError> {
    let mut cur = root;
    for key in path {
        let entry = cur.get_mut(key).ok_or_else(|| TomlError {
            message: format!("missing table '{key}'"),
            pos,
        })?;
        cur = match entry {
            Value::Object(map) => map,
            Value::Array(arr) => match arr.last_mut() {
                Some(Value::Object(map)) => map,
                _ => {
                    return Err(TomlError {
                        message: format!("expected table array element at '{key}'"),
                        pos,
                    });
                }
            },
            _ => {
                return Err(TomlError {
                    message: format!("key '{key}' is not a table"),
                    pos,
                });
            }
        };
    }
    Ok(cur)
}

fn insert_key_path(
    target: &mut Map<String, Value>,
    path: &[String],
    value: Value,
    pos: usize,
) -> Result<(), TomlError> {
    let Some((last, parents)) = path.split_last() else {
        return Err(TomlError {
            message: "empty key path".to_string(),
            pos,
        });
    };
    let mut cur = target;
    for key in parents {
        let entry = cur
            .entry(key.clone())
            .or_insert_with(|| Value::Object(Map::new()));
        cur = match entry {
            Value::Object(map) => map,
            _ => {
                return Err(TomlError {
                    message: format!("cannot traverse non-table key '{key}'"),
                    pos,
                });
            }
        };
    }
    if cur.contains_key(last) {
        return Err(TomlError {
            message: format!("duplicate key '{last}'"),
            pos,
        });
    }
    cur.insert(last.clone(), value);
    Ok(())
}

#[cfg(test)]
mod carbon_007_m11_regression {
    use super::*;

    #[test]
    fn non_ascii_unicode_escape_does_not_panic() {
        assert!(parse_toml("a = \"\\u中文\"").is_err());
        assert!(parse_toml("a = \"\\U中文中文\"").is_err());
    }
}
