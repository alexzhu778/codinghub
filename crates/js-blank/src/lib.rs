#![forbid(unsafe_code)]

/// Returns `true` if `c` is an ECMAScript `String.prototype.trim()` whitespace
/// or line terminator character (ECMA-262 WhiteSpace | LineTerminator).
///
/// Explicitly lists all 25 code points instead of relying on `char::is_whitespace()`
/// (which differs on `U+0085` NEXT LINE).
#[inline]
pub fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{0009}' // CHARACTER TABULATION (\t)
            | '\u{000A}' // LINE FEED (\n)
            | '\u{000B}' // LINE TABULATION (\v)
            | '\u{000C}' // FORM FEED (\f)
            | '\u{000D}' // CARRIAGE RETURN (\r)
            | '\u{0020}' // SPACE
            | '\u{00A0}' // NO-BREAK SPACE
            | '\u{1680}' // OGHAM SPACE MARK
            | '\u{2000}' // EN QUAD
            | '\u{2001}' // EM QUAD
            | '\u{2002}' // EN SPACE
            | '\u{2003}' // EM SPACE
            | '\u{2004}' // THREE-PER-EM SPACE
            | '\u{2005}' // FOUR-PER-EM SPACE
            | '\u{2006}' // SIX-PER-EM SPACE
            | '\u{2007}' // FIGURE SPACE
            | '\u{2008}' // PUNCTUATION SPACE
            | '\u{2009}' // THIN SPACE
            | '\u{200A}' // HAIR SPACE
            | '\u{2028}' // LINE SEPARATOR
            | '\u{2029}' // PARAGRAPH SEPARATOR
            | '\u{202F}' // NARROW NO-BREAK SPACE
            | '\u{205F}' // MEDIUM MATHEMATICAL SPACE
            | '\u{3000}' // IDEOGRAPHIC SPACE
            | '\u{FEFF}' // ZERO WIDTH NO-BREAK SPACE (BOM)
    )
}

/// Returns `true` if and only if JavaScript `s.trim() === ""`.
pub fn is_js_blank(s: &str) -> bool {
    s.chars().all(is_js_whitespace)
}

/// Equivalent to JavaScript `s.trim()`.
#[inline]
pub fn js_trim(s: &str) -> &str {
    s.trim_matches(is_js_whitespace)
}

/// Equivalent to JavaScript `s.trimStart()`.
#[inline]
pub fn js_trim_start(s: &str) -> &str {
    s.trim_start_matches(is_js_whitespace)
}

/// Equivalent to JavaScript `s.trimEnd()`.
#[inline]
pub fn js_trim_end(s: &str) -> &str {
    s.trim_end_matches(is_js_whitespace)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_JS_WHITESPACE: [char; 25] = [
        '\u{0009}', '\u{000A}', '\u{000B}', '\u{000C}', '\u{000D}', '\u{0020}', '\u{00A0}',
        '\u{1680}', '\u{2000}', '\u{2001}', '\u{2002}', '\u{2003}', '\u{2004}', '\u{2005}',
        '\u{2006}', '\u{2007}', '\u{2008}', '\u{2009}', '\u{200A}', '\u{2028}', '\u{2029}',
        '\u{202F}', '\u{205F}', '\u{3000}', '\u{FEFF}',
    ];

    #[test]
    fn empty_string_is_blank() {
        assert!(is_js_blank(""));
    }

    #[test]
    fn ascii_spaces_are_blank() {
        assert!(is_js_blank(" "));
        assert!(is_js_blank("   \t\r\n\u{000B}\u{000C}  "));
    }

    #[test]
    fn unicode_js_whitespace_chars_are_blank() {
        assert!(is_js_blank("\u{00A0}"));
        assert!(is_js_blank("\u{FEFF}"));
        assert!(is_js_blank("\u{2028}"));
        assert!(is_js_blank("\u{00A0}\u{FEFF}\u{2028}\u{3000}"));

        for ch in ALL_JS_WHITESPACE {
            let s = ch.to_string();
            assert!(
                is_js_blank(&s),
                "expected U+{:04X} to be JS blank",
                ch as u32
            );
        }
    }

    #[test]
    fn u0085_and_u200b_are_not_blank() {
        assert!(!is_js_blank("\u{0085}"));
        assert!(!is_js_blank(" \u{0085} "));
        assert!(!is_js_blank("\u{200B}"));
        assert!(!is_js_blank("\u{FEFF}\u{200B}\u{00A0}"));
    }

    #[test]
    fn strings_with_normal_text_are_not_blank() {
        assert!(!is_js_blank("a"));
        assert!(!is_js_blank(" hello "));
        assert!(!is_js_blank("\u{00A0}\u{FEFF}hello\u{2028}"));
        assert!(!is_js_blank("  你好  "));
    }
}
