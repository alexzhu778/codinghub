//! Lightweight Unicode NFC normalization and locale-aware string comparison
//! for `files.rs` (zero external crate dependencies).
//!
//! Handles:
//! - Hangul Jamo composition (`U+1100..=U+1112`, `U+1161..=U+1175`, `U+11A8..=U+11C2` -> `U+AC00..=U+D7A3`)
//! - Common Latin/diacritic combining sequences (e.g. macOS NFD filenames such as `café`, `ünïcode`, `ée`)

use std::cmp::Ordering;

const S_BASE: u32 = 0xAC00;
const L_BASE: u32 = 0x1100;
const V_BASE: u32 = 0x1161;
const T_BASE: u32 = 0x11A7;
const L_COUNT: u32 = 19;
const V_COUNT: u32 = 21;
const T_COUNT: u32 = 28;
const N_COUNT: u32 = V_COUNT * T_COUNT; // 588
const S_COUNT: u32 = L_COUNT * N_COUNT; // 11172

/// Compose a base character and a single combining mark into its NFC precomposed form, if any.
fn compose_pair(base: char, comb: char) -> Option<char> {
    let b = base as u32;
    let c = comb as u32;

    // Hangul L + V -> LV syllable
    if (L_BASE..L_BASE + L_COUNT).contains(&b) && (V_BASE..V_BASE + V_COUNT).contains(&c) {
        let l_idx = b - L_BASE;
        let v_idx = c - V_BASE;
        return char::from_u32(S_BASE + (l_idx * V_COUNT + v_idx) * T_COUNT);
    }

    // Hangul LV + T -> LVT syllable
    if (S_BASE..S_BASE + S_COUNT).contains(&b)
        && (b - S_BASE).is_multiple_of(T_COUNT)
        && (T_BASE + 1..T_BASE + T_COUNT).contains(&c)
    {
        return char::from_u32(b + (c - T_BASE));
    }

    // Common Latin-1 / Latin Extended-A combining sequences (acute, grave, circumflex, tilde, diaeresis, ring, cedilla, macron, caron, breve)
    match (base, comb) {
        ('A', '\u{0300}') => Some('\u{00C0}'), // À
        ('A', '\u{0301}') => Some('\u{00C1}'), // Á
        ('A', '\u{0302}') => Some('\u{00C2}'), // Â
        ('A', '\u{0303}') => Some('\u{00C3}'), // Ã
        ('A', '\u{0308}') => Some('\u{00C4}'), // Ä
        ('A', '\u{030A}') => Some('\u{00C5}'), // Å
        ('C', '\u{0327}') => Some('\u{00C7}'), // Ç
        ('E', '\u{0300}') => Some('\u{00C8}'), // È
        ('E', '\u{0301}') => Some('\u{00C9}'), // É
        ('E', '\u{0302}') => Some('\u{00CA}'), // Ê
        ('E', '\u{0308}') => Some('\u{00CB}'), // Ë
        ('I', '\u{0300}') => Some('\u{00CC}'), // Ì
        ('I', '\u{0301}') => Some('\u{00CD}'), // Í
        ('I', '\u{0302}') => Some('\u{00CE}'), // Î
        ('I', '\u{0308}') => Some('\u{00CF}'), // Ï
        ('N', '\u{0303}') => Some('\u{00D1}'), // Ñ
        ('O', '\u{0300}') => Some('\u{00D2}'), // Ò
        ('O', '\u{0301}') => Some('\u{00D3}'), // Ó
        ('O', '\u{0302}') => Some('\u{00D4}'), // Ô
        ('O', '\u{0303}') => Some('\u{00D5}'), // Õ
        ('O', '\u{0308}') => Some('\u{00D6}'), // Ö
        ('U', '\u{0300}') => Some('\u{00D9}'), // Ù
        ('U', '\u{0301}') => Some('\u{00DA}'), // Ú
        ('U', '\u{0302}') => Some('\u{00DB}'), // Û
        ('U', '\u{0308}') => Some('\u{00DC}'), // Ü
        ('Y', '\u{0301}') => Some('\u{00DD}'), // Ý
        ('a', '\u{0300}') => Some('\u{00E0}'), // à
        ('a', '\u{0301}') => Some('\u{00E1}'), // á
        ('a', '\u{0302}') => Some('\u{00E2}'), // â
        ('a', '\u{0303}') => Some('\u{00E3}'), // ã
        ('a', '\u{0308}') => Some('\u{00E4}'), // ä
        ('a', '\u{030A}') => Some('\u{00E5}'), // å
        ('c', '\u{0327}') => Some('\u{00E7}'), // ç
        ('e', '\u{0300}') => Some('\u{00E8}'), // è
        ('e', '\u{0301}') => Some('\u{00E9}'), // é
        ('e', '\u{0302}') => Some('\u{00EA}'), // ê
        ('e', '\u{0308}') => Some('\u{00EB}'), // ë
        ('i', '\u{0300}') => Some('\u{00EC}'), // ì
        ('i', '\u{0301}') => Some('\u{00ED}'), // í
        ('i', '\u{0302}') => Some('\u{00EE}'), // î
        ('i', '\u{0308}') => Some('\u{00EF}'), // ï
        ('n', '\u{0303}') => Some('\u{00F1}'), // ñ
        ('o', '\u{0300}') => Some('\u{00F2}'), // ò
        ('o', '\u{0301}') => Some('\u{00F3}'), // ó
        ('o', '\u{0302}') => Some('\u{00F4}'), // ô
        ('o', '\u{0303}') => Some('\u{00F5}'), // õ
        ('o', '\u{0308}') => Some('\u{00F6}'), // ö
        ('u', '\u{0300}') => Some('\u{00F9}'), // ù
        ('u', '\u{0301}') => Some('\u{00FA}'), // ú
        ('u', '\u{0302}') => Some('\u{00FB}'), // û
        ('u', '\u{0308}') => Some('\u{00FC}'), // ü
        ('y', '\u{0301}') => Some('\u{00FD}'), // ý
        ('y', '\u{0308}') => Some('\u{00FF}'), // ÿ
        ('A', '\u{0304}') => Some('\u{0100}'), // Ā
        ('a', '\u{0304}') => Some('\u{0101}'), // ā
        ('E', '\u{0304}') => Some('\u{0112}'), // Ē
        ('e', '\u{0304}') => Some('\u{0113}'), // ē
        ('I', '\u{0304}') => Some('\u{012A}'), // Ī
        ('i', '\u{0304}') => Some('\u{012B}'), // ī
        ('O', '\u{0304}') => Some('\u{014C}'), // Ō
        ('o', '\u{0304}') => Some('\u{014D}'), // ō
        ('U', '\u{0304}') => Some('\u{016A}'), // Ū
        ('u', '\u{0304}') => Some('\u{016B}'), // ū
        ('C', '\u{0301}') => Some('\u{0106}'), // Ć
        ('c', '\u{0301}') => Some('\u{0107}'), // ć
        ('C', '\u{030C}') => Some('\u{010C}'), // Č
        ('c', '\u{030C}') => Some('\u{010D}'), // č
        ('S', '\u{030C}') => Some('\u{0160}'), // Š
        ('s', '\u{030C}') => Some('\u{0161}'), // š
        ('Z', '\u{030C}') => Some('\u{017D}'), // Ž
        ('z', '\u{030C}') => Some('\u{017E}'), // ž
        _ => None,
    }
}

