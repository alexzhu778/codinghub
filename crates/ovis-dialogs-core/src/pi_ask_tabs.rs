use std::sync::OnceLock;

use regex::Regex;

use crate::shared::{InteractivePromptStep, byte_to_utf16_index, cached_regex, strip_ansi};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiAskTabs {
    pub steps: Vec<InteractivePromptStep>,
    pub index: Option<usize>,
    pub identity: String,
}

struct MatchedTab {
    mark: char,
    label: String,
    utf16_index: usize,
}

/// Matches `/ ([□■]) (.*?) (?=  (?:[□■]|✓))/g` without lookahead.
fn match_tabs(plain: &str) -> Vec<MatchedTab> {
    let mut tabs = Vec::new();
    let bytes = plain.as_bytes();
    let mut pos = 0usize;

    while pos < bytes.len() {
        let rest = &plain[pos..];
        let Some(first_space_rel) = rest.find(' ') else {
            break;
        };
        let start = pos + first_space_rel;
        let after_space = &plain[start + 1..];
        let mut chars = after_space.chars();
        let Some(mark) = chars.next() else {
            break;
        };
        if (mark == '□' || mark == '■') && chars.next() == Some(' ') {
            let label_start = start + 1 + mark.len_utf8() + 1;
            let search_slice = &plain[label_start..];
            // Find earliest "   □", "   ■", or "   ✓" (1 consumed space + 2 lookahead spaces)
            // without crossing a newline (`.` in JS regex does not match `\n` or `\r`).
            let line_end = search_slice
                .find(['\n', '\r'])
                .unwrap_or(search_slice.len());
            let line_slice = &search_slice[..line_end];
            let mut found_end: Option<usize> = None;
            let mut scan = 0usize;
            while scan < line_slice.len() {
                let Some(rel) = line_slice[scan..].find("   ") else {
                    break;
                };
                let cand = scan + rel;
                let after_three = &line_slice[cand + 3..];
                if after_three.starts_with('□')
                    || after_three.starts_with('■')
                    || after_three.starts_with('✓')
                {
                    found_end = Some(cand);
                    break;
                }
                scan = cand + 1;
            }
            if let Some(rel_end) = found_end {
                let label = line_slice[..rel_end].to_string();
                let utf16_index = byte_to_utf16_index(plain, start);
                tabs.push(MatchedTab {
                    mark,
                    label,
                    utf16_index,
                });
                // Consume through the 1 space after label; lookahead `  (?:[□■]|✓)` is NOT consumed.
                pos = label_start + rel_end + 1;
                continue;
            }
        }
        pos = start + 1;
    }

    tabs
}

/// Colored themes mark the active background; system uses neutral text versus dim/green inactive tabs.
pub fn pi_ask_tabs(raw: &str) -> Option<PiAskTabs> {
    let plain = strip_ansi(raw);
    let tabs = match_tabs(&plain);
    if tabs.len() < 2 || tabs.len() > 4 || tabs.iter().any(|t| t.label.trim().is_empty()) {
        return None;
    }

    let mut expected = String::from(" ← ");
    for tab in &tabs {
        expected.push(' ');
        expected.push(tab.mark);
        expected.push(' ');
        expected.push_str(&tab.label);
        expected.push_str("  ");
    }
    expected.push_str(" ✓ Submit  →");
    if plain.trim() != expected.trim() {
        return None;
    }

    let submit_pos = plain
        .find("✓ Submit")
        .map(|b| byte_to_utf16_index(&plain, b))?;
    let mut markers: Vec<usize> = tabs.iter().map(|t| t.utf16_index + 1).collect();
    markers.push(submit_pos);

    let index = pi_active_tab(raw, &markers, false);
    let all_answered = tabs.iter().all(|t| t.mark == '■');

    let mut steps: Vec<InteractivePromptStep> = Vec::with_capacity(tabs.len() + 1);
    for (at, tab) in tabs.iter().enumerate() {
        steps.push(InteractivePromptStep {
            label: tab.label.clone(),
            answered: tab.mark == '■',
            current: index == Some(at),
            can_navigate: if index.is_some() { Some(true) } else { None },
        });
    }
    let submit_at = tabs.len();
    steps.push(InteractivePromptStep {
        label: "Submit".to_string(),
        answered: false,
        current: index == Some(submit_at),
        can_navigate: if index.is_some() && all_answered {
            Some(true)
        } else {
            None
        },
    });

    let pairs: Vec<[String; 2]> = tabs
        .iter()
        .map(|t| [t.label.clone(), t.mark.to_string()])
        .collect();
    let identity = serde_json::to_string(&pairs).unwrap_or_default();

    Some(PiAskTabs {
        steps,
        index,
        identity,
    })
}

