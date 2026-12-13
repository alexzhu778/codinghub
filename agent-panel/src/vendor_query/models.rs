use crate::models::{AgentKind, FetchedModelDetail};
use serde_json::Value;
use std::collections::HashMap;


#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointProbeKind {
    Gemini,
    Anthropic,
    OpenAi,
}


pub fn classify_endpoint_probe(
    agent: AgentKind,
    base_url: &str,
    provider_options: &HashMap<String, String>,
) -> EndpointProbeKind {
    let lower = base_url.trim().to_ascii_lowercase();
    let pi_protocol = provider_options
        .get("piApiProtocol")
        .map(|s| s.trim())
        .unwrap_or("");
    let kimi_type = provider_options
        .get("kimiProviderType")
        .map(|s| s.trim())
        .unwrap_or("");

    if agent == AgentKind::Gemini
        || agent == AgentKind::Antigravity
        || pi_protocol == "google-generative-ai"
    {
        EndpointProbeKind::Gemini
    } else if agent == AgentKind::Claude
        || lower.contains("/anthropic")
        || lower.contains("api.kimi.com/coding")
        || pi_protocol == "anthropic-messages"
        || kimi_type == "anthropic"
    {
        EndpointProbeKind::Anthropic
    } else {
        EndpointProbeKind::OpenAi
    }
}


pub fn build_endpoint_probe_url(
    agent: AgentKind,
    base_url: &str,
    provider_options: &HashMap<String, String>,
) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    let lower = trimmed.to_ascii_lowercase();

    match classify_endpoint_probe(agent, trimmed, provider_options) {
        EndpointProbeKind::Gemini => {
            if lower.ends_with("/v1beta") {
                format!("{trimmed}/models")
            } else {
                format!("{trimmed}/v1beta/models")
            }
        }
        EndpointProbeKind::Anthropic => {
            if lower.ends_with("/v1") {
                format!("{trimmed}/models")
            } else {
                format!("{trimmed}/v1/models")
            }
        }
        EndpointProbeKind::OpenAi => {
            if lower.contains("/v1") || lower.contains("/v4") || lower.contains("/paas") {
                format!("{trimmed}/models")
            } else {
                format!("{trimmed}/v1/models")
            }
        }
    }
}


pub(crate) fn default_base_url_for_agent(
    agent: AgentKind,
    provider_options: &HashMap<String, String>,
) -> &'static str {
    match agent {
        AgentKind::Claude => "https://api.anthropic.com",
        AgentKind::Codex => "https://api.openai.com/v1",
        AgentKind::Gemini | AgentKind::Antigravity => "https://generativelanguage.googleapis.com",
        AgentKind::Zcode => crate::providers::zcode::DEFAULT_BASE_URL,
        AgentKind::Grok => "https://api.x.ai/v1",
        AgentKind::Copilot => "https://api.githubcopilot.com",
        AgentKind::Kimi => "https://api.moonshot.cn/v1",
        AgentKind::Pi | AgentKind::Omp => {
            match provider_options.get("piApiProtocol").map(|s| s.trim()) {
                Some("anthropic-messages") => "https://api.anthropic.com",
                Some("google-generative-ai") => "https://generativelanguage.googleapis.com",
                _ => {
                    // C676 #4: a Pi-family card with no stored base_url but
                    // a native builtin provider id probes its official
                    // builtin endpoint — never the OpenAI fallback.
                    let provider_id = provider_options
                        .get("piProviderId")
                        .or_else(|| provider_options.get("providerId"))
                        .map(|s| s.trim())
                        .filter(|s| !s.is_empty());
                    match provider_id
                        .and_then(crate::providers::pi::builtin_default_base_url)
                    {
                        Some(default) => default,
                        None => "https://api.openai.com/v1",
                    }
                }
            }
        }
        AgentKind::Devin => "https://api.devin.ai/v1",
        AgentKind::Muse => "https://api.openai.com/v1",
        AgentKind::Opencode => "https://opencode.ai/zen/v1",
    }
}


/// Known vendor-specific suffixes that hide a plain OpenAI-compatible `/models`
/// listing one level above. Longer, more specific suffixes must come first.
pub(crate) const KNOWN_COMPAT_SUFFIXES: &[&str] = &[
    "/api/coding/paas/v4",
    "/api/plan/v3",
    "/api/coding/v3",
    "/api/compatible",
    "/zen/go/v1",
    "/zen/v1",
    "/api/claudecode",
    "/api/anthropic",
    "/apps/anthropic",
    "/api/coding",
    "/api/plan",
    "/zen/go",
    "/zen",
    "/claudecode",
    "/anthropic",
    "/step_plan",
    "/coding",
    "/claude",
];


