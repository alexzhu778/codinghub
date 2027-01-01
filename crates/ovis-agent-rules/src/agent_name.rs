use std::collections::HashSet;

/// Maximum length of a live agent name (`shared/agent-name.ts`).
pub const AGENT_NAME_MAX_LENGTH: usize = 32;

/// Validates an agent name against `^[a-z][a-z0-9_-]{0,31}$`.
pub fn is_agent_name(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > AGENT_NAME_MAX_LENGTH {
        return false;
    }
    if !bytes[0].is_ascii_lowercase() {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// Finds the first available agent name for `kind` not in `taken`,
/// appending `-2`, `-3`, ... while keeping the result within `AGENT_NAME_MAX_LENGTH`.
pub fn free_agent_name<'a, I>(kind: &str, taken: I) -> String
where
    I: IntoIterator<Item = Option<&'a str>>,
{
    let used: HashSet<&str> = taken.into_iter().flatten().collect();
    if !used.contains(kind) {
        return kind.to_string();
    }
    let mut n: usize = 2;
    loop {
        let suffix = format!("-{n}");
        let prefix_len = AGENT_NAME_MAX_LENGTH.saturating_sub(suffix.len());
        let prefix: String = kind.chars().take(prefix_len).collect();
        let candidate = format!("{prefix}{suffix}");
        if !used.contains(candidate.as_str()) {
            return candidate;
        }
        n = n.saturating_add(1);
    }
}
