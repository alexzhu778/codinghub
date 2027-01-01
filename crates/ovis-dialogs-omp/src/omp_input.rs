use std::sync::OnceLock;

use regex::Regex;

use crate::core_compat::shared::cached_regex;
use crate::js_blank::{is_js_blank, is_js_whitespace, js_trim, js_trim_start};
use crate::omp::omp_composer_prompt_row;

/// One character of a screen row as herdr's ANSI read draws it: its foreground (None for the terminal's own,
/// `38;2;r;g;b` or `38;5;n` for an extended one, the code for one of the 16 named ones), and whether it is dim,
/// inverse, blinking and bold.
#[derive(Debug, Clone)]
struct Cell {
    ch: char,
    fg: Option<String>,
    dim: bool,
    inverse: bool,
    blink: bool,
    bold: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SubParam {
    Empty,
    Num(i64),
    NaN,
}

impl SubParam {
    fn as_js_string(self) -> String {
        match self {
            Self::Empty => String::new(),
            Self::Num(n) => n.to_string(),
            Self::NaN => "NaN".to_string(),
        }
    }
}

fn parse_js_int(s: &str) -> SubParam {
    if s.is_empty() {
        SubParam::Num(0)
    } else if let Ok(n) = s.parse::<i64>() {
        SubParam::Num(n)
    } else {
        SubParam::NaN
    }
}

/// An extended color is read in both forms: `38;2;r;g;b` and `38;5;n` take the parameters after it, `38:2::r:g:b`
/// (its color space slot optional) and `38:5:n` carry theirs as subparameters, so no channel is read as a code.
fn row_cells(row: &str) -> Vec<Cell> {
    static ESCAPE_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let Some(escape_re) = cached_regex(
        &ESCAPE_RE,
        r"\x1b(?:\[([0-?]*)[ -/]*([@-~])|\][^\x07\x1b]*(?:\x07|\x1b\\)|[@-Z\\-_])",
    ) else {
        return row
            .chars()
            .map(|ch| Cell {
                ch,
                fg: None,
                dim: false,
                inverse: false,
                blink: false,
                bold: false,
            })
            .collect();
    };

    let mut cells: Vec<Cell> = Vec::new();
    let mut fg: Option<String> = None;
    let mut dim = false;
    let mut inverse = false;
    let mut blink = false;
    let mut bold = false;
    let mut offset = 0usize;

    let push_text = |cells: &mut Vec<Cell>,
                     text: &str,
                     fg: &Option<String>,
                     dim: bool,
                     inverse: bool,
                     blink: bool,
                     bold: bool| {
        for ch in text.chars() {
            cells.push(Cell {
                ch,
                fg: fg.clone(),
                dim,
                inverse,
                blink,
                bold,
            });
        }
    };

    for caps in escape_re.captures_iter(row) {
        let Some(full) = caps.get(0) else {
            continue;
        };
        if full.start() > offset {
            push_text(
                &mut cells,
                &row[offset..full.start()],
                &fg,
                dim,
                inverse,
                blink,
                bold,
            );
        }
        offset = full.end();
        if caps.get(2).map(|m| m.as_str()) != Some("m") {
            continue;
        }
        let param_str = caps.get(1).map_or("", |m| m.as_str());
        let param_str = if param_str.is_empty() { "0" } else { param_str };
        let params: Vec<&str> = param_str.split(';').collect();
        let mut index = 0usize;
        while index < params.len() {
            let sub: Vec<SubParam> = params[index]
                .split(':')
                .map(|v| {
                    if v.is_empty() {
                        SubParam::Empty
                    } else {
                        parse_js_int(v)
                    }
                })
                .collect();
            let code = match sub.first().copied() {
                Some(SubParam::Empty) | None => SubParam::Num(0),
                Some(other) => other,
            };
            match code {
                SubParam::Num(38 | 48 | 58) => {
                    let color: Vec<SubParam> = if sub.len() > 1 {
                        if sub[1] == SubParam::Num(2) {
                            let (start, end) = if sub.len() >= 6 { (3, 6) } else { (2, 5) };
                            let mut c = vec![SubParam::Num(2)];
                            let s = start.min(sub.len());
                            let e = end.min(sub.len());
                            c.extend_from_slice(&sub[s..e]);
                            c
                        } else {
                            let e = 3.min(sub.len());
                            sub[1..e].to_vec()
                        }
                    } else {
                        let kind = params
                            .get(index + 1)
                            .map(|s| parse_js_int(s))
                            .unwrap_or(SubParam::Num(0));
                        let take = match kind {
                            SubParam::Num(2) => 4,
                            SubParam::Num(5) => 2,
                            _ => 0,
                        };
                        let start = index + 1;
                        let end = (start + take).min(params.len());
                        let c: Vec<SubParam> =
                            params[start..end].iter().map(|s| parse_js_int(s)).collect();
                        index += take;
                        c
                    };
                    if code == SubParam::Num(38) {
                        if color.len() == 4 || (color.len() == 2 && color[0] == SubParam::Num(5)) {
                            let joined: Vec<String> =
                                color.into_iter().map(SubParam::as_js_string).collect();
                            fg = Some(format!("38;{}", joined.join(";")));
                        } else {
                            fg = None;
                        }
                    }
                }
                SubParam::Num(0) => {
                    fg = None;
                    dim = false;
                    inverse = false;
                    blink = false;
                    bold = false;
                }
                SubParam::Num(39) => {
                    fg = None;
                }
                SubParam::Num(c) if (30..=37).contains(&c) || (90..=97).contains(&c) => {
                    fg = Some(c.to_string());
                }
                SubParam::Num(1) => bold = true,
                SubParam::Num(2) => dim = true,
                SubParam::Num(22) => {
                    dim = false;
                    bold = false;
                }
                SubParam::Num(5 | 6) => blink = true,
                SubParam::Num(25) => blink = false,
                SubParam::Num(7) => inverse = true,
                SubParam::Num(27) => inverse = false,
                _ => {}
            }
            index += 1;
        }
    }
    if offset < row.len() {
        push_text(&mut cells, &row[offset..], &fg, dim, inverse, blink, bold);
    }
    cells
}

/// gjc paints typed text in the terminal's own color: any other color, or dim, is its ghost text (or its placeholder).
fn gjc_ghost_drawn(cell: &Cell) -> bool {
    cell.fg.is_some() || cell.dim
}

const OMP_DIM_TRUECOLOR: &[&str] = &[
    "434c5e", "44475a", "4a0e5f", "4a433d", "4a4642", "4a4a55", "4c566a", "51597d", "544840",
    "546e7a", "556b5f", "5a5a5a", "5a7b99", "5c2c6d", "5c5e60", "5c6370", "5e508d", "5f6673",
    "606060", "607d8b", "617289", "6272a4", "657289", "657b83", "664400", "66574f", "66627b",
    "666666", "666b73", "667381", "667a71", "67616c", "676c78", "67726b", "6a5a78", "6a6378",
    "6a6760", "6a7686", "6b7280", "6b7381", "6b7f8d", "6c7086", "6c7a78", "6d6378", "6e7681",
    "6e7e72", "707070", "75715e", "767676", "767c9d", "7a746c", "7a746d", "7a7481", "7a857b",
    "7a8a95", "7a8f86", "7b8f9a", "7c6f64", "807880", "848cb5", "888888", "8893a8", "8a847c",
    "8a8a8a", "8a9d84", "8b7355", "8b735f", "8b7d6b", "8c8fa1", "8c959f", "8d6e63", "8e908c",
    "908caa", "909080", "909098", "90a4ae", "928374", "93a1a1", "9a7a65", "9a8772", "9a968f",
    "9a9aa0", "9b8a78", "9e9e9e", "a0a1a7", "a0a8b8", "a89080", "a898b0", "a99bb5", "b4bcc8",
];

const OMP_DIM_256: &[i64] = &[58, 59, 102, 103, 241, 242, 243, 244, 245, 246, 248, 250];

fn omp_ghost_drawn(cell: &Cell) -> bool {
    if cell.inverse || cell.bold {
        return false;
    }
    let Some(fg) = &cell.fg else {
        return false;
    };
    let codes: Vec<SubParam> = fg.split(';').map(parse_js_int).collect();
    if codes.get(1) == Some(&SubParam::Num(5)) {
        return matches!(codes.get(2), Some(SubParam::Num(n)) if OMP_DIM_256.contains(n));
    }
    if codes.get(1) != Some(&SubParam::Num(2)) {
        return false;
    }
    let (Some(SubParam::Num(r)), Some(SubParam::Num(g)), Some(SubParam::Num(b))) =
        (codes.get(2), codes.get(3), codes.get(4))
    else {
        return false;
    };
    if !(0..=255).contains(r) || !(0..=255).contains(g) || !(0..=255).contains(b) {
        return false;
    }
    let hex = format!("{r:02x}{g:02x}{b:02x}");
    OMP_DIM_TRUECOLOR.binary_search(&hex.as_str()).is_ok()
}

fn blank(cell: &Cell) -> bool {
    is_js_whitespace(cell.ch)
}

fn style_matches(a: &Cell, b: &Cell) -> bool {
    a.fg == b.fg && a.dim == b.dim
}

struct Ghost {
    text: String,
    start: usize,
    to: usize,
}

fn ghost_from(
    cells: &[Cell],
    start: usize,
    drawn: fn(&Cell) -> bool,
    steady_cursor: bool,
) -> Option<Ghost> {
    let mut from = start;
    if let Some(cursor) = cells.get(from) {
        let glyph = cursor.ch == '▏' || cursor.ch == '|';
        let steady = steady_cursor
            && cursor.ch == '▏'
            && cursor.fg.is_none()
            && !cursor.dim
            && !cursor.inverse;
        if (cursor.inverse && blank(cursor)) || (glyph && cursor.blink) || steady {
            from += 1;
        }
    }
    let first = cells.get(from)?;
    if blank(first) || !drawn(first) {
        return None;
    }
    let mut to = from + 1;
    for (index, cell) in cells.iter().enumerate().skip(from + 1) {
        if blank(cell) {
            continue;
        }
        if !style_matches(cell, first) {
            break;
        }
        to = index + 1;
    }
    let text: String = cells[from..to].iter().map(|c| c.ch).collect();
    Some(Ghost { text, start, to })
}

fn without_ghost(cells: &[Cell], ghost: &Ghost) -> String {
    cells
        .iter()
        .enumerate()
        .map(|(index, cell)| {
            if index >= ghost.start && index < ghost.to {
                ' '
            } else {
                cell.ch
            }
        })
        .collect()
}

fn suggestion_words(text: &str) -> Option<String> {
    static LETTER_OR_DIGIT_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let replaced = text.replace('\u{00a0}', " ");
    let words = js_trim(&replaced);
    let re = cached_regex(&LETTER_OR_DIGIT_RE, r"[\p{L}\p{N}]")?;
    if words.is_empty() || words.ends_with('…') || !re.is_match(words) {
        None
    } else {
        Some(words.to_string())
    }
}

fn screen_rows(ansi: &str) -> (Vec<Vec<Cell>>, Vec<String>) {
    let cells: Vec<Vec<Cell>> = ansi
        .split('\n')
        .map(|row| row_cells(row.strip_suffix('\r').unwrap_or(row)))
        .collect();
    let raw: Vec<String> = cells
        .iter()
        .map(|row| row.iter().map(|c| c.ch).collect())
        .collect();
    (cells, raw)
}

fn filled_rows(raw: &[String]) -> Vec<usize> {
    raw.iter()
        .enumerate()
        .filter_map(|(index, row)| if is_js_blank(row) { None } else { Some(index) })
        .collect()
}

fn leading_blanks(cells: &[Cell]) -> usize {
    cells.iter().position(|c| !blank(c)).unwrap_or(cells.len())
}

fn gjc_prompt_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^[│|] > ")
}

