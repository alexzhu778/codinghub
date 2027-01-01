use super::*;


/// Borrowed view used by the same-provider mutex grouping in
/// [`annotate_pi_live_status_with`] (keyed by `(agent, provider_id)` —
/// stage-049: Pi and Omp judge their own directories independently).
pub(super) type PiCardGroup<'a> =
    HashMap<(AgentKind, &'a str), Vec<(usize, &'a ProfileSummary, &'a Option<String>)>>;


/// I-064 same-provider live-status annotation — the single shared judgment
/// (C026 invariant) behind `list/get/create/update/activate/pi-attach/
/// pi-detach` and the rotate snapshot. Stage-049 extends it to the whole
/// Pi family: for every `agent ∈ {Pi, Omp} && auth_kind == ApiKey` card it
/// fills `pi_provider_id` (resolved from the payload via
/// `resolve_provider_and_api`) and `pi_live_enabled`, where `Some(true)`
/// requires the host `<agent_dir>/auth.json` key for that provider to equal
/// the card's decrypted key (Pi reads `~/.pi/agent/auth.json`, Omp reads
/// `~/.omp/agent/auth.json` — physically isolated dirs, never cross-read)
/// AND the card to be the unique winner among same-`(agent, provider_id)`
/// cards (priority: `is_active_default` → newest `updated_at` → smallest
/// `id`, so duplicates stay deterministic). Same-provider cards that lose
/// get `Some(false)`; non-Pi-family / non-API-key cards keep both fields
/// `None` (omitted on the wire). Decryption failures degrade to `None`/`None`
/// for that card only. Plaintext keys exist purely in memory here and are
/// never logged or serialized.
pub(crate) fn annotate_pi_live_status_with(
    db: &Db,
    crypto: &CryptoService,
    user_home: &FsPath,
    profiles: &mut [ProfileSummary],
) {
    let is_family_api_card = |p: &ProfileSummary| {
        p.auth_kind == AuthKind::ApiKey && matches!(p.agent, AgentKind::Pi | AgentKind::Omp)
    };
    if !profiles.iter().any(is_family_api_card) {
        return;
    }
    // One keys map per agent directory, read only when that family branch
    // actually has cards (Pi and Omp dirs are physically isolated).
    let pi_keys = std::cell::OnceCell::new();
    let omp_keys = std::cell::OnceCell::new();
    let live_keys_for = |agent: AgentKind| -> &HashMap<String, Option<String>> {
        match agent {
            AgentKind::Omp => omp_keys.get_or_init(|| {
                crate::providers::pi::read_pi_auth_provider_keys_in(
                    &crate::providers::pi::pi_family_dir(user_home, AgentKind::Omp),
                )
            }),
            _ => pi_keys.get_or_init(|| {
                crate::providers::pi::read_pi_auth_provider_keys_in(
                    &crate::providers::pi::pi_family_dir(user_home, AgentKind::Pi),
                )
            }),
        }
    };

    // (profiles index, agent, provider_id, decrypted card key) per Pi-family
    // API-key card.
    let mut cards: Vec<(usize, AgentKind, String, Option<String>)> = Vec::new();
    for (idx, summary) in profiles.iter().enumerate() {
        if !is_family_api_card(summary) {
            continue;
        }
        let agent = summary.agent;
        let resolved = db
            .get_profile(&summary.id)
            .ok()
            .flatten()
            .and_then(|row| decrypt_row_payload_with(crypto, &row).ok())
            .map(|payload| {
                let (pid, _) = crate::providers::pi::resolve_provider_and_api(&payload);
                let key = payload
                    .api_key
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                (pid, key)
            });
        let Some((provider_id, key)) = resolved else {
            continue;
        };
        cards.push((idx, agent, provider_id, key));
    }
    for (idx, _, provider_id, _) in &cards {
        profiles[*idx].pi_provider_id = Some(provider_id.clone());
    }

    // One winner per (agent, provider id): the card whose key equals the
    // live key on disk in that agent's own directory, with
    // `is_active_default` first, then newest `updated_at`, then smallest
    // `id` (stable tie-break for identical duplicate cards).
    let mut winner: HashMap<(AgentKind, String), usize> = HashMap::new();
    {
        let mut per_pid: PiCardGroup<'_> = HashMap::new();
        for (idx, agent, pid, key) in &cards {
            per_pid
                .entry((*agent, pid.as_str()))
                .or_default()
                .push((*idx, &profiles[*idx], key));
        }
        for ((agent, pid), group) in per_pid {
            let live_key = live_keys_for(agent).get(pid);
            let candidates: Vec<usize> = group
                .iter()
                .filter(|(_, _, key)| {
                    matches!(
                        (live_key, *key),
                        (Some(Some(live)), Some(card)) if live == card
                    )
                })
                .map(|(idx, _, _)| *idx)
                .collect();
            if candidates.is_empty() {
                continue;
            }
            let best = candidates.into_iter().min_by(|a, b| {
                let sa = &profiles[*a];
                let sb = &profiles[*b];
                sb.is_active_default
                    .cmp(&sa.is_active_default)
                    .then_with(|| sb.updated_at.cmp(&sa.updated_at))
                    .then_with(|| sa.id.cmp(&sb.id))
            });
            if let Some(best) = best {
                winner.insert((agent, pid.to_string()), best);
            }
        }
    }

    for (idx, agent, pid, _) in &cards {
        profiles[*idx].pi_live_enabled =
            Some(winner.get(&(*agent, pid.clone())).copied() == Some(*idx));
    }
}


/// `AppState` convenience wrapper over [`annotate_pi_live_status_with`] for
/// the HTTP handlers.
pub(crate) fn annotate_pi_live_status(state: &AppState, profiles: &mut [ProfileSummary]) {
    annotate_pi_live_status_with(&state.db, &state.crypto, &state.config.user_home, profiles);
}


/// Annotate a single summary in place (single-card handlers).
pub(crate) fn annotate_pi_live_status_one(state: &AppState, summary: &mut ProfileSummary) {
    let mut one = vec![summary.clone()];
    annotate_pi_live_status(state, &mut one);
    if let Some(annotated) = one.pop() {
        *summary = annotated;
    }
}


/// 074 S1 (T256)：宿主默认目录元数据运行态派生标注（零网络、零密钥泄露）。
/// 仅对五家零拷贝平台的 OAuth 卡生效：以内置坑位 id 前缀
/// (`builtin-host-*`) 或解密零 token 指针解析结果判定宿主默认，命中则设
/// `isHostDefault = true`，并只读探测宿主旧第三方 API 残留
/// （`inspect_host_api_remnants`，D-021 口径）非空时填充
/// `hostApiRemnants`。纯派生：永不写库、永不落任何密钥内容。
pub(crate) fn annotate_host_default_metadata_one(state: &AppState, summary: &mut ProfileSummary) {
    if summary.auth_kind != AuthKind::OAuth || !ZERO_COPY_AGENTS.contains(&summary.agent) {
        return;
    }
    let is_host_default = crate::api::system::is_builtin_host_profile_id(&summary.id)
        || state
            .db
            .get_profile(&summary.id)
            .ok()
            .flatten()
            .and_then(|row| decrypt_row_payload(state, &row).ok())
            .and_then(|payload| {
                resolve_account_dir(summary.agent, &payload, &state.config.user_home)
            })
            .map(|resolved| matches!(resolved, Ok((_, true))))
            .unwrap_or(false);
    if !is_host_default {
        return;
    }
    summary.is_host_default = Some(true);
    let remnants = inspect_host_api_remnants(summary.agent, &state.config.user_home);
    if !remnants.is_empty() {
        summary.host_api_remnants = Some(remnants);
    }
}


/// 074 S1：批量标注（`list_profiles` 列表路径；单卡标注恒实时重算）。
pub(crate) fn annotate_host_default_metadata(state: &AppState, profiles: &mut [ProfileSummary]) {
    for summary in profiles.iter_mut() {
        annotate_host_default_metadata_one(state, summary);
    }
}


// ---- I-064 local model sources: models-store.json / builtin catalog / CLI rows ----

/// T582/I-305：按 pi 官方 `getSupportedThinkingLevels`（`pi-ai/dist/models.js`）
/// 从 `thinkingLevelMap` 推导可选思考等级：
/// - 模型不支持推理（`reasoning == Some(false)`）→ 仅 `["off"]`；
/// - 映射值为 `null` → 该等级不支持；
/// - `xhigh` / `max` 必须明确列出（且非 `null`）才支持；
/// - 其余基础等级（`off/minimal/low/medium/high`）未列出的视为支持。
/// 无映射且推理未知时返回 `None`（调用方回落能力矩阵，与既有行为一致）；
/// 显式 `reasoning=true` 且无映射时返回基础五档。未知扩展键（非 null）仍按
/// 映射序追加在阶梯之后。结果为空 → `None`。
pub(super) fn pi_thinking_levels_from_map(
    map: Option<&serde_json::Map<String, Value>>,
    reasoning: Option<bool>,
) -> Option<Vec<String>> {
    const BASE: [&str; 5] = ["off", "minimal", "low", "medium", "high"];
    const LADDER: [&str; 7] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];
    if reasoning == Some(false) {
        return Some(vec!["off".to_string()]);
    }
    let Some(map) = map.filter(|m| !m.is_empty()) else {
        return (reasoning == Some(true)).then(|| BASE.iter().map(|s| s.to_string()).collect());
    };
    let mut levels: Vec<String> = Vec::new();
    for key in BASE {
        let supported = map.get(key).map_or(true, |v| !v.is_null());
        if supported {
            levels.push(key.to_string());
        }
    }
    for key in ["xhigh", "max"] {
        if map.get(key).is_some_and(|v| !v.is_null()) {
            levels.push(key.to_string());
        }
    }
    for (key, v) in map {
        if !v.is_null() && !LADDER.contains(&key.as_str()) {
            levels.push(key.clone());
        }
    }
    (!levels.is_empty()).then_some(levels)
}


