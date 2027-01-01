use serde::{Deserialize, Serialize};

pub const TOOL_OUTPUT_CHARS: usize = 4000;
pub const WHOLE_OUTPUT_CHARS: usize = 16_000;

const WHOLE_OUTPUT_TOOLS: &[&str] = &["create_goal", "update_goal", "get_goal"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolPart {
    pub name: String,
    pub output: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_size: Option<usize>,
}

fn is_whole_output_tool(name: &str) -> bool {
    WHOLE_OUTPUT_TOOLS.contains(&name)
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

fn slice_utf16_prefix(s: &str, max_units: usize) -> &str {
    let mut units = 0usize;
    for (byte_idx, ch) in s.char_indices() {
        let ch_units = ch.len_utf16();
        if units + ch_units > max_units {
            return &s[..byte_idx];
        }
        units += ch_units;
    }
    s
}

/// Trims a tool's output to the configured character limit, setting `output_ref` and `output_size`
/// when truncated. Matches `server/tool-output.ts`.
pub fn trim_output(tool: &mut ToolPart, output: &str, reference: &str, full_size: Option<usize>) {
    let limit = if is_whole_output_tool(&tool.name) {
        WHOLE_OUTPUT_CHARS
    } else {
        TOOL_OUTPUT_CHARS
    };
    let size = full_size.unwrap_or_else(|| utf16_len(output));
    if size <= limit {
        tool.output = output.to_string();
        return;
    }
    let prefix = slice_utf16_prefix(output, limit);
    tool.output = format!("{prefix}\n… trimmed");
    tool.output_ref = Some(reference.to_string());
    tool.output_size = Some(size);
}