/// Normalize a string to NFC (canonical composition for Hangul Jamo and common Latin diacritics).
#[must_use]
pub(crate) fn normalize_nfc(input: &str) -> String {
    if input.is_ascii() {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut prev: Option<char> = None;
    for ch in input.chars() {
        if let Some(p) = prev {
            if let Some(composed) = compose_pair(p, ch) {
                prev = Some(composed);
                continue;
            }
            out.push(p);
        }
        prev = Some(ch);
    }
    if let Some(p) = prev {
        out.push(p);
    }
    out
}

/// Compare two strings in JavaScript `Array.prototype.sort()` default order (UTF-16 code units).
#[must_use]
pub(crate) fn cmp_utf16(a: &str, b: &str) -> Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/// Primary collation key for `localeCompare` approximation matching ICU en-US/root defaults:
/// strips common Latin diacritics and folds case for primary comparison, then breaks ties by
/// diacritic/NFC, then lowercase before uppercase.
fn base_char(c: char) -> char {
    match c {
        'à'..='å' | 'ā' => 'a',
        'À'..='Å' | 'Ā' => 'a',
        'ç' | 'ć' | 'č' | 'Ç' | 'Ć' | 'Č' => 'c',
        'è'..='ë' | 'ē' | 'È'..='Ë' | 'Ē' => 'e',
        'ì'..='ï' | 'ī' | 'Ì'..='Ï' | 'Ī' => 'i',
        'ñ' | 'Ñ' => 'n',
        'ò'..='ö' | 'ō' | 'Ò'..='Ö' | 'Ō' => 'o',
        'š' | 'Š' | 'ß' => 's',
        'ù'..='ü' | 'ū' | 'Ù'..='Ü' | 'Ū' => 'u',
        'ý' | 'ÿ' | 'Ý' => 'y',
        'ž' | 'Ž' => 'z',
        other => other.to_ascii_lowercase(),
    }
}

fn char_group(c: char) -> u8 {
    if c.is_ascii_alphabetic() || matches!(c, '\u{00C0}'..='\u{017F}') {
        2 // Latin letters
    } else if c.is_ascii_digit() {
        1 // Digits
    } else if (c as u32) < 0x0080 || (c as u32) >= 0x1F000 {
        0 // Punctuation, symbols, emoji
    } else {
        3 // Non-Latin scripts (Hangul, CJK, etc.)
    }
}

/// Locale-aware comparison approximating JavaScript `a.localeCompare(b)` in standard ICU root/en-US locale.
#[must_use]
pub(crate) fn locale_compare(a: &str, b: &str) -> Ordering {
    if a == b {
        return Ordering::Equal;
    }
    let na = normalize_nfc(a);
    let nb = normalize_nfc(b);
    let mut ca = na.chars();
    let mut cb = nb.chars();
    loop {
        match (ca.next(), cb.next()) {
            (None, None) => break,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) => {
                if x == y {
                    continue;
                }
                let gx = char_group(x);
                let gy = char_group(y);
                if gx != gy {
                    return gx.cmp(&gy);
                }
                let bx = base_char(x);
                let by = base_char(y);
                if bx != by {
                    return bx.cmp(&by);
                }
            }
        }
    }
    // Secondary/tertiary tie-break: lowercase before uppercase, then code point
    for (x, y) in na.chars().zip(nb.chars()) {
        if x != y {
            let xl = x.is_lowercase();
            let yl = y.is_lowercase();
            if xl != yl {
                return if xl {
                    Ordering::Less
                } else {
                    Ordering::Greater
                };
            }
            return x.cmp(&y);
        }
    }
    cmp_utf16(a, b)
}