/// Normalize one Pi model JSON entry (`models-store.json` item or builtin
/// catalog value) into a `RuntimeModelOption`; `fallback_id` covers builtin
/// catalog entries whose id only lives in the `"chat:<id>"` map key.
pub(super) fn pi_model_json_to_option(model: &Value, fallback_id: Option<&str>) -> Option<RuntimeModelOption> {
    let obj = model.as_object()?;
    let id = obj
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            fallback_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })?;
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Some(RuntimeModelOption {
        id,
        name,
        context_window: obj.get("contextWindow").and_then(Value::as_u64),
        reasoning_levels: pi_thinking_levels_from_map(
            obj.get("thinkingLevelMap").and_then(Value::as_object),
            obj.get("reasoning").and_then(Value::as_bool),
        ),
    })
}


/// Read-only rows `(provider_id, option)` from the host
/// `~/.pi/agent/models-store.json` (top-level provider map). Missing or bad
/// JSON → empty Vec.
/// Read-only rows `(provider_id, option)` from one Pi-family dir's
/// `models-store.json` (top-level provider map; stage-049 parameterized —
/// callers pass `pi_family_dir(user_home, agent)`). Missing or bad JSON →
/// empty Vec.
pub(super) fn pi_models_store_rows_in(dir: &FsPath) -> Vec<(String, RuntimeModelOption)> {
    let bytes = match std::fs::read(dir.join("models-store.json")) {
        Ok(bytes) => bytes,
        Err(_) => return Vec::new(),
    };
    let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
        return Vec::new();
    };
    let Some(providers) = val.as_object() else {
        return Vec::new();
    };
    let mut rows: Vec<(String, RuntimeModelOption)> = Vec::new();
    let mut seen: Vec<(String, String)> = Vec::new();
    for (pid, entry) in providers {
        let models = entry
            .get("models")
            .and_then(Value::as_array)
            .into_iter()
            .flatten();
        for model in models {
            let Some(option) = pi_model_json_to_option(model, None) else {
                continue;
            };
            if seen
                .iter()
                .any(|(p, id)| p == pid && id.eq_ignore_ascii_case(&option.id))
            {
                continue;
            }
            seen.push((pid.clone(), option.id.to_ascii_lowercase()));
            rows.push((pid.clone(), option));
        }
    }
    rows
}


/// I-064: read-only extraction from the host Pi `models-store.json`, exact
/// `provider_filter` match (`None` keeps every provider). Missing/bad file →
/// empty Vec; zero network.
pub(crate) fn pi_models_store_models(
    user_home: &FsPath,
    provider_filter: Option<&str>,
) -> Vec<RuntimeModelOption> {
    pi_models_store_rows_in(&crate::providers::pi::pi_family_dir(
        user_home,
        AgentKind::Pi,
    ))
    .into_iter()
    .filter(|(pid, _)| match provider_filter {
        Some(filter) => pid == filter,
        None => true,
    })
    .map(|(_, option)| option)
    .collect()
}


/// Semantic-version triple from a release directory name (`1.6.0`, `v1.6.0`);
/// anything non-numeric → `None` (caller falls back to mtime).
pub(super) fn parse_pi_release_version(name: &str) -> Option<(u64, u64, u64)> {
    let name = name.trim().trim_start_matches('v');
    let mut parts = name.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}


/// Release-candidate tuple for [`pi_pick_newest_release`]: `(version,
/// mtime, path)` — `version` is `None` for non-semver directory names.
pub(super) type PiReleaseCandidate = (
    Option<(u64, u64, u64)>,
    std::time::SystemTime,
    std::path::PathBuf,
);


/// Newest Pi release directory under `install/releases/`: highest semantic
/// version wins; directories without a parseable version compare by mtime
/// (and always lose against versioned ones).
pub(super) fn pi_pick_newest_release(releases_dir: &FsPath) -> Option<std::path::PathBuf> {
    let mut best: Option<PiReleaseCandidate> = None;
    for entry in std::fs::read_dir(releases_dir).ok()?.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let version = entry
            .file_name()
            .to_str()
            .and_then(parse_pi_release_version);
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        let better = match (&best, version) {
            (None, _) => true,
            (Some((best_version, _, _)), Some(v)) => match best_version {
                Some(bv) => v > *bv,
                None => true,
            },
            (Some((None, best_mtime, _)), None) => mtime > *best_mtime,
            (Some((Some(_), _, _)), None) => false,
        };
        if better {
            best = Some((version, mtime, path));
        }
    }
    best.map(|(_, _, path)| path)
}