fn gjc_box_top_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^(?:╭─+╮|\+-+\+)$")
}

fn gjc_box_bottom_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^(?:╰─+╯|\+-+\+)$")
}

fn gjc_empty_prompt_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^[│|] > *[│|]$")
}

fn gjc_placeholder_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^Type your message")
}

/// The prompt gjc suggests next (its `promptSuggestions` setting): ghost text in the empty box that ends the
/// screen (`╭─╮`, `│ > … │`, `╰─╯`), drawn in the theme's dim color where typed text takes the terminal's own.
pub fn parse_gjc_suggestion(ansi: &str) -> Option<String> {
    let (cells, raw) = screen_rows(ansi);
    let rows = filled_rows(&raw);
    if rows.len() < 3 {
        return None;
    }
    let last_three = &rows[rows.len() - 3..];
    let (top, prompt, bottom) = (last_three[0], last_three[1], last_three[2]);
    if prompt != top + 1 || bottom != prompt + 1 {
        return None;
    }
    if !gjc_box_top_re()?.is_match(js_trim(&raw[top]))
        || !gjc_box_bottom_re()?.is_match(js_trim(&raw[bottom]))
    {
        return None;
    }
    let lead = leading_blanks(&cells[prompt]);
    if !gjc_prompt_re()?.is_match(js_trim_start(&raw[prompt])) {
        return None;
    }
    let ghost = ghost_from(&cells[prompt], lead + 4, gjc_ghost_drawn, false)?;
    let blanked = without_ghost(&cells[prompt], &ghost);
    if !gjc_empty_prompt_re()?.is_match(js_trim(&blanked))
        || gjc_placeholder_re()?.is_match(&ghost.text)
    {
        return None;
    }
    suggestion_words(&ghost.text)
}

