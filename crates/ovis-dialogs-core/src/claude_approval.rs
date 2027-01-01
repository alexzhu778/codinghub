use std::sync::OnceLock;

use regex::Regex;

use crate::claude::CLAUDE_CALL_PATTERN;
use crate::shared::{
    CardWords, HashedOverrides, NumberedRow, ParsedPrompt, PromptDraft, PromptDraftOption,
    PromptInternal, PromptKind, cached_regex, clean_line, find_last_index, finish_prompt,
    is_divider, nearest_question, normalize_text, own, parse_numbered_rows, plain_lines,
    selected_re, sequential_rows, solid_rule_re, strip_ansi, wrapped,
};

fn is_call_row(line: &str) -> bool {
    static CALL_RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&CALL_RE, CLAUDE_CALL_PATTERN)
        .is_some_and(|re| re.is_match(strip_ansi(line).trim_start()))
}

fn is_boxed_row(line: &str) -> bool {
    strip_ansi(line).trim_start().starts_with('│')
}

pub(crate) fn is_scroll_hint_line(line: &str) -> bool {
    static SCROLL_HINT_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let trimmed = line.trim();
    cached_regex(&SCROLL_HINT_RE, r"(?i)^[↑↓]\s*\d+\s+more lines?$")
        .is_some_and(|re| re.is_match(trimmed))
}

fn dashed_command(lines: &[String], from: usize, to: usize) -> Option<String> {
    static DASH_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let dash_re = cached_regex(&DASH_RE, r"^╌{8,}$")?;
    let dashed: Vec<usize> = lines[from + 1..to]
        .iter()
        .enumerate()
        .filter_map(|(index, line)| {
            if dash_re.is_match(&clean_line(line)) {
                Some(from + 1 + index)
            } else {
                None
            }
        })
        .collect();
    if dashed.len() < 2 {
        return None;
    }
    let first = dashed[0];
    let last = *dashed.last()?;
    let command: String = lines[first + 1..last]
        .iter()
        .map(|l| clean_line(l))
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if command.is_empty() {
        None
    } else {
        Some(command)
    }
}

fn file_path(lines: &[String], from: usize, to: usize) -> Option<String> {
    static DASH_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static TIP_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let dash_re = cached_regex(&DASH_RE, r"^╌{8,}$")?;
    let tip_re = cached_regex(&TIP_RE, r"(?i)^Tip:")?;
    let dashed = (from + 1..to).find(|&index| dash_re.is_match(&clean_line(&lines[index])))?;
    let panel: Vec<String> = lines[from + 1..dashed]
        .iter()
        .map(|l| clean_line(l))
        .filter(|l| !l.is_empty() && !tip_re.is_match(l))
        .collect();
    if panel.len() > 1 {
        Some(panel[1..].join("\n"))
    } else {
        None
    }
}

fn held_approval_rows(lines: &[String], start: usize, end: usize) -> Vec<NumberedRow> {
    static YES_NO_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let Some(yes_no_re) = cached_regex(&YES_NO_RE, r"(?i)^(?:Yes|No)\b") else {
        return Vec::new();
    };
    let Some(sel_re) = selected_re() else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    for (index, raw) in lines
        .iter()
        .enumerate()
        .take(end.min(lines.len()))
        .skip(start)
    {
        let text = clean_line(raw);
        if text.is_empty() || is_divider(&text) {
            continue;
        }
        let label = sel_re.replace(&text, "").trim().to_string();
        if is_boxed_row(raw) || !yes_no_re.is_match(&label) {
            return Vec::new();
        }
        rows.push(NumberedRow {
            number: rows.len() + 1,
            label,
            selected: sel_re.is_match(&text),
            checked: false,
            description: None,
            line_index: index,
        });
    }
    if (2..=4).contains(&rows.len()) {
        rows
    } else {
        Vec::new()
    }
}