/// I-064: read-only extraction from the newest Pi release's builtin catalog
/// `install/releases/<ver>/node_modules/@earendil-works/pi-ai/dist/providers/
/// data/<provider>.json` (shape `{ "<api>": { "chat:<id>": <model> } }`).
/// `provider_filter` is an exact provider-id match (`None` scans every data
/// file). Missing release tree / data file → empty Vec; zero network.
pub(crate) fn pi_builtin_catalog_models(
    user_home: &FsPath,
    provider_filter: Option<&str>,
) -> Vec<RuntimeModelOption> {
    let releases = user_home
        .join(".pi")
        .join("agent")
        .join("install")
        .join("releases");
    let Some(release) = pi_pick_newest_release(&releases) else {
        return Vec::new();
    };
    let data_dir = release
        .join("node_modules")
        .join("@earendil-works")
        .join("pi-ai")
        .join("dist")
        .join("providers")
        .join("data");

    let read_provider_file = |file_stem: &str| -> Vec<RuntimeModelOption> {
        let Ok(bytes) = std::fs::read(data_dir.join(format!("{file_stem}.json"))) else {
            return Vec::new();
        };
        let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
            return Vec::new();
        };
        let mut options: Vec<RuntimeModelOption> = Vec::new();
        for (_api, models) in val.as_object().into_iter().flatten() {
            for (key, model) in models.as_object().into_iter().flatten() {
                let fallback_id = key.split_once(':').map(|(_, rest)| rest);
                let Some(option) = pi_model_json_to_option(model, fallback_id) else {
                    continue;
                };
                if options
                    .iter()
                    .any(|existing| existing.id.eq_ignore_ascii_case(&option.id))
                {
                    continue;
                }
                options.push(option);
            }
        }
        options
    };

    match provider_filter {
        Some(filter) => read_provider_file(filter),
        None => {
            let mut options: Vec<RuntimeModelOption> = Vec::new();
            for entry in std::fs::read_dir(&data_dir).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }
                let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                for option in read_provider_file(stem) {
                    if options
                        .iter()
                        .any(|existing| existing.id.eq_ignore_ascii_case(&option.id))
                    {
                        continue;
                    }
                    options.push(option);
                }
            }
            options
        }
    }
}


/// Best-effort synchronous `<pi> --list-models` probe with a 5s poll budget
/// (child process killed-orphaned past the deadline). Test builds never
/// spawn the host binary — hermetic unit tests always run against tempdir
/// homes without a `pi` install, so the probe is skipped there.
pub(super) fn pi_cli_list_models_sync() -> Vec<PiCliModelRow> {
    // T890: never block page/runtime reads on the 5s `pi --list-models` CLI probe.
    Vec::new()
}


/// Spawn-and-hold implementation behind [`pi_cli_list_models_sync`]: stdout
/// and stderr are drained on concurrent threads (a chatty child can never
/// deadlock on a full pipe), and on deadline the child is explicitly
/// `kill()`ed + `wait()`ed so no orphan `pi` process survives the probe.
pub(super) fn run_pi_cli_list_models_with_timeout(binary: &str, timeout: Duration) -> Vec<PiCliModelRow> {
    use std::io::Read;
    let mut child = match std::process::Command::new(binary)
        .arg("--list-models")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return Vec::new(),
    };
    let mut stdout_pipe = child.stdout.take();
    let stdout_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = stdout_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let mut stderr_pipe = child.stderr.take();
    let stderr_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = stderr_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_status)) => {
                let stdout = stdout_thread.join().unwrap_or_default();
                let _ = stderr_thread.join();
                return parse_pi_cli_model_rows(&String::from_utf8_lossy(&stdout));
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_thread.join();
                    let _ = stderr_thread.join();
                    return Vec::new();
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_thread.join();
                let _ = stderr_thread.join();
                return Vec::new();
            }
        }
    }
}


/// I-064 local authoritative chain for one single-provider native builtin Pi
/// card: `models-store.json[provider_id]` → `pi --list-models` rows filtered
/// to `provider == provider_id` → builtin `data/<provider_id>.json`. First
/// non-empty source wins; missing sources never error and never mix in other
/// providers' models.
pub(super) fn pi_native_builtin_chain_models(
    user_home: &FsPath,
    provider_id: &str,
) -> Vec<RuntimeModelOption> {
    let from_store = pi_models_store_models(user_home, Some(provider_id));
    if !from_store.is_empty() {
        return from_store;
    }
    let from_cli: Vec<RuntimeModelOption> = pi_cli_list_models_sync()
        .into_iter()
        .filter(|(provider, _)| provider.as_deref() == Some(provider_id))
        .map(|(_, option)| option)
        .collect();
    if !from_cli.is_empty() {
        return from_cli;
    }
    pi_builtin_catalog_models(user_home, Some(provider_id))
}


/// Provider-tagged rows from the host Pi `models.json`
/// (`providers.<id>.models[]`, Pi dir only — no keys/URLs).
/// Provider-tagged rows from one Pi-family dir's `models.json`
/// (`providers.<id>.models[]`, stage-049 parameterized — callers pass
/// `pi_family_dir(user_home, agent)`; no keys/URLs).
pub(super) fn pi_host_models_rows_in(dir: &FsPath) -> Vec<(String, RuntimeModelOption)> {
    let bytes = match std::fs::read(dir.join("models.json")) {
        Ok(bytes) => bytes,
        Err(_) => return Vec::new(),
    };
    let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
        return Vec::new();
    };
    let mut rows: Vec<(String, RuntimeModelOption)> = Vec::new();
    let providers = val
        .get("providers")
        .and_then(Value::as_object)
        .into_iter()
        .flatten();
    for (pid, provider) in providers {
        let models = provider
            .get("models")
            .and_then(Value::as_array)
            .into_iter()
            .flatten();
        for model in models {
            let Some(option) = pi_model_json_to_option(model, None) else {
                continue;
            };
            rows.push((pid.clone(), option));
        }
    }
    rows
}


/// I-064 merged local catalog for snapshot / official Pi cards:
/// `models-store.json` + host `models.json` + `pi --list-models` rows (the
/// CLI probe runs in the async caller and is passed in). While a single
/// provider contributes, ids stay bare; once more than one distinct provider
/// appears, every provider-tagged entry is annotated `<provider>/<model>`
/// (entries with unknown provider keep their bare id) so ids never collide
/// across vendors. Deduped by final id, first occurrence wins.
pub(super) fn pi_snapshot_merged_models(
    user_home: &FsPath,
    cli_rows: Vec<PiCliModelRow>,
) -> Vec<RuntimeModelOption> {
    let pi_dir = crate::providers::pi::pi_family_dir(user_home, AgentKind::Pi);
    let mut tagged: Vec<(Option<String>, RuntimeModelOption)> = Vec::new();
    for (pid, option) in pi_models_store_rows_in(&pi_dir) {
        tagged.push((Some(pid), option));
    }
    for (pid, option) in pi_host_models_rows_in(&pi_dir) {
        tagged.push((Some(pid), option));
    }
    for row in cli_rows {
        tagged.push(row);
    }

    let mut distinct_providers: Vec<&str> = Vec::new();
    for (pid, _) in &tagged {
        if let Some(pid) = pid.as_deref() {
            if !distinct_providers
                .iter()
                .any(|p| p.eq_ignore_ascii_case(pid))
            {
                distinct_providers.push(pid);
            }
        }
    }
    let qualify = distinct_providers.len() > 1;

    let mut out: Vec<RuntimeModelOption> = Vec::new();
    for (pid, mut option) in tagged {
        if qualify {
            if let Some(pid) = pid.as_deref() {
                if !option.id.contains('/') {
                    option.id = format!("{pid}/{}", option.id);
                }
            }
        }
        if out
            .iter()
            .any(|existing| existing.id.eq_ignore_ascii_case(&option.id))
        {
            continue;
        }
        out.push(option);
    }
    out
}