pub fn build_models_probe_candidates(
    agent: AgentKind,
    base_url: &str,
    provider_options: &HashMap<String, String>,
    models_url_override: Option<&str>,
) -> Vec<(String, EndpointProbeKind)> {
    let trimmed = base_url.trim().trim_end_matches('/');
    let lower = trimmed.to_ascii_lowercase();
    let primary_kind = classify_endpoint_probe(agent, trimmed, provider_options);
    let primary_url = build_endpoint_probe_url(agent, trimmed, provider_options);

    let mut out: Vec<(String, EndpointProbeKind)> = Vec::new();
    let mut push_unique = |url: String, kind: EndpointProbeKind| {
        if !out.iter().any(|(u, _)| u == &url) {
            out.push((url, kind));
        }
    };
    // An explicit models URL override (e.g. DeepSeek Anthropic endpoint's
    // `https://api.deepseek.com/models`) always gets the first probe slot.
    if let Some(ov) = models_url_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_end_matches('/'))
        .filter(|s| !s.is_empty())
    {
        push_unique(ov.to_string(), EndpointProbeKind::OpenAi);
    }
    push_unique(primary_url, primary_kind);

    for suffix in KNOWN_COMPAT_SUFFIXES {
        if lower.ends_with(suffix) {
            let stripped = trimmed[..trimmed.len() - suffix.len()].trim_end_matches('/');
            if !stripped.is_empty() {
                if *suffix == "/api/coding/paas/v4" {
                    push_unique(
                        format!("{stripped}/api/paas/v4/models"),
                        EndpointProbeKind::OpenAi,
                    );
                }
                push_unique(format!("{stripped}/v1/models"), EndpointProbeKind::OpenAi);
                push_unique(format!("{stripped}/models"), EndpointProbeKind::OpenAi);
            }
            break;
        }
    }

    if !lower.ends_with("/v1") && !lower.contains("/v1beta") {
        push_unique(format!("{trimmed}/v1/models"), EndpointProbeKind::OpenAi);
    }
    push_unique(format!("{trimmed}/models"), EndpointProbeKind::OpenAi);

    out
}


pub(crate) fn parse_u64_field(item: &Value, keys: &[&str]) -> Option<u64> {
    keys.iter().find_map(|key| {
        item.get(*key).and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
        })
    })
}


pub(crate) fn extract_input_modalities(item: &Value) -> Option<Vec<String>> {
    let arr = item
        .get("architecture")
        .and_then(|a| a.get("input_modalities"))
        .or_else(|| item.get("input_modalities"))
        .or_else(|| item.get("modalities").and_then(|m| m.get("input")))
        .and_then(Value::as_array)?;
    let mut out: Vec<String> = Vec::new();
    for v in arr {
        let s = v.as_str().map(str::trim).unwrap_or("").to_ascii_lowercase();
        // Keep only modalities the panel models ("text" / "image"), normalized.
        if (s == "text" || s == "image") && !out.iter().any(|m| m == &s) {
            out.push(s);
        }
    }
    (!out.is_empty()).then_some(out)
}


pub(crate) fn extract_reasoning_flag(item: &Value) -> Option<bool> {
    if let Some(b) = item.get("reasoning").and_then(Value::as_bool) {
        return Some(b);
    }
    if let Some(b) = item
        .get("capabilities")
        .and_then(|c| c.get("reasoning"))
        .and_then(Value::as_bool)
    {
        return Some(b);
    }
    // Structured reasoning-level listing (e.g. zhipu Codex `/api/v1/models`):
    // presence of the array itself decides — non-empty means reasoning-capable.
    if let Some(levels) = item
        .get("supported_reasoning_levels")
        .and_then(Value::as_array)
    {
        return Some(!levels.is_empty());
    }
    item.get("supported_parameters")
        .and_then(Value::as_array)
        .map(|params| {
            params.iter().any(|p| {
                p.as_str().map(str::trim).is_some_and(|s| {
                    s.eq_ignore_ascii_case("reasoning")
                        || s.eq_ignore_ascii_case("include_reasoning")
                })
            })
        })
}


