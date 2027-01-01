use serde::{Deserialize, Serialize};

/// herdr 0.9's terminal teardown immediately before its own stderr diagnostic.
const TEARDOWN: &str = "\x1b[?1049l\x1b[?25h\x1b[0 q";
const TAKEN: &str =
    "\x1b[?1049l\x1b[?25h\x1b[0 qherdr: server shut down: terminal attach taken over";

/// The attach's own final diagnostic, not these words in the pane's screen.
pub fn is_takeover_exit(output: &str) -> bool {
    js_blank::js_trim_end(output).ends_with(TAKEN)
}

/// herdr 0.9.4+ `terminal attach` asks its outer terminal two questions before it attaches.
pub const STARTUP_PROBES: &[(&str, &str)] = &[
    ("\x1b[?1016$p", "\x1b[?1016;4$y"), // pixel mouse coordinates (DECRQM): permanently off, cells it is
    ("\x1b[c", "\x1b[?1;2c"),           // device attributes (DA1): xterm.js's own answer
];

const REVERSE_PAIR: &str = "38;2;0;0;0;48;2;255;255;255";

/// Finds the start byte offset of a trailing match for `/\x1b(?:\[[\d;:]{0,63})?$/`.
fn find_reverse_cut(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let len = bytes.len();
    if len == 0 {
        return None;
    }
    let mut i = len;
    let mut param_count = 0usize;
    while i > 0 && (bytes[i - 1].is_ascii_digit() || bytes[i - 1] == b';' || bytes[i - 1] == b':') {
        i -= 1;
        param_count += 1;
    }
    if param_count == 0 && bytes[i - 1] == 0x1b {
        return Some(i - 1);
    }
    if param_count <= 63 && i >= 2 && bytes[i - 1] == b'[' && bytes[i - 2] == 0x1b {
        return Some(i - 2);
    }
    None
}

#[derive(Debug, Clone, Default)]
pub struct AttachReverseVideo {
    partial: String,
}

impl AttachReverseVideo {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, data: &str) -> String {
        let owned;
        let text: &str = if self.partial.is_empty() {
            data
        } else {
            owned = format!("{}{}", self.partial, data);
            &owned
        };
        let (body, partial) = match find_reverse_cut(text) {
            Some(cut) => (&text[..cut], &text[cut..]),
            None => (text, ""),
        };
        self.partial = partial.to_string();
        if !body.contains(REVERSE_PAIR) {
            return body.to_string();
        }
        replace_reverse_sgr(body)
    }

    /// What a read left cut short, when no more will come.
    pub fn flush(&mut self) -> String {
        std::mem::take(&mut self.partial)
    }
}