pub async fn update_profile_runtime_settings(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(settings): Json<ProfileRuntimeSettings>,
) -> Result<Json<ProfileSummary>, ApiError> {
    let row = state
        .db
        .get_profile(&id)?
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;
    let agent = row.summary.agent;
    // D4（088 S2）：omp 退出配置体系，运行设置写入口在加锁/写库/写盘之前拒止。
    guard_omp_config_entry(agent)?;
    // Y4: agent 切换锁提前到临界区入口，覆盖「校验 → 写库 → 活跃卡落盘」
    // 全程；下方活跃卡同步复用此锁，绝不在持锁期间重复获取同一把锁
    // （临界区内无其他 `agent_switch_lock` 获取点，已审计）。
    let switch_lock = crate::quota::agent_switch_lock(agent);
    let _switch_guard = switch_lock.lock().await;
    // Stage 138 R1 #1 审计：取锁后重读当前行——auth_kind / is_active_default /
    // cached_models 等判定以库内现值为准（写库本身已是窄列更新
    // `update_runtime_settings_and_model`，此处消除锁前快照判定窗口）。
    let row = state
        .db
        .get_profile(&id)?
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;
    guard_omp_config_entry(row.summary.agent)?;
    // Stage-028 S2: `enabledModels` is only meaningful for form-owned
    // platforms on ApiKey cards — Claude (four-slot mapping) and official-auth
    // cards strip it before validation/persist (no meaningless snapshot).
    // The write stays pure-config: `encrypted_payload` is never read or
    // decrypted here (AT2 red line; 035 S2 exception: Antigravity cards
    // read-only decrypt their zero-token pointer payload solely to locate the
    // card's own account home — the payload is never rewritten).
    let mut settings = settings;
    // D3 (C158): Codex mutual exclusion. Official cards never persist the
    // per-model thinking / compact maps; API cards that set a global default
    // thinking level drop per-model levels (the global value wins).
    if agent == AgentKind::Codex {
        if row.summary.auth_kind != AuthKind::ApiKey {
            settings.model_thinking_levels.clear();
            settings.model_compact_overrides.clear();
        } else if settings
            .default_thinking_level
            .as_deref()
            .map(str::trim)
            .is_some_and(|level| !level.is_empty())
            && !settings.model_thinking_levels.is_empty()
        {
            settings.model_thinking_levels.clear();
        }
    }
    if !supports_enabled_models_sync(agent) || row.summary.auth_kind != AuthKind::ApiKey {
        settings.enabled_models = None;
    }
    // R4/Y1: 表单管辖平台的 ApiKey 卡，主模型缺席 `enabledModels` 时自动
    // 补齐进列表尾部（不区分大小写匹配 id）；补齐后仍为空列表（`Some([])`
    // 且无主模型）直接 400，绝不落一个空启用列表。
    if row.summary.auth_kind == AuthKind::ApiKey && supports_enabled_models_sync(agent) {
        if let Some(list) = settings.enabled_models.as_mut() {
            if let Some(dm) = settings
                .default_model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if !list.iter().any(|m| m.id.eq_ignore_ascii_case(dm)) {
                    list.push(RuntimeModelOption {
                        id: dm.to_string(),
                        name: None,
                        context_window: None,
                        reasoning_levels: None,
                    });
                }
            }
            if list.is_empty() {
                return Err(ApiError::bad_request("请至少保留一个启用模型"));
            }
        }
    }
    let pi_subagents_installed = (agent == AgentKind::Pi)
        .then(|| crate::providers::pi::detect_pi_subagents_extension(&state.config.user_home));
    let capabilities = runtime_capabilities_for_paths(
        agent,
        Some(row.summary.auth_kind),
        pi_subagents_installed,
        &state.config.data_dir,
        &state.config.user_home,
    );
    // D3 (C158): validate against the card's actual candidate catalog
    // (`enabledModels` + shared read-only resolution chain), deduped by id.
    let mut candidate_models: Vec<RuntimeModelOption> = Vec::new();
    if let Some(list) = settings.enabled_models.as_ref() {
        for model in list {
            if !candidate_models
                .iter()
                .any(|existing| existing.id.eq_ignore_ascii_case(&model.id))
            {
                candidate_models.push(model.clone());
            }
        }
    }
    for model in resolve_profile_available_models_with_data_dir(
        &state.db,
        &state.crypto,
        &state.config.user_home,
        Some(&state.config.data_dir),
        &row,
    )? {
        if !candidate_models
            .iter()
            .any(|existing| existing.id.eq_ignore_ascii_case(&model.id))
        {
            candidate_models.push(model);
        }
    }
    validate_runtime_settings_with_models_and_auth(
        agent,
        &capabilities,
        &candidate_models,
        &settings,
        Some(row.summary.auth_kind),
    )?;
    // 089 整改 / C182：PUT 先走既有校验（非法值照旧 400），通过后再按 TOML
    // 静态 support="no"（pi_subagents_installed=None）裁剪不支持字段落库清存量。
    let storage_caps = runtime_capabilities_for_paths(
        agent,
        Some(row.summary.auth_kind),
        None,
        &state.config.data_dir,
        &state.config.user_home,
    );
    strip_unsupported_runtime_settings(&mut settings, &storage_caps);
    crate::api::api_pool::validate_commandcode_runtime(&state, &row, &settings)?;

    // Stage 165 C928：Kimi/Grok ApiKey 卡运行配置只写该卡自己的独立副本目录
    //（与 /account-env 同一解析口径）；解析不到非宿主副本目录直接 409，
    // 绝不在写库后落到下方宿主目录分支（硬红线：面板不写入宿主目录）。
    let mut kimi_grok_replica_dir: Option<std::path::PathBuf> = None;
    if matches!(agent, AgentKind::Kimi | AgentKind::Grok)
        && row.summary.auth_kind == AuthKind::ApiKey
    {
        let payload = decrypt_row_payload(&state, &row)?;
        let resolved = resolve_account_dir(agent, &payload, &state.config.user_home);
        match resolved {
            Some(Ok((dir, false))) => kimi_grok_replica_dir = Some(dir),
            _ => {
                return Err(ApiError::conflict(format!(
                    "profile {} ({}) [{}] 该卡没有独立副本目录，面板不写入宿主目录",
                    row.summary.name, row.summary.id, agent
                )));
            }
        }
    }

    // Pure-config write: only `runtime_settings_json` (+ `updated_at`) changes;
    // `encrypted_payload` is never read, decrypted, or rewritten here (AT2).
    // ApiKey 卡同时同步普通列 `profiles.model`（单源双向同步）；官方鉴权卡不动 model 列。
    // R1: 支持 ApiKey 卡永远 `Some`——空配置也落 `{}` 而非 NULL，惰性回填门
    // （`runtime_settings.is_none()`）自然短路，清空不再被旧 payload 复活；
    // 官方鉴权卡保持旧语义（非空才落盘）。
    let stored =
        if row.summary.auth_kind == AuthKind::ApiKey && supports_runtime_settings_agent(agent) {
            Some(settings.clone())
        } else {
            (!settings.is_empty()).then_some(settings.clone())
        };
    let updated_at = Utc::now().to_rfc3339();
    let sync_model = (row.summary.auth_kind == AuthKind::ApiKey
        && storage_caps.supports_default_model)
        .then_some(settings.default_model.as_deref());
    let updated = state.db.update_runtime_settings_and_model(
        &id,
        stored.as_ref(),
        sync_model,
        &updated_at,
    )?;
    if !updated {
        return Err(ApiError::not_found(format!("profile {id} not found")));
    }

    // Live-apply to the host config when this profile is the active default.
    // Secret-free context: built from the summary only, no payload decryption.
    // Y4: 复用函数入口持有的 agent 切换锁，不再重复获取。
    if agent == AgentKind::Antigravity {
        // 035 S2：Antigravity 运行配置直接落盘到该卡自身账号目录 —— 解密
        // 零 token 指针 payload 后 `resolve_account_home`（旧版卡 400），
        // 无论该卡是否 is_active_default 都不走 "激活 → 宿主 user_home"
        // 通道，绝不写错到宿主机或其他账号。
        let payload = decrypt_row_payload(&state, &row)?;
        let user_home = state.config.user_home.clone();
        let (target_home, _is_host_default) = resolve_account_home(&payload, &user_home)
            .map_err(|e| ApiError::bad_request(e.to_string()))?;
        let apply_settings = settings.clone();
        let mut ctx = runtime_context_from_summary(agent, &row.summary);
        ctx.agy_model_labels = build_agy_model_labels(
            &state.config.data_dir,
            &user_home,
            Some(&row.summary.id),
            row.summary.cached_models.as_deref(),
        );
        tokio::task::spawn_blocking(move || {
            crate::providers::antigravity::apply_runtime_settings_to_account_home_with(
                &target_home,
                &apply_settings,
                &ctx,
            )
        })
        .await
        .map_err(|e| ApiError::internal(format!("apply runtime settings task failed: {e}")))??;
    } else if matches!(
        agent,
        AgentKind::Claude | AgentKind::Codex | AgentKind::Kimi | AgentKind::Grok
    ) && row.summary.auth_kind != AuthKind::ApiKey
    {
        // 062 S4：D-017 五平台运行配置直写统一 —— Claude/Codex/Kimi/Grok
        // 零拷贝卡解密零 token 指针 payload 定位该卡绑定账号目录，命中
        // `PANEL_ACCOUNT_DIR` 时无论 is_active_default 与否直接写 target_dir
        // （独立副号改运行配置不再依赖 is_active_default，绝不写错到宿主
        // 或其他账号）；旧快照卡（无目录指针）与 ApiKey 卡保持既有活跃卡
        // 落盘通道零回归。Codex 的 `default_codex_home` 语义：宿主默认卡传
        // 目录自身（精准结束同 CODE_HOME 旧 managed-daemon），独立副号传空
        // 路径（绝不误杀宿主机默认 daemon）。
        let payload = decrypt_row_payload(&state, &row)?;
        let user_home = state.config.user_home.clone();
        match resolve_account_dir(agent, &payload, &user_home) {
            Some(Ok((target_dir, is_host_default))) => {
                let apply_settings = settings.clone();
                let ctx = runtime_context_from_summary(agent, &row.summary);
                tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
                    // Codex 的 `default_codex_home` 语义（闭包内借用已移动的
                    // 自有 target_dir）：宿主默认卡传目录自身，独立副号传空
                    // 路径（绝不误杀宿主机默认 managed-daemon）。
                    let default_codex_home: &FsPath = if is_host_default {
                        &target_dir
                    } else {
                        FsPath::new("")
                    };
                    match agent {
                        AgentKind::Kimi => {
                            crate::providers::kimi::apply_kimi_runtime_settings(
                                &target_dir,
                                &apply_settings,
                            )?;
                        }
                        AgentKind::Claude => {
                            crate::providers::claude::ClaudeProvider::apply_runtime_settings_to_file(
                                &target_dir.join("settings.json"),
                                &apply_settings,
                                &ctx,
                            )?;
                        }
                        AgentKind::Codex => {
                            crate::providers::codex::CodexProvider::apply_runtime_settings_to_dir(
                                &target_dir,
                                &apply_settings,
                                &ctx,
                                default_codex_home,
                            )?;
                        }
                        AgentKind::Grok => {
                            crate::providers::grok::GrokProvider::apply_runtime_settings_to_dir(
                                &target_dir,
                                &apply_settings,
                            )?;
                        }
                        _ => {}
                    }
                    Ok(())
                })
                .await
                .map_err(|e| {
                    ApiError::internal(format!("apply runtime settings task failed: {e}"))
                })??;
            }
            // 旧快照卡（resolve_account_dir 返回 None）：保持既有活跃卡落盘通道。
            _ => {
                if row.summary.is_active_default {
                    let ctx = runtime_context_from_summary(agent, &row.summary);
                    let apply_settings = settings.clone();
                    tokio::task::spawn_blocking(move || {
                        provider_for(agent).apply_runtime_settings_only(
                            &user_home,
                            &apply_settings,
                            &ctx,
                        )
                    })
                    .await
                    .map_err(|e| {
                        ApiError::internal(format!("apply runtime settings task failed: {e}"))
                    })??;
                }
            }
        }
    } else if let Some(replica_dir) = kimi_grok_replica_dir.clone() {
        // Stage 165 C928：Kimi/Grok ApiKey 卡只写自身独立副本目录（守卫已在
        // 写库前完成，解析不到时已返回 409），绝不写宿主目录。
        let apply_settings = settings.clone();
        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            match agent {
                AgentKind::Kimi => {
                    crate::providers::kimi::apply_kimi_runtime_settings(
                        &replica_dir,
                        &apply_settings,
                    )?;
                }
                AgentKind::Grok => {
                    crate::providers::grok::GrokProvider::apply_runtime_settings_to_dir(
                        &replica_dir,
                        &apply_settings,
                    )?;
                }
                _ => {}
            }
            Ok(())
        })
        .await
        .map_err(|e| ApiError::internal(format!("apply runtime settings task failed: {e}")))??;
    } else if uses_shared_api_replica(agent, row.summary.auth_kind) && row.summary.is_active_default
    {
        // D-021：活跃 ApiKey 卡的运行配置直接写单一共享 API 副本目录
        // `<data_dir>/<agent>-accounts/account-api/`（D-104 定名，先确保 D-017 骨架再写），
        // 绝不写宿主默认目录（字节与 mtime 零触碰）。Codex 的
        // `default_codex_home` 传空路径，绝不误杀宿主默认 managed-daemon。
        let api_dir = state.config.agent_api_shared_dir(agent);
        let user_home = state.config.user_home.clone();
        let data_dir = state.config.data_dir.clone();
        let ctx = runtime_context_from_summary(agent, &row.summary);
        let apply_settings = settings.clone();
        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            crate::account_dirs::ensure_account_dir_skeleton(
                agent, &api_dir, &user_home, &data_dir,
            )?;
            match agent {
                AgentKind::Claude => {
                    crate::providers::claude::ClaudeProvider::apply_runtime_settings_to_file(
                        &api_dir.join("settings.json"),
                        &apply_settings,
                        &ctx,
                    )?;
                }
                AgentKind::Codex => {
                    crate::providers::codex::CodexProvider::apply_runtime_settings_to_dir(
                        &api_dir,
                        &apply_settings,
                        &ctx,
                        FsPath::new(""),
                    )?;
                }
                _ => {}
            }
            Ok(())
        })
        .await
        .map_err(|e| ApiError::internal(format!("apply runtime settings task failed: {e}")))??;
    } else if row.summary.is_active_default {
        let mut ctx = runtime_context_from_summary(agent, &row.summary);
        ctx.pi_subagents_installed = (agent == AgentKind::Pi)
            .then(|| crate::providers::pi::detect_pi_subagents_extension(&state.config.user_home));
        let user_home = state.config.user_home.clone();
        let apply_settings = settings.clone();
        tokio::task::spawn_blocking(move || {
            provider_for(agent).apply_runtime_settings_only(&user_home, &apply_settings, &ctx)
        })
        .await
        .map_err(|e| ApiError::internal(format!("apply runtime settings task failed: {e}")))??;
    }

    let mut refreshed = state
        .db
        .get_profile(&id)?
        .map(|r| r.summary)
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;
    // 075 S1 (T260/I-106)：运行配置回卡前补运行态派生标注。
    annotate_pi_live_status_one(&state, &mut refreshed);
    annotate_host_default_metadata_one(&state, &mut refreshed);
    // I-029: runtime settings write path succeeded -> refresh the snapshot.
    refresh_rotate_snapshot_best_effort(&state);
    Ok(Json(refreshed))
}


