use super::*;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PiProviderEntry {
    pub provider_id: String,
    pub display_name: String,
    pub auth_type: String,
    #[serde(default)] pub sources: Vec<String>,
    #[serde(default)] pub base_url: Option<String>,
    #[serde(default)] pub api: Option<String>,
    #[serde(default)] pub configured_models: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PiConfigSummary {
    #[serde(default)] pub default_model: Option<String>,
    #[serde(default)] pub enabled_models: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PiProvidersResponse {
    pub providers: Vec<PiProviderEntry>,
    pub config_summary: PiConfigSummary,
    #[serde(default)] pub warning: Option<String>,
}

/// Strictly minimal deserialization for `~/.pi/agent/auth.json` (zero secret fields).
#[derive(Debug, Deserialize)]
struct PiAuthEntryMeta { #[serde(rename = "type", default)] auth_type: Option<String> }

/// Strictly minimal deserialization for `~/.pi/agent/models.json` (zero secret fields).
#[derive(Debug, Default, Deserialize)]
struct PiModelsFileMeta { #[serde(default)] providers: BTreeMap<String, PiModelsProviderMeta> }

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PiModelsProviderMeta {
    #[serde(default)] name: Option<String>,
    #[serde(default)] base_url: Option<String>,
    #[serde(default)] api: Option<String>,
    #[serde(default)] models: Vec<PiModelIdMeta>,
}

#[derive(Debug, Deserialize)]
struct PiModelIdMeta { #[serde(default)] id: Option<String> }

#[derive(Debug, Default)]
struct PiProviderAccum {
    auth_type: Option<String>, display_name: Option<String>, base_url: Option<String>,
    api: Option<String>, sources: Vec<String>, configured_models: Vec<String>,
}

fn push_source(acc: &mut PiProviderAccum, source: &str) {
    if !acc.sources.iter().any(|s| s == source) { acc.sources.push(source.to_string()); }
}

/// Strip optional userinfo (`user:pass@`), query string (`?...`), and fragment (`#...`).
pub(crate) fn sanitize_pi_base_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() { return None; }
    let no_frag = trimmed.split('#').next().unwrap_or(trimmed);
    let no_query = no_frag.split('?').next().unwrap_or(no_frag);
    let sanitized = if let Some((scheme, rest)) = no_query.split_once("://") {
        let (authority, path) = match rest.find('/') {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, ""),
        };
        let host = authority.rsplit_once('@').map(|(_, h)| h).unwrap_or(authority);
        format!("{scheme}://{host}{path}")
    } else {
        no_query.to_string()
    };
    (!sanitized.trim().is_empty()).then_some(sanitized)
}

fn normalize_auth_type(raw: Option<String>) -> Option<String> {
    match raw?.trim().to_ascii_lowercase().as_str() {
        "" => None,
        "api_key" | "apikey" | "api-key" => Some("api_key".to_string()),
        "oauth" => Some("oauth".to_string()),
        other => Some(other.to_string()),
    }
}

const THINKING_SUFFIXES: [&str; 7] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];

/// Split an optional trailing `:thinking` suffix without breaking `/` in model ids.
pub(crate) fn strip_pi_thinking_suffix(raw: &str) -> (&str, Option<&str>) {
    let trimmed = raw.trim();
    if let Some((base, suffix)) = trimmed.rsplit_once(':') {
        let low = suffix.trim().to_ascii_lowercase();
        if THINKING_SUFFIXES.contains(&low.as_str()) && !base.trim().is_empty() {
            return (base.trim(), Some(suffix.trim()));
        }
    }
    (trimmed, None)
}

/// Read raw `enabledModels` string array from `settings.json` (`None` when absent/invalid).
pub(crate) fn read_pi_raw_enabled_models(settings_path: &FsPath) -> Option<Vec<String>> {
    let val = serde_json::from_slice::<Value>(&std::fs::read(settings_path).ok()?).ok()?;
    let arr = val.get("enabledModels")?.as_array()?;
    Some(arr.iter().filter_map(Value::as_str).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect())
}