fn replace_reverse_sgr(body: &str) -> String {
    let bytes = body.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut last = 0usize;
    let mut i = 0usize;
    while i + 2 < len {
        if bytes[i] == 0x1b && bytes[i + 1] == b'[' {
            let param_start = i + 2;
            let mut j = param_start;
            while j < len && (bytes[j].is_ascii_digit() || bytes[j] == b';' || bytes[j] == b':') {
                j += 1;
            }
            if j < len && bytes[j] == b'm' {
                let sgr_end = j + 1;
                let params = &body[param_start..j];
                if params.contains(REVERSE_PAIR) {
                    let codes: Vec<&str> = params.split(';').collect();
                    let mut groups: Vec<String> = Vec::new();
                    let mut at = 0usize;
                    while at < codes.len() {
                        let colour = if matches!(codes[at], "38" | "48" | "58") {
                            match codes.get(at + 1).copied() {
                                Some("2") => 5,
                                Some("5") => 3,
                                _ => 1,
                            }
                        } else {
                            1
                        };
                        let end = (at + colour).min(codes.len());
                        groups.push(codes[at..end].join(";"));
                        at += colour;
                    }
                    if let Some(fg) = groups.iter().position(|g| g == "38;2;0;0;0") {
                        if groups.get(fg + 1).map(String::as_str) == Some("48;2;255;255;255") {
                            out.push_str(&body[last..i]);
                            groups.splice(fg..fg + 2, std::iter::once("7".to_string()));
                            out.push_str("\x1b[");
                            out.push_str(&groups.join(";"));
                            out.push('m');
                            last = sgr_end;
                        }
                    }
                }
                i = sgr_end;
            } else {
                i = j;
            }
        } else {
            i += 1;
        }
    }
    out.push_str(&body[last..]);
    out
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartupTakeResult {
    pub output: String,
    pub replies: String,
}

#[derive(Debug, Clone, Default)]
pub struct AttachStartupProbes {
    partial: String,
}

impl AttachStartupProbes {
    pub fn new() -> Self {
        Self::default()
    }

    /// `startup` says whether output so far is still the attach's setup: from its first real byte
    /// on, the rest of the read is the pane's and passes unchanged, whatever it holds.
    pub fn take<F: FnMut(&str) -> bool>(
        &mut self,
        data: &str,
        mut startup: F,
    ) -> StartupTakeResult {
        let rest = if self.partial.is_empty() {
            data.to_string()
        } else {
            let mut combined = std::mem::take(&mut self.partial);
            combined.push_str(data);
            combined
        };
        let mut output = String::new();
        let mut replies = String::new();
        let mut offset = 0usize;
        while offset < rest.len() {
            let slice = &rest[offset..];
            if let Some((query, reply)) = STARTUP_PROBES.iter().find(|(q, _)| slice.starts_with(q))
            {
                replies.push_str(reply);
                offset += query.len();
            } else if STARTUP_PROBES.iter().any(|(q, _)| q.starts_with(slice)) {
                self.partial = slice.to_string();
                break;
            } else if let Some(ch) = slice.chars().next() {
                let mut candidate = output.clone();
                candidate.push(ch);
                if startup(&candidate) {
                    output.push(ch);
                    offset += ch.len_utf8();
                } else {
                    output.push_str(slice);
                    break;
                }
            }
        }
        StartupTakeResult { output, replies }
    }

    pub fn flush(&mut self) -> String {
        std::mem::take(&mut self.partial)
    }
}

/// Hold only a possible trailing takeover diagnostic's words until exit confirms it.
#[derive(Debug, Clone, Default)]
pub struct AttachOutputTail {
    passed: String,
    tail: String,
}

impl AttachOutputTail {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn pending(&self) -> bool {
        !self.tail.is_empty()
    }

    pub fn complete(&self) -> bool {
        if self.passed.len() + self.tail.len() < TAKEN.len() {
            return false;
        }
        let combined = format!("{}{}", self.passed, self.tail);
        combined.starts_with(TAKEN)
    }

    pub fn push(&mut self, data: &str) -> String {
        let already = self.passed.len();
        let owned;
        let text: &str = if already == 0 && self.tail.is_empty() {
            data
        } else {
            owned = format!("{}{}{}", self.passed, self.tail, data);
            &owned
        };
        self.passed.clear();
        self.tail.clear();

        let bytes = text.as_bytes();
        let window_start = bytes.len().saturating_sub(TAKEN.len() + 4);
        let first_esc = bytes[window_start..]
            .iter()
            .position(|&b| b == 0x1b)
            .map(|p| window_start + p);
        let Some(mut esc) = first_esc else {
            return text[already..].to_string();
        };

        let mut start: Option<usize> = None;
        if let Some(full) = text.rfind(TAKEN) {
            let after = &bytes[full + TAKEN.len()..];
            if after.len() <= 4 && after.iter().all(|&b| b == b'\r' || b == b'\n') {
                start = Some(full);
            }
        }
        if start.is_none() {
            let prefix_start = bytes.len().saturating_sub(TAKEN.len() - 1);
            if esc < prefix_start {
                esc = match bytes[prefix_start..].iter().position(|&b| b == 0x1b) {
                    Some(p) => prefix_start + p,
                    None => bytes.len(),
                };
            }
            while esc < bytes.len() {
                if TAKEN.starts_with(&text[esc..]) {
                    start = Some(esc);
                    break;
                }
                esc = match bytes[esc + 1..].iter().position(|&b| b == 0x1b) {
                    Some(p) => esc + 1 + p,
                    None => bytes.len(),
                };
            }
        }

        let Some(start) = start else {
            return text[already..].to_string();
        };
        let words = start + (bytes.len() - start).min(TEARDOWN.len());
        self.passed = text[start..words].to_string();
        self.tail = text[words..].to_string();
        text[already..words].to_string()
    }

    pub fn flush(&mut self, taken: bool) -> String {
        let data = if taken && self.complete() {
            String::new()
        } else {
            std::mem::take(&mut self.tail)
        };
        self.passed.clear();
        self.tail.clear();
        data
    }
}
