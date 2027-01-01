use regex::Regex;

#[derive(Debug, Clone)]
struct Rule {
    pattern: Regex,
    negated: bool,
    directory: bool,
}

/// The gitignore subset used by skill discovery, ported 1:1 from `server/skill-ignore.ts`.
#[derive(Debug, Default, Clone)]
pub struct SkillIgnore {
    rules: Vec<Rule>,
}

impl SkillIgnore {
    pub fn new() -> Self {
        Self { rules: Vec::new() }
    }

    pub fn add(&mut self, content: &str, prefix: &str) {
        for raw_line in content.split('\n') {
            let mut line = raw_line.strip_suffix('\r').unwrap_or(raw_line).to_string();
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let negated = line.starts_with('!');
            if negated {
                line = line[1..].to_string();
            }
            let anchored = line.starts_with('/');
            if anchored {
                line = line[1..].to_string();
            }
            // Only unescaped trailing spaces disappear; an escaped space remains literal.
            while line.ends_with(' ') {
                let bytes = line.as_bytes();
                let mut slashes = 0usize;
                let mut i = bytes.len().saturating_sub(2);
                while bytes.len() >= 2 && bytes[i] == b'\\' {
                    slashes += 1;
                    if i == 0 {
                        break;
                    }
                    i -= 1;
                }
                if slashes % 2 == 1 {
                    break;
                }
                line.pop();
            }
            if !prefix.is_empty() {
                line = format!("{prefix}{line}");
            }
            let directory = line.ends_with('/');
            if directory {
                line.pop();
            }
            if line.is_empty() {
                continue;
            }
            let start = if anchored || line.contains('/') {
                "^"
            } else {
                "(?:^|/)"
            };
            let glob = ignore_glob(&line);
            let regex_str = format!("(?i){start}{glob}$");
            if let Ok(pattern) = Regex::new(&regex_str) {
                self.rules.push(Rule {
                    pattern,
                    negated,
                    directory,
                });
            }
        }
    }

    pub fn ignores(&self, path: &str) -> bool {
        let directory = path.ends_with('/');
        let stripped = path.strip_suffix('/').unwrap_or(path);
        let parts: Vec<&str> = stripped.split('/').collect();
        for count in 1..=parts.len() {
            let parent = count < parts.len();
            let candidate = parts[..count].join("/");
            let mut ignored = false;
            for rule in &self.rules {
                if (!rule.directory || parent || directory) && rule.pattern.is_match(&candidate) {
                    ignored = !rule.negated;
                }
            }
            if ignored {
                return true;
            }
        }
        false
    }
}

fn ignore_glob(pattern: &str) -> String {
    let chars: Vec<char> = pattern.chars().collect();
    let mut result = String::new();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '\\' && i + 1 < chars.len() {
            i += 1;
            result.push_str(&regex::escape(&chars[i].to_string()));
        } else if ch == '*' {
            let next_is_star = i + 1 < chars.len() && chars[i + 1] == '*';
            let prev_ok = i == 0 || chars[i - 1] == '/';
            let after_ok = i + 2 == chars.len() || (i + 2 < chars.len() && chars[i + 2] == '/');
            if next_is_star && prev_ok && after_ok {
                i += 1;
                if i + 1 < chars.len() && chars[i + 1] == '/' {
                    result.push_str("(?:[^/]+/)*");
                    i += 1;
                } else {
                    result.push_str(".*");
                }
            } else {
                result.push_str("[^/]*");
            }
        } else if ch == '?' {
            result.push_str("[^/]");
        } else if ch == '[' {
            if let Some(rel_end) = chars[i + 1..].iter().position(|&c| c == ']') {
                let end = i + 1 + rel_end;
                let body: String = chars[i + 1..end].iter().collect();
                if let Some(rest) = body.strip_prefix('!') {
                    result.push_str(&format!("[[^^{rest}]--[/]]").replace("[^^", "[^"));
                } else {
                    result.push_str(&format!("[[{body}]--[/]]"));
                }
                i = end;
            } else {
                result.push_str("\\[");
            }
        } else {
            result.push_str(&regex::escape(&ch.to_string()));
        }
        i += 1;
    }
    result
}