/// Case-insensitive glob matcher supporting `*` and `?`.
pub(crate) fn pi_glob_match(pattern: &str, text: &str) -> bool {
    let (p, t): (Vec<char>, Vec<char>) = (pattern.to_ascii_lowercase().chars().collect(), text.to_ascii_lowercase().chars().collect());
    let (mut pi, mut ti, mut star_idx, mut match_idx) = (0usize, 0usize, None::<usize>, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) { pi += 1; ti += 1; }
        else if pi < p.len() && p[pi] == '*' { star_idx = Some(pi); match_idx = ti; pi += 1; }
        else if let Some(si) = star_idx { pi = si + 1; match_idx += 1; ti = match_idx; }
        else { return false; }
    }
    while pi < p.len() && p[pi] == '*' { pi += 1; }
    pi == p.len()
}

fn qualify_with_provider(pid: &str, mut opt: RuntimeModelOption) -> RuntimeModelOption {
    let prefix = format!("{pid}/");
    if !opt.id.to_ascii_lowercase().starts_with(&prefix.to_ascii_lowercase()) { opt.id = format!("{pid}/{}", opt.id); }
    opt
}

fn collect_pi_builtin_rows(user_home: &FsPath) -> Vec<(String, RuntimeModelOption)> {
    let releases = user_home.join(".pi").join("agent").join("install").join("releases");
    let Some(release) = pi_pick_newest_release(&releases) else { return Vec::new(); };
    let data_dir = release.join("node_modules/@earendil-works/pi-ai/dist/providers/data");
    let mut rows = Vec::new();
    for entry in std::fs::read_dir(&data_dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") { continue; }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else { continue; };
        let Ok(val) = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()).ok_or(()) else { continue; };
        for (_api, models) in val.as_object().into_iter().flatten() {
            for (key, model) in models.as_object().into_iter().flatten() {
                if let Some(opt) = pi_model_json_to_option(model, key.split_once(':').map(|(_, r)| r)) {
                    rows.push((stem.to_string(), opt));
                }
            }
        }
    }
    rows
}

/// Resolve `pi` available models strictly from `~/.pi/agent/settings.json` `enabledModels`.
/// Never invokes `pi --list-models`; returns `[]` when `enabledModels` is absent or empty.
pub(crate) fn resolve_pi_scoped_models(user_home: &FsPath) -> Vec<RuntimeModelOption> {
    let pi_dir = crate::providers::pi::pi_family_dir(user_home, AgentKind::Pi);
    let Some(raw_list) = read_pi_raw_enabled_models(&pi_dir.join("settings.json")) else { return Vec::new(); };
    if raw_list.is_empty() { return Vec::new(); }

    let mut catalog: Vec<RuntimeModelOption> = Vec::new();
    let mut push_catalog = |pid: String, opt: RuntimeModelOption| {
        let qualified = qualify_with_provider(&pid, opt);
        if !catalog.iter().any(|e| e.id.eq_ignore_ascii_case(&qualified.id)) { catalog.push(qualified); }
    };
    for (pid, opt) in pi_models_store_rows_in(&pi_dir) { push_catalog(pid, opt); }
    for (pid, opt) in pi_host_models_rows_in(&pi_dir) { push_catalog(pid, opt); }
    for (pid, opt) in collect_pi_builtin_rows(user_home) { push_catalog(pid, opt); }

    let mut out: Vec<RuntimeModelOption> = Vec::new();
    let mut push_out = |opt: RuntimeModelOption| {
        if !out.iter().any(|e| e.id.eq_ignore_ascii_case(&opt.id)) { out.push(opt); }
    };
    for raw in raw_list {
        let (base, _) = strip_pi_thinking_suffix(&raw);
        if base.is_empty() { continue; }
        if base.contains('*') || base.contains('?') {
            for c in &catalog { if pi_glob_match(base, &c.id) { push_out(c.clone()); } }
            continue;
        }
        if let Some(found) = catalog.iter().find(|c| c.id.eq_ignore_ascii_case(base)) {
            push_out(found.clone());
        } else if !base.contains('/') {
            let matches: Vec<_> = catalog.iter().filter(|c| c.id.split_once('/').is_some_and(|(_, m)| m.eq_ignore_ascii_case(base))).collect();
            if matches.len() == 1 { push_out(matches[0].clone()); }
            else { push_out(RuntimeModelOption { id: base.to_string(), ..Default::default() }); }
        } else {
            push_out(RuntimeModelOption { id: base.to_string(), ..Default::default() });
        }
    }
    out
}