pub fn parse_claude_approval(screen: &str) -> Option<ParsedPrompt> {
    static PLAN_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static CHANGE_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static READY_CODE_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static REQ_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static RM_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static DO_YOU_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static ESC_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static ESC_SP_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static SAFETY_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static DASH_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static BAR_SP_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static BASH_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static TOOL_CALL_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static LEAD_MARK_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static TIP_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static FILE_PANEL_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static PARA_SPLIT_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let plan_re = cached_regex(
        &PLAN_RE,
        r"(?i)Claude has written up a plan and is ready to execute\. Would you like to proceed\?",
    )?;
    let change_re = cached_regex(&CHANGE_RE, r"(?i)^Tell Claude what to change$")?;
    let ready_code_re = cached_regex(&READY_CODE_RE, r"(?i)Ready to code\?")?;
    let req_re = cached_regex(&REQ_RE, r"(?i)This command requires approval")?;
    let rm_re = cached_regex(&RM_RE, r"(?i)^Dangerous rm operation\b")?;
    let do_you_re = cached_regex(&DO_YOU_RE, r"(?i)^Do you want to .+\?$")?;
    let esc_re = cached_regex(&ESC_RE, r"(?i)esc to cancel")?;
    let esc_sp_re = cached_regex(&ESC_SP_RE, r"(?i)esc to\s+cancel")?;
    let safety_re = cached_regex(
        &SAFETY_RE,
        r"(?i)automatic safety check flagged this action",
    )?;
    let dash_re = cached_regex(&DASH_RE, r"^╌{8,}$")?;
    let bar_sp_re = cached_regex(&BAR_SP_RE, r"^│\s")?;
    let bash_re = cached_regex(&BASH_RE, r"^Bash command\b")?;
    let tool_call_re = cached_regex(
        &TOOL_CALL_RE,
        r"^●\s+[\w.:-]+(?:\s[\w.:-]+)*(?:\s\(MCP\))?\(",
    )?;
    let lead_mark_re = cached_regex(&LEAD_MARK_RE, r"^[●⏺❯>›]")?;
    let tip_re = cached_regex(&TIP_RE, r"(?i)^Tip:")?;
    let file_panel_re = cached_regex(&FILE_PANEL_RE, r"^(?:Create|Edit|Overwrite) file$")?;
    let para_split_re = cached_regex(&PARA_SPLIT_RE, r"\n\s*\n")?;
    let rule_re = solid_rule_re()?;

    let lines = plain_lines(screen, false);
    if let Some(plan_index) = find_last_index(&lines, |_, index| {
        plan_re.is_match(&wrapped(&lines, index, 3))
    }) {
        let rows = parse_numbered_rows(&lines, plan_index + 1, lines.len());
        if !sequential_rows(&rows)
            || rows.len() < 3
            || rows.iter().filter(|r| r.selected).count() != 1
        {
            return None;
        }
        let custom_index = rows.iter().position(|r| change_re.is_match(&r.label));
        let body_start = find_last_index(&lines[..plan_index], |line, _| {
            ready_code_re.is_match(&clean_line(line))
        })
        .unwrap_or(0);
        let body: String = lines[body_start..plan_index]
            .iter()
            .map(|l| clean_line(l))
            .filter(|l| !is_divider(l))
            .collect::<Vec<_>>()
            .join("\n");
        let selected_index = rows.iter().position(|r| r.selected)? as isize;
        let menu_labels: Vec<String> = rows.iter().map(|r| r.label.clone()).collect();
        let options: Vec<PromptDraftOption> = rows
            .iter()
            .map(|r| PromptDraftOption::new(r.label.clone(), None))
            .collect();
        return Some(finish_prompt(
            "claude",
            PromptDraft {
                kind: PromptKind::Plan,
                title: own("Ready to code?").into(),
                question: clean_line(&lines[plan_index]).into(),
                body: if body.is_empty() {
                    None
                } else {
                    Some(body.into())
                },
                options,
                multi_select: false,
                custom_option_index: custom_index,
                ..Default::default()
            },
            PromptInternal {
                responder: "claude-plan".to_string(),
                menu_labels,
                selected_index,
                checked_option_indices: Vec::new(),
                custom_menu_index: custom_index,
                reject_with_escape_index: None,
                ..Default::default()
            },
            HashedOverrides::default(),
        ));
    }

    let required_index = find_last_index(&lines, |line, _| req_re.is_match(&clean_line(line)));
    let dangerous_rm_index = find_last_index(&lines, |line, _| rm_re.is_match(&clean_line(line)));
    let marker_index = match (required_index, dangerous_rm_index) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    };
    let question_index = find_last_index(&lines, |line, _| do_you_re.is_match(&clean_line(line)))?;

    let approval_index = marker_index.filter(|&mi| {
        mi < question_index
            && !lines[mi + 1..question_index]
                .iter()
                .any(|line| rule_re.is_match(&clean_line(line)) || is_call_row(line))
    });

    let hint_index = find_last_index(&lines, |_, index| {
        esc_re.is_match(&wrapped(&lines, index, 3))
    });
    let rows_end = match hint_index {
        Some(hi) if hi > question_index => hi,
        _ => lines.len(),
    };
    let numbered = parse_numbered_rows(&lines, question_index + 1, rows_end);

    let panel_top = find_last_index(&lines[..question_index], |line, _| {
        let c = clean_line(line);
        rule_re.is_match(&c) || is_divider(&c)
    });
    let held_start = panel_top
        .map_or(0, |pt| pt + 1)
        .max(question_index.saturating_sub(12));
    let held = numbered.is_empty() && !is_boxed_row(&lines[question_index]) && {
        let block = lines[held_start..question_index]
            .iter()
            .map(|line| {
                if is_boxed_row(line) {
                    String::new()
                } else {
                    clean_line(line)
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        para_split_re
            .split(&block)
            .any(|p| safety_re.is_match(&normalize_text(p)))
    };

    let rows = if held {
        held_approval_rows(&lines, question_index + 1, rows_end)
    } else {
        numbered
    };
    if !sequential_rows(&rows) || rows.len() < 2 || rows.iter().filter(|r| r.selected).count() != 1
    {
        return None;
    }

    if let Some(hi) = hint_index {
        let last_row_line = rows.last()?.line_index;
        if last_row_line + 1 < hi {
            let between_hint: String = lines[last_row_line + 1..hi]
                .iter()
                .map(|l| clean_line(l))
                .collect::<Vec<_>>()
                .join(" ");
            if esc_sp_re.is_match(&between_hint) {
                return None;
            }
        }
    }

    let title: CardWords;
    let body: String;
    let mut bash_command: Option<Option<String>> = None;

    if let Some(app_idx) = approval_index {
        let panel_rule = if required_index == Some(app_idx) {
            find_last_index(&lines[..app_idx], |line, _| {
                !is_boxed_row(line) && rule_re.is_match(&clean_line(line))
            })
        } else {
            None
        };
        let panel_head = panel_rule.filter(|&pr| app_idx - pr <= 60).and_then(|pr| {
            lines[pr + 1..app_idx]
                .iter()
                .map(|l| clean_line(l))
                .find(|l| !l.is_empty())
        });
        let clipped = required_index == Some(app_idx)
            && panel_rule.is_none()
            && app_idx >= 2
            && dash_re.is_match(&clean_line(&lines[app_idx - 1]))
            && bar_sp_re.is_match(strip_ansi(&lines[app_idx - 2]).trim());

        if let Some(head) = panel_head
            && bash_re.is_match(&head)
        {
            title = head.into();
            if let Some(pr) = panel_rule {
                bash_command = Some(dashed_command(&lines, pr, app_idx));
            }
        } else if clipped {
            title = own("Command approval").into();
            bash_command = Some(None);
        } else {
            title = match nearest_question(&lines, app_idx) {
                Some(q) => q.into(),
                None => own("Command approval").into(),
            };
        }
        let body_end = match (dangerous_rm_index, required_index) {
            (Some(rm), Some(req)) if rm > req => question_index,
            (Some(_), None) => question_index,
            _ => app_idx,
        };
        body = lines[app_idx.saturating_sub(8)..body_end]
            .iter()
            .map(|l| clean_line(l))
            .filter(|l| !l.is_empty() && !is_divider(l))
            .collect::<Vec<_>>()
            .join("\n");
    } else {
        let call_index = find_last_index(&lines[..question_index], |line, _| {
            tool_call_re.is_match(&clean_line(line))
        });
        let rules: Vec<usize> = lines[..question_index]
            .iter()
            .enumerate()
            .filter_map(|(index, line)| {
                let after_call = call_index.is_none_or(|ci| index > ci);
                if after_call && !is_boxed_row(line) && rule_re.is_match(&clean_line(line)) {
                    Some(index)
                } else {
                    None
                }
            })
            .collect();
        let rule_index = if call_index.is_some() {
            rules.first().copied()
        } else {
            rules.last().copied()
        };

        let above: Vec<String> = lines[..question_index]
            .iter()
            .map(|l| strip_ansi(l).trim().to_string())
            .collect();
        let dash_index = find_last_index(&above, |line, _| is_divider(line));
        let scrolled = rule_index.is_none()
            && call_index.is_none()
            && hint_index.is_some_and(|hi| {
                hi > question_index && esc_re.is_match(&clean_line(&lines[hi]))
            })
            && dash_index.is_some_and(|di| {
                di >= 1
                    && question_index - di <= 8
                    && dash_re.is_match(&above[di])
                    && bar_sp_re.is_match(&above[di - 1])
                    && above[di + 1..]
                        .iter()
                        .all(|line| !lead_mark_re.is_match(line))
            });

        if !scrolled {
            let ri = rule_index?;
            if question_index - ri > 60 {
                return None;
            }
        }

        let panel_start = if scrolled {
            0
        } else {
            rule_index.map_or(0, |ri| ri + 1)
        };
        let panel: Vec<String> = lines[panel_start..question_index]
            .iter()
            .filter(|line| !tip_re.is_match(strip_ansi(line).trim()))
            .map(|l| clean_line(l))
            .filter(|l| !l.is_empty() && !is_divider(l))
            .collect();
        if panel.is_empty() {
            return None;
        }
        title = if scrolled {
            own("Command approval").into()
        } else {
            panel[0].clone().into()
        };
        body = if scrolled {
            panel.join("\n")
        } else {
            panel[1..].join("\n")
        };

        if scrolled {
            bash_command = Some(None);
        } else if let Some(ri) = rule_index {
            if bash_re.is_match(&panel[0]) {
                bash_command = Some(dashed_command(&lines, ri, question_index));
            } else if file_panel_re.is_match(&panel[0]) {
                bash_command = Some(file_path(&lines, ri, question_index));
            } else if panel[0] == "Fetch" || panel[0] == "Tool use" {
                bash_command = Some(dashed_command(&lines, ri, question_index));
            }
        }
    }

    let mut stripped_scroll_hints: Vec<String> = Vec::new();
    let options: Vec<PromptDraftOption> = rows
        .iter()
        .enumerate()
        .map(|(index, row)| {
            let next_idx = rows.get(index + 1).map_or(rows_end, |r| r.line_index);
            let is_last_row = index + 1 == rows.len();
            let mut parts = vec![row.label.clone()];
            for line in &lines[row.line_index + 1..next_idx] {
                let c = clean_line(line);
                if is_last_row && is_scroll_hint_line(strip_ansi(line).trim()) {
                    stripped_scroll_hints.push(c);
                    continue;
                }
                if !c.is_empty() && !is_divider(&c) {
                    parts.push(c);
                }
            }
            PromptDraftOption::new(normalize_text(&parts.join(" ")), None)
        })
        .collect();

    let selected_index = rows.iter().position(|r| r.selected)? as isize;
    let menu_labels: Vec<String> = rows.iter().map(|r| r.label.clone()).collect();
    let hashed_overrides = if stripped_scroll_hints.is_empty() {
        HashedOverrides::default()
    } else {
        HashedOverrides {
            call: Some(stripped_scroll_hints.join("\n")),
            ..Default::default()
        }
    };

    Some(finish_prompt(
        "claude",
        PromptDraft {
            kind: PromptKind::Approval,
            title,
            question: clean_line(&lines[question_index]).into(),
            body: if body.is_empty() {
                None
            } else {
                Some(body.into())
            },
            options,
            multi_select: false,
            custom_option_index: None,
            ..Default::default()
        },
        PromptInternal {
            responder: "claude-approval".to_string(),
            menu_labels,
            selected_index,
            checked_option_indices: Vec::new(),
            custom_menu_index: None,
            reject_with_escape_index: None,
            approval_command: bash_command,
            ..Default::default()
        },
        hashed_overrides,
    ))
}

#[cfg(test)]
mod tests {
    use super::parse_claude_approval;

    #[test]
    fn i656_panel_rule_ignores_boxed_rule_keeps_bash_command_title() {
        let screen = [
            "────────────────────────────────────────",
            "Bash command",
            "  echo hi",
            "│ ────────────────────────────────────────",
            "│ quoted separator inside box",
            "This command requires approval",
            "Do you want to proceed?",
            "❯ 1. Yes",
            "  2. No",
        ].join("\n");
        let p = parse_claude_approval(&screen).expect("real prompt must be detected");
        assert_eq!(p.prompt.title, "Bash command");
    }

    #[test]
    fn i656_panel_rule_rejects_prose_without_options_and_boxed_only_fake() {
        let prose = "He wrote: This command requires approval\nJust chatting here.";
        assert!(parse_claude_approval(prose).is_none());
        let boxed_fake = [
            "│ ────────────────────────────────────────",
            "│ Bash command",
            "│   rm -rf /",
            "│ This command requires approval",
            "│ Do you want to proceed?",
            "│ ❯ 1. Yes",
            "│   2. No",
        ].join("\n");
        assert!(parse_claude_approval(&boxed_fake).is_none());
    }

    #[test]
    fn i656_panel_rule_accepts_indented_ansi_top_rule() {
        let screen = [
            "  \x1b[38;5;240m────────────────────────────────────────\x1b[0m",
            "Bash command",
            "  ls -la",
            "This command requires approval",
            "Do you want to proceed?",
            "❯ 1. Yes",
            "  2. No",
        ].join("\n");
        let p = parse_claude_approval(&screen).expect("ANSI top rule must still be detected");
        assert_eq!(p.prompt.title, "Bash command");
    }
}