/// Normalized supported reasoning effort levels from an upstream model entry
/// (e.g. zhipu Codex `/api/v1/models`). Elements may be objects carrying an
/// `effort` string (`{"effort": "low", "description": "..."}`) or plain
/// strings (`"low"`); values are trimmed, lowercased and de-duplicated in
/// order. Returns `None` when the key is absent (an empty array yields
/// `Some(vec![])` so callers can distinguish "none supported" from unknown).
pub(crate) fn extract_reasoning_levels(item: &Value) -> Option<Vec<String>> {
    fn normalize_levels(arr: &[Value]) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for level in arr {
            let raw = level
                .get("effort")
                .and_then(Value::as_str)
                .or_else(|| level.as_str());
            let normalized = raw.map(str::trim).unwrap_or("").to_ascii_lowercase();
            if !normalized.is_empty() && !out.iter().any(|existing| existing == &normalized) {
                out.push(normalized);
            }
        }
        out
    }
    // 既有来源：zhipu Codex `/api/v1/models` 的 `supported_reasoning_levels`。
    let supported = item
        .get("supported_reasoning_levels")
        .and_then(Value::as_array)
        .map(|arr| normalize_levels(arr));
    if let Some(levels) = supported.as_ref().filter(|levels| !levels.is_empty()) {
        return Some(levels.clone());
    }
    // 阶段 137 S1（I-284）：OpenCode `/v1/models` 的实际格式
    // `capabilities.reasoning.effort`（字符串数组），同样 trim、lowercase、
    // 保序去重。既有来源缺失/为空时回退到该来源，两者皆缺失才返回 None。
    let capabilities = item
        .get("capabilities")
        .and_then(Value::as_object)
        .and_then(|obj| obj.get("reasoning"))
        .and_then(Value::as_object)
        .and_then(|obj| obj.get("effort"))
        .and_then(Value::as_array)
        .map(|arr| normalize_levels(arr));
    capabilities.or(supported)
}


/// Default reasoning effort level from an upstream model entry, trimmed,
/// lowercased; `None` when absent or blank.
pub(crate) fn extract_default_reasoning_level(item: &Value) -> Option<String> {
    item.get("default_reasoning_level")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
}


/// Parse an upstream `/models` listing into ordered model ids plus per-model
/// metadata. `models` and `model_details` are index-aligned.
pub fn extract_all_models_with_details(
    body: &[u8],
    strip_models_prefix: bool,
) -> (Vec<String>, Vec<FetchedModelDetail>) {
    let Ok(val) = serde_json::from_slice::<Value>(body) else {
        return (Vec::new(), Vec::new());
    };
    let arr = val
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| val.get("models").and_then(Value::as_array))
        .or_else(|| val.as_array());
    let Some(items) = arr else {
        return (Vec::new(), Vec::new());
    };
    let mut models = Vec::new();
    let mut details = Vec::new();
    for item in items {
        let raw_id = if let Some(s) = item.as_str() {
            Some(s)
        } else {
            item.get("id")
                .or_else(|| item.get("slug"))
                .or_else(|| item.get("name"))
                .and_then(Value::as_str)
        };
        if let Some(id_raw) = raw_id.map(str::trim).filter(|s| !s.is_empty()) {
            let id = if strip_models_prefix {
                id_raw.strip_prefix("models/").unwrap_or(id_raw).trim()
            } else {
                id_raw
            };
            if id.is_empty() || models.iter().any(|existing| existing == id) {
                continue;
            }
            let name = item
                .get("display_name")
                .or_else(|| item.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            models.push(id.to_string());
            details.push(FetchedModelDetail {
                id: id.to_string(),
                name,
                reasoning: extract_reasoning_flag(item),
                input: extract_input_modalities(item),
                context_window: parse_u64_field(
                    item,
                    &[
                        "context_length",
                        "context_window",
                        "max_context_length",
                        "input_token_limit",
                    ],
                ),
                max_tokens: parse_u64_field(
                    item,
                    &[
                        "max_output_tokens",
                        "max_tokens",
                        "max_completion_tokens",
                        "output_token_limit",
                    ],
                ),
                reasoning_levels: extract_reasoning_levels(item),
                default_reasoning_level: extract_default_reasoning_level(item),
            });
            if models.len() >= 500 {
                break;
            }
        }
    }
    (models, details)
}


pub fn extract_all_models(body: &[u8], strip_models_prefix: bool) -> Vec<String> {
    extract_all_models_with_details(body, strip_models_prefix).0
}


pub(crate) fn attach_probe_headers(
    mut request: reqwest::RequestBuilder,
    probe_kind: EndpointProbeKind,
    api_key: Option<&str>,
    provider_options: &HashMap<String, String>,
) -> reqwest::RequestBuilder {
    request = request.header(reqwest::header::ACCEPT, "application/json");
    match probe_kind {
        EndpointProbeKind::Gemini => {
            if let Some(key) = api_key {
                request = request.header("x-goog-api-key", key);
            }
        }
        EndpointProbeKind::Anthropic => {
            request = request.header("anthropic-version", "2023-06-01");
            if let Some(key) = api_key {
                let auth_token_first = provider_options
                    .get("claudeAuthMode")
                    .is_some_and(|m| m.trim().eq_ignore_ascii_case("auth_token"));
                if auth_token_first {
                    request = request
                        .header(reqwest::header::AUTHORIZATION, format!("Bearer {key}"))
                        .header("x-api-key", key);
                } else {
                    request = request
                        .header("x-api-key", key)
                        .header(reqwest::header::AUTHORIZATION, format!("Bearer {key}"));
                }
            }
        }
        EndpointProbeKind::OpenAi => {
            if let Some(key) = api_key {
                request = request.header(reqwest::header::AUTHORIZATION, format!("Bearer {key}"));
            }
        }
    }
    request
}