pub(super) fn runtime_options_from_details(details: &[FetchedModelDetail]) -> Vec<RuntimeModelOption> {
    details
        .iter()
        .map(|d| RuntimeModelOption {
            id: d.id.clone(),
            name: d.name.clone(),
            context_window: d.context_window,
            reasoning_levels: d.reasoning_levels.clone(),
        })
        .collect()
}


/// Parse `~/.codex/models_cache.json` (Codex CLI model cache) into runtime
/// model options: `models[]` entries keyed by `slug`/`id`, with
/// `display_name`, `context_window` and `supported_reasoning_levels`
/// (both plain strings and `{"effort": ...}` objects) normalized onto the
/// canonical Codex effort whitelist. Missing/empty file yields an empty vec;
/// callers fall back to `official_runtime_model_options`.
pub(super) fn codex_models_from_cache(user_home: &FsPath) -> Vec<RuntimeModelOption> {
    codex_models_from_cache_in(&user_home.join(".codex"))
}


/// D2.3: read `<codex_dir>/models_cache.json`. The caller decides which
/// directory is authoritative (card account dir first, host `~/.codex` next).
pub(super) fn codex_models_from_cache_in(codex_dir: &FsPath) -> Vec<RuntimeModelOption> {
    let path = codex_dir.join("models_cache.json");
    let Ok(bytes) = std::fs::read(&path) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
        return Vec::new();
    };
    let Some(items) = val.get("models").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut options: Vec<RuntimeModelOption> = Vec::new();
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(id) = ["slug", "id"]
            .iter()
            .find_map(|k| obj.get(*k).and_then(Value::as_str))
            .and_then(trimmed)
        else {
            continue;
        };
        if options
            .iter()
            .any(|existing| existing.id.eq_ignore_ascii_case(&id))
        {
            continue;
        }
        let name = obj
            .get("display_name")
            .and_then(Value::as_str)
            .and_then(trimmed);
        let context_window = obj.get("context_window").and_then(Value::as_u64);
        let reasoning_levels = obj
            .get("supported_reasoning_levels")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|level| {
                        level
                            .get("effort")
                            .and_then(Value::as_str)
                            .or_else(|| level.as_str())
                    })
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| CODEX_RUNTIME_EFFORT_LEVELS.contains(&s.as_str()))
                    .collect::<Vec<String>>()
            })
            .filter(|levels| !levels.is_empty());
        options.push(RuntimeModelOption {
            id,
            name,
            context_window,
            reasoning_levels,
        });
    }
    options
}