fn omp_gutter_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^ *(?:╰─? |\+-? |❯ |[│|] |▐ |▎ )?")
}

fn omp_queue_header_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^Queueing\b")
}

/// The prompt omp predicts next (its `composer.predictions` setting): ghost text in the empty composer that ends
/// the screen, in any built-in `composer.shape`, drawn in a built-in theme's `dim` (OMP_DIM_TRUECOLOR).
pub fn parse_omp_suggestion(ansi: &str) -> Option<String> {
    let gutter_re = omp_gutter_re()?;
    let queue_re = omp_queue_header_re()?;
    let (cells, raw) = screen_rows(ansi);
    let rows = filled_rows(&raw);
    let tail_start = rows.len().saturating_sub(4);
    for &row in rows[tail_start..].iter().rev() {
        let lead = leading_blanks(&cells[row]);
        let gutter = gutter_re
            .find(&raw[row])
            .map_or(0, |m| m.as_str().chars().count());
        let between: String = if lead < gutter {
            cells[row]
                .get(lead..gutter)
                .map(|slice| slice.iter().map(|c| c.ch).collect())
                .unwrap_or_default()
        } else {
            String::new()
        };
        let pipe = between == "| " || between == "│ ";
        let prompt = between == "❯ ";
        let starts: &[usize] = if gutter <= lead {
            &[gutter]
        } else if pipe {
            &[lead, gutter]
        } else if prompt {
            &[gutter]
        } else {
            &[gutter, lead]
        };
        for &start in starts {
            let Some(ghost) = ghost_from(&cells[row], start, omp_ghost_drawn, true) else {
                continue;
            };
            if queue_re.is_match(&ghost.text) {
                continue;
            }
            let mut blanked = raw.clone();
            blanked[row] = without_ghost(&cells[row], &ghost);
            let trimmed: Vec<String> = blanked
                .iter()
                .map(|line| js_trim(line).to_string())
                .collect();
            if omp_composer_prompt_row(&trimmed, &blanked) != Some(row) {
                continue;
            }
            return suggestion_words(&ghost.text);
        }
    }
    None
}