pub fn pi_active_tab(raw: &str, markers: &[usize], background_only: bool) -> Option<usize> {
    static ESC_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let esc_re = cached_regex(&ESC_RE, r"\x1b\[([0-?]*)[ -/]*([@-~])")?;

    let mut backgrounds: Vec<bool> = Vec::new();
    let mut dimmed: Vec<bool> = Vec::new();
    let mut default_foregrounds: Vec<bool> = Vec::new();

    let mut background = false;
    let mut dim = false;
    let mut default_foreground = true;
    let mut offset = 0usize;

    for caps in esc_re.captures_iter(raw) {
        let Some(full) = caps.get(0) else {
            continue;
        };
        let chunk = &raw[offset..full.start()];
        let u16_len: usize = chunk.chars().map(char::len_utf16).sum();
        backgrounds.extend(std::iter::repeat_n(background, u16_len));
        dimmed.extend(std::iter::repeat_n(dim, u16_len));
        default_foregrounds.extend(std::iter::repeat_n(default_foreground, u16_len));
        offset = full.end();

        let cmd = caps.get(2).map_or("", |m| m.as_str());
        if cmd != "m" {
            continue;
        }
        let params = caps.get(1).map_or("", |m| m.as_str());
        let params = if params.is_empty() { "0" } else { params };
        let codes: Vec<Option<i64>> = params
            .split(';')
            .map(|part| {
                if part.is_empty() {
                    Some(0)
                } else {
                    part.parse::<i64>().ok()
                }
            })
            .collect();

        let mut i = 0usize;
        while i < codes.len() {
            let Some(code) = codes[i] else {
                i += 1;
                continue;
            };
            if code == 0 {
                background = false;
                dim = false;
                default_foreground = true;
            } else if code == 2 {
                dim = true;
            } else if code == 22 {
                dim = false;
            } else if code == 39 {
                default_foreground = true;
            } else if (30..=37).contains(&code) || (90..=97).contains(&code) {
                default_foreground = false;
            } else if code == 49 {
                background = false;
            } else if (40..=47).contains(&code) || (100..=107).contains(&code) {
                background = true;
            } else if code == 38 || code == 48 || code == 58 {
                let next_code = codes.get(i + 1).copied().flatten();
                let extra = match next_code {
                    Some(5) => 2,
                    Some(2) => 4,
                    _ => return None,
                };
                if code == 48 {
                    background = true;
                }
                if code == 38 {
                    default_foreground = false;
                }
                i += extra;
            }
            i += 1;
        }
    }

    let tail = &raw[offset..];
    let tail_u16: usize = tail.chars().map(char::len_utf16).sum();
    backgrounds.extend(std::iter::repeat_n(background, tail_u16));
    dimmed.extend(std::iter::repeat_n(dim, tail_u16));
    default_foregrounds.extend(std::iter::repeat_n(default_foreground, tail_u16));

    let active: Vec<usize> = markers
        .iter()
        .enumerate()
        .filter_map(|(index, &at)| {
            if backgrounds.get(at).copied().unwrap_or(false) {
                Some(index)
            } else {
                None
            }
        })
        .collect();

    if background_only {
        return if active.len() == 1 {
            Some(active[0])
        } else {
            None
        };
    }

    let normal: Vec<usize> = markers
        .iter()
        .enumerate()
        .filter_map(|(index, &at)| {
            let is_dim = dimmed.get(at).copied().unwrap_or(true);
            let is_default_fg = default_foregrounds.get(at).copied().unwrap_or(false);
            if !is_dim && is_default_fg {
                Some(index)
            } else {
                None
            }
        })
        .collect();

    if active.len() > 1 || (active.len() == 1 && normal.len() == 1 && active[0] != normal[0]) {
        None
    } else if active.len() == 1 {
        Some(active[0])
    } else if normal.len() == 1 {
        Some(normal[0])
    } else {
        None
    }
}