/// D2.3: Codex official cards prefer their own account-dir
/// `<target_dir>/models_cache.json`; only when that misses does the host
/// `~/.codex/models_cache.json` fallback apply. Decryption / pointer
/// resolution failures degrade to the host source (never an error).
pub(super) fn codex_models_from_cache_for_row(
    crypto: &CryptoService,
    row: &ProfileRow,
    user_home: &FsPath,
) -> Vec<RuntimeModelOption> {
    if let Ok(payload) = decrypt_row_payload_with(crypto, row) {
        if let Some(Ok((account_dir, _is_host_default))) =
            resolve_account_dir(AgentKind::Codex, &payload, user_home)
        {
            let models = codex_models_from_cache_in(&account_dir);
            if !models.is_empty() {
                return models;
            }
        }
    }
    codex_models_from_cache(user_home)
}


/// 077 I-108：Claude 官方 OAuth 卡本地真源模型目录解析（纯本地只读、零
/// 网络）。原版 Claude Code 登录后会在 `<claude_dir>/cache/model-catalog/`
/// 落盘 `*-cc.json`（跳过 `*.badges.json`）；按 JSON 内 `fetchedAt` 降序
/// （缺省以文件修改时间/文件名兑底）选最新有效 catalog，优先
/// `section == "main"` 条目（全无 main 回落全部），顺序去重（忽略大小写）
/// 提取 id/name/runtime.max_input_tokens/runtime.effort_levels（按
/// `CLAUDE_EFFORT_LEVELS` 白名单小写过滤，非空才填）。缺目录/坏 JSON/
/// 无有效 catalog 返回空 Vec，由调用方回落既有链。
pub(super) fn claude_models_from_cache(claude_dir: &FsPath) -> Vec<RuntimeModelOption> {
    let dir = claude_dir.join("cache").join("model-catalog");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut candidates: Vec<(i64, u64, String, std::path::PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        // 仅收 `-cc.json` 结尾且非 `.badges.json` 的普通文件。
        if !name.ends_with("-cc.json") || name.ends_with(".badges.json") {
            continue;
        }
        let fetched_at = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .and_then(|val| val.get("fetchedAt").and_then(Value::as_i64))
            .unwrap_or(0);
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        candidates.push((fetched_at, mtime, name.to_string(), path));
    }
    // fetchedAt 降序，缺省以 mtime/文件名兑底；坏 JSON/无 models 数组的
    // 非有效 catalog 逐个跳过。
    candidates.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)).then(b.2.cmp(&a.2)));
    for (_, _, _, path) in candidates {
        let Some(val) = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        else {
            continue;
        };
        let Some(models) = val
            .pointer("/catalog/config/models")
            .and_then(Value::as_array)
        else {
            continue;
        };
        return claude_runtime_options_from_catalog_models(models);
    }
    Vec::new()
}


/// 从 catalog `models[]` 条目提取运行模型选项：优先 `section == "main"`
/// （全无 main 回落全部条目），按顺序去重（忽略大小写）；无 effort 白名单
/// 命中时不填档位（None 让前端回落平台全集）。
pub(super) fn claude_runtime_options_from_catalog_models(models: &[Value]) -> Vec<RuntimeModelOption> {
    let main_models: Vec<&Value> = models
        .iter()
        .filter(|m| m.get("section").and_then(Value::as_str) == Some("main"))
        .collect();
    let source: Vec<&Value> = if main_models.is_empty() {
        models.iter().collect()
    } else {
        main_models
    };
    let mut options: Vec<RuntimeModelOption> = Vec::new();
    for model in source {
        let Some(obj) = model.as_object() else {
            continue;
        };
        let Some(id) = obj.get("id").and_then(Value::as_str).and_then(trimmed) else {
            continue;
        };
        if options
            .iter()
            .any(|existing| existing.id.eq_ignore_ascii_case(&id))
        {
            continue;
        }
        let reasoning_levels = obj
            .get("runtime")
            .and_then(|rt| rt.get("effort_levels"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|level| level.as_str())
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| {
                        crate::providers::claude::CLAUDE_EFFORT_LEVELS.contains(&s.as_str())
                    })
                    .collect::<Vec<String>>()
            })
            .filter(|levels| !levels.is_empty());
        options.push(RuntimeModelOption {
            id,
            name: obj.get("name").and_then(Value::as_str).and_then(trimmed),
            context_window: obj
                .get("runtime")
                .and_then(|rt| rt.get("max_input_tokens"))
                .and_then(Value::as_u64),
            reasoning_levels,
        });
    }
    options
}