/// Read-only collector for `GET /api/v1/agents/pi/providers` (zero secrets).
pub(crate) fn collect_pi_providers(pi_dir: &FsPath) -> PiProvidersResponse {
    let mut warnings: Vec<String> = Vec::new();
    let mut acc: BTreeMap<String, PiProviderAccum> = BTreeMap::new();

    let auth_path = pi_dir.join("auth.json");
    if auth_path.exists() {
        match std::fs::read_to_string(&auth_path) {
            Ok(text) => match serde_json::from_str::<BTreeMap<String, PiAuthEntryMeta>>(&text) {
                Ok(entries) => for (pid, entry) in entries {
                    let pid = pid.trim();
                    if pid.is_empty() { continue; }
                    let item = acc.entry(pid.to_string()).or_default();
                    push_source(item, "auth_json");
                    if item.auth_type.is_none() { item.auth_type = normalize_auth_type(entry.auth_type); }
                },
                Err(_) => warnings.push("auth.json parse failed; skipped".to_string()),
            },
            Err(_) => warnings.push("auth.json read failed; skipped".to_string()),
        }
    }

    let models_path = pi_dir.join("models.json");
    if models_path.exists() {
        match std::fs::read_to_string(&models_path) {
            Ok(text) => match serde_json::from_str::<PiModelsFileMeta>(&text) {
                Ok(parsed) => for (pid, meta) in parsed.providers {
                    let pid = pid.trim();
                    if pid.is_empty() { continue; }
                    let item = acc.entry(pid.to_string()).or_default();
                    push_source(item, "models_json");
                    if let Some(n) = meta.name.filter(|s| !s.trim().is_empty()) { item.display_name = Some(n); }
                    if let Some(u) = meta.base_url.as_deref().and_then(sanitize_pi_base_url) { item.base_url = Some(u); }
                    if let Some(a) = meta.api.filter(|s| !s.trim().is_empty()) { item.api = Some(a); }
                    for m in meta.models { if let Some(id) = m.id.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) { item.configured_models.push(id); } }
                },
                Err(_) => warnings.push("models.json parse failed; skipped".to_string()),
            },
            Err(_) => warnings.push("models.json read failed; skipped".to_string()),
        }
    }

    let settings_path = pi_dir.join("settings.json");
    let (mut default_model, mut enabled_models) = (None, Vec::new());
    if settings_path.exists() {
        match std::fs::read_to_string(&settings_path) {
            Ok(text) => match serde_json::from_str::<Value>(&text) {
                Ok(val) => {
                    default_model = val.get("defaultModel").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
                    if let Some(arr) = val.get("enabledModels").and_then(Value::as_array) {
                        enabled_models = arr.iter().filter_map(Value::as_str).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
                    }
                    for raw in &enabled_models {
                        let (base, _) = strip_pi_thinking_suffix(raw);
                        if let Some((pid, m)) = base.split_once('/') { if let Some(item) = acc.get_mut(pid) {
                            let m = m.trim();
                            if !m.is_empty() && !m.contains('*') && !m.contains('?') { item.configured_models.push(m.to_string()); } }
                        }
                    }
                }
                Err(_) => warnings.push("settings.json parse failed; skipped".to_string()),
            },
            Err(_) => warnings.push("settings.json read failed; skipped".to_string()),
        }
    }

    let providers = acc.into_iter().map(|(provider_id, mut item)| {
        item.configured_models.sort();
        item.configured_models.dedup();
        let display_name = item.display_name.filter(|s| !s.trim().is_empty()).unwrap_or_else(|| provider_id.clone());
        let auth_type = item.auth_type.unwrap_or_else(|| "models_json".to_string());
        PiProviderEntry { provider_id, display_name, auth_type, sources: item.sources, base_url: item.base_url, api: item.api, configured_models: item.configured_models }
    }).collect();

    PiProvidersResponse {
        providers,
        config_summary: PiConfigSummary { default_model, enabled_models },
        warning: (!warnings.is_empty()).then(|| warnings.join("; ")),
    }
}

/// `GET /api/v1/agents/pi/providers` — strictly read-only summary of Pi providers.
pub async fn list_pi_providers(State(state): State<AppState>) -> Result<Json<PiProvidersResponse>, ApiError> {
    let pi_dir = crate::providers::pi::pi_family_dir(&state.config.user_home, AgentKind::Pi);
    Ok(Json(collect_pi_providers(&pi_dir)))
}