/// 077 I-108：带卡解析版——零拷贝 Claude 副号优先读自身绑定账号目录的
/// `<account_dir>/cache/model-catalog/`；未命中（旧快照卡/目录缺失/无有效
/// catalog）回落宿主 `<user_home>/.claude/cache/model-catalog/`。零写入、
/// 零网络、凭据零触碰；解密失败亦回落宿主，绝不报错。
pub(super) fn claude_models_from_cache_for_row(
    crypto: &CryptoService,
    row: &ProfileRow,
    user_home: &FsPath,
) -> Vec<RuntimeModelOption> {
    if let Ok(payload) = decrypt_row_payload_with(crypto, row) {
        if let Some(Ok((account_dir, _is_host_default))) =
            resolve_account_dir(AgentKind::Claude, &payload, user_home)
        {
            let models = claude_models_from_cache(&account_dir);
            if !models.is_empty() {
                return models;
            }
        }
    }
    claude_models_from_cache(&user_home.join(".claude"))
}


/// Collect model options declared in the host Pi/OMP `models.json`
/// (`providers.<id>.models[]`, id/name/contextWindow only — no keys/URLs).
pub(super) fn pi_host_file_models(user_home: &FsPath, agent: AgentKind) -> Vec<RuntimeModelOption> {
    let dir = match agent {
        AgentKind::Pi => user_home.join(".pi").join("agent"),
        AgentKind::Omp => user_home.join(".omp").join("agent"),
        _ => return Vec::new(),
    };
    let Ok(bytes) = std::fs::read(dir.join("models.json")) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
        return Vec::new();
    };
    let mut options: Vec<RuntimeModelOption> = Vec::new();
    let providers = val.get("providers").and_then(Value::as_object);
    for provider in providers.into_iter().flat_map(|p| p.values()) {
        let models = provider.get("models").and_then(Value::as_array);
        for model in models.into_iter().flatten() {
            let Some(obj) = model.as_object() else {
                continue;
            };
            let Some(id) = obj.get("id").and_then(Value::as_str).and_then(trimmed) else {
                continue;
            };
            if options
                .iter()
                .any(|existing| existing.id.eq_ignore_ascii_case(&id))
            {
                continue;
            }
            options.push(RuntimeModelOption {
                id,
                name: obj.get("name").and_then(Value::as_str).and_then(trimmed),
                context_window: obj.get("contextWindow").and_then(Value::as_u64),
                reasoning_levels: None,
            });
        }
    }
    options
}


/// A plausible `pi --list-models` model-id column value: skips header
/// keywords, box-drawing rule lines, pure numbers and non-model-looking
/// tokens; otherwise returns the id verbatim.
pub(super) fn cli_model_id_candidate(raw: &str) -> Option<String> {
    let id = raw.trim();
    if id.is_empty() {
        return None;
    }
    let lower = id.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "model" | "models" | "id" | "provider" | "name"
    ) || id.contains('─')
        || id.contains('━')
        || id.contains('┼')
        || id.parse::<u64>().is_ok()
        || !id.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/_.-@:".contains(c))
    {
        return None;
    }
    Some(id.to_string())
}


/// Context-window token from a `pi --list-models` cell: whole millions
/// (`1M`), one-decimal millions (`1.0M`, formatter-rounded from 1048576),
/// whole thousands (`384K` / `128K`), one-decimal thousands (`262.1K` from
/// 262144), or a plain number. Parse failure → `None`.
pub(super) fn parse_pi_window_token(raw: &str) -> Option<u64> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let lower = raw.to_ascii_lowercase();
    if let Some(num) = lower.strip_suffix('m') {
        return num
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && *v >= 0.0)
            .map(|v| (v * 1_000_000.0).round() as u64);
    }
    if let Some(num) = lower.strip_suffix('k') {
        return num
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && *v >= 0.0)
            .map(|v| (v * 1_000.0).round() as u64);
    }
    raw.parse::<u64>().ok()
}


/// Parse `pi --list-models` stdout into `(provider, option)` rows. Two
/// recognized shapes:
///
/// 1. 6-column table with header `provider  model  context  max-out  thinking  images`
///    (lowercase, ≥2-space separated): `col0=provider`, `col1=model`,
///    `col2=context` (K/M abbreviations or plain number). Warning lines
///    before the header are ignored entirely; `thinking == "yes"` does NOT
///    synthesize reasoning levels (the CLI table carries no ladder — the
///    local catalog chain fills those).
/// 2. legacy single-column table (no `provider` header): first column is the
///    model id, first later pure-numeric column is the context window.
///
/// Header/rule lines and non-model-looking rows are skipped; rows dedupe by
/// `(provider, id)` in six-column mode and by `id` in legacy mode.
pub(crate) fn parse_pi_cli_model_rows(stdout: &str) -> Vec<PiCliModelRow> {
    let six_col = stdout.lines().any(|line| {
        let cols: Vec<&str> = line.split_whitespace().collect();
        cols.len() >= 2
            && cols[0].eq_ignore_ascii_case("provider")
            && cols[1].eq_ignore_ascii_case("model")
    });

    let mut rows: Vec<(Option<String>, RuntimeModelOption)> = Vec::new();
    if six_col {
        // Everything before the 6-column header is warning/CLI chatter and is
        // ignored entirely.
        let mut header_seen = false;
        for line in stdout.lines() {
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() >= 2
                && cols[0].eq_ignore_ascii_case("provider")
                && cols[1].eq_ignore_ascii_case("model")
            {
                header_seen = true;
                continue; // header line
            }
            if !header_seen || cols.len() < 2 {
                continue;
            }
            let provider = cols[0].trim();
            let Some(id) = cli_model_id_candidate(cols[1]) else {
                continue;
            };
            let key = (provider.to_ascii_lowercase(), id.to_ascii_lowercase());
            if rows.iter().any(|(p, o)| {
                (
                    p.as_deref().unwrap_or("").to_ascii_lowercase(),
                    o.id.to_ascii_lowercase(),
                ) == key
            }) {
                continue;
            }
            rows.push((
                Some(provider.to_string()),
                RuntimeModelOption {
                    id,
                    name: None,
                    context_window: cols.get(2).and_then(|c| parse_pi_window_token(c)),
                    reasoning_levels: None,
                },
            ));
        }
        return rows;
    }

    // Legacy single-column table: first column is the model id.
    for line in stdout.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        let Some(id) = cols.first().and_then(|c| cli_model_id_candidate(c)) else {
            continue;
        };
        if rows
            .iter()
            .any(|(_, existing)| existing.id.eq_ignore_ascii_case(&id))
        {
            continue;
        }
        let context_window = cols.iter().skip(1).find_map(|c| c.parse::<u64>().ok());
        rows.push((
            None,
            RuntimeModelOption {
                id,
                name: None,
                context_window,
                reasoning_levels: None,
            },
        ));
    }
    rows
}


/// Parse a `pi --list-models`-style table: first column is the model id,
/// any later purely-numeric column is the context window. Header/rule
/// lines and non-model-looking rows are skipped. Thin wrapper over
/// [`parse_pi_cli_model_rows`] (signature preserved for existing callers —
/// production code consumes the provider-tagged rows directly; this bare-id
/// projection is kept for the historical table tests).
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn parse_cli_model_table(stdout: &str) -> Vec<RuntimeModelOption> {
    parse_pi_cli_model_rows(stdout)
        .into_iter()
        .map(|(_, option)| option)
        .collect()
}


/// Parse `omp models --json` stdout (`{"models":[{"provider","id","selector","name","contextWindow","thinking":[...]}]}`).
/// Supports empty `"models": []` (returns `Ok(Vec::new())`) and multi-API providers cleanly;
/// returns `Err` on malformed JSON or missing `"models"` array so callers fall back safely.
pub(super) fn parse_omp_models_json(stdout: &str) -> anyhow::Result<Vec<PiCliModelRow>> {
    let val: Value = serde_json::from_str(stdout.trim())
        .map_err(|e| anyhow::anyhow!("解析 `omp models --json` 输出失败: {e}"))?;
    let arr = val
        .get("models")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("`omp models --json` 缺少 models 数组"))?;

    let mut rows: Vec<PiCliModelRow> = Vec::new();
    for item in arr {
        let provider = item
            .get("provider")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let raw_id = item
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                item.get("selector")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|sel| {
                        if let (Some(pid), Some((prefix, rest))) =
                            (provider.as_deref(), sel.split_once('/'))
                        {
                            if prefix.eq_ignore_ascii_case(pid) && !rest.trim().is_empty() {
                                return rest.trim().to_string();
                            }
                        }
                        sel.to_string()
                    })
            });
        let Some(id) = raw_id else {
            continue;
        };
        if rows.iter().any(|(existing_p, existing_o)| {
            existing_p.as_deref().map(str::to_ascii_lowercase)
                == provider.as_deref().map(str::to_ascii_lowercase)
                && existing_o.id.eq_ignore_ascii_case(&id)
        }) {
            continue;
        }
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let context_window = item
            .get("contextWindow")
            .or_else(|| item.get("context_window"))
            .and_then(Value::as_u64);
        let reasoning_levels = if let Some(arr) = item.get("thinking").and_then(Value::as_array) {
            let levels: Vec<String> = arr
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
            Some(levels)
        } else if item.get("reasoning").and_then(Value::as_bool) == Some(false) {
            Some(Vec::new())
        } else {
            None
        };
        rows.push((
            provider,
            RuntimeModelOption {
                id,
                name,
                context_window,
                reasoning_levels,
            },
        ));
    }
    Ok(rows)
}


pub(crate) async fn omp_cli_list_models_with_bin(
    binary: &str,
    user_home: &FsPath,
) -> anyhow::Result<Vec<PiCliModelRow>> {
    let mut cmd = tokio::process::Command::new(binary);
    cmd.args(["models", "--json"])
        .env("HOME", user_home)
        .stdin(std::process::Stdio::null());
    let output = tokio::time::timeout(Duration::from_secs(5), cmd.output())
        .await
        .map_err(|_| anyhow::anyhow!("超时（5s）"))?
        .map_err(|e| anyhow::anyhow!("执行失败: {e}"))?;
    if !output.status.success() {
        anyhow::bail!("退出码 {:?}", output.status.code());
    }
    parse_omp_models_json(&String::from_utf8_lossy(&output.stdout))
}


/// Best-effort CLI model list probe with a hard 5s timeout:
/// - `AgentKind::Omp`: `omp models --json` (JSON stdout, `{"models":[...]}`)
/// - `AgentKind::Pi`: `pi --list-models` (tabular stdout)
pub(super) async fn pi_cli_list_models(
    agent: AgentKind,
    user_home: &FsPath,
) -> anyhow::Result<Vec<PiCliModelRow>> {
    if agent == AgentKind::Omp {
        return omp_cli_list_models_with_bin(agent.default_binary(), user_home).await;
    }
    // Hold the Child handle: drain stdout/stderr concurrently (spawned
    // reader tasks owned by this future) and, on the 5s deadline, explicitly
    // kill + wait so a hung `pi` never survives as an orphan. Dropping a
    // `cmd.output()` future alone would detach the child instead.
    let mut child = tokio::process::Command::new(agent.default_binary())
        .arg("--list-models")
        .env("HOME", user_home)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| anyhow::anyhow!("执行失败: {e}"))?;
    let mut stdout_pipe = child.stdout.take();
    let stdout_task = tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        if let Some(pipe) = stdout_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut buf).await;
        }
        buf
    });
    let mut stderr_pipe = child.stderr.take();
    let stderr_task = tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        if let Some(pipe) = stderr_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut buf).await;
        }
        buf
    });
    let status = match tokio::time::timeout(Duration::from_secs(5), child.wait()).await {
        Ok(Ok(status)) => status,
        Ok(Err(e)) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            return Err(anyhow::anyhow!("执行失败: {e}"));
        }
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            let _ = stdout_task.await;
            let _ = stderr_task.await;
            return Err(anyhow::anyhow!("超时（5s）"));
        }
    };
    if !status.success() {
        anyhow::bail!("退出码 {:?}", status.code());
    }
    let stdout = stdout_task.await.unwrap_or_default();
    let _ = stderr_task.await;
    Ok(parse_pi_cli_model_rows(&String::from_utf8_lossy(&stdout)))
}


/// Host-config model ids for Claude / OpenCode / Grok (merge candidates on
/// top of the official builtin list; ids only, no secrets):
/// Claude `~/.claude/settings.json` (`model` + `modelSettings` keys),
/// OpenCode `~/.config/opencode/opencode.json` (`model` + `provider.*.models`),
/// R1-3: extract ordered, case-insensitively deduped OpenCode variant names
/// from a model JSON object (`variants` map/array, else `reasoningLevels` array).
pub(super) fn opencode_extract_variants(obj: &serde_json::Map<String, Value>) -> Option<Vec<String>> {
    if let Some(raw_variants) = obj.get("variants") {
        let mut out: Vec<String> = Vec::new();
        match raw_variants {
            Value::Object(map) => {
                for key in map.keys() {
                    if let Some(cleaned) = trimmed(key) {
                        if !out.iter().any(|v| v.eq_ignore_ascii_case(&cleaned)) {
                            out.push(cleaned);
                        }
                    }
                }
                return Some(out);
            }
            Value::Array(arr) => {
                for item in arr {
                    if let Some(cleaned) = item.as_str().and_then(trimmed) {
                        if !out.iter().any(|v| v.eq_ignore_ascii_case(&cleaned)) {
                            out.push(cleaned);
                        }
                    }
                }
                return Some(out);
            }
            _ => {}
        }
    }
    for key in ["reasoningLevels", "reasoning_levels"] {
        if let Some(arr) = obj.get(key).and_then(Value::as_array) {
            let mut out: Vec<String> = Vec::new();
            for item in arr {
                if let Some(cleaned) = item.as_str().and_then(trimmed) {
                    if !out.iter().any(|v| v.eq_ignore_ascii_case(&cleaned)) {
                        out.push(cleaned);
                    }
                }
            }
            return Some(out);
        }
    }
    None
}
