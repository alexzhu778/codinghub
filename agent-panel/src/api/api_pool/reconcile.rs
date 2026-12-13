use super::*;

// --- import-existing ---------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportExistingRequest {
    #[serde(default)]
    pub dry_run: Option<bool>,
}

#[derive(Debug, Clone)]
pub(super) struct ImportCandidate {
    profile_name: String,
    agent: AgentKind,
    vendor_id: String,
    endpoint_id: String,
    provider: String,
    base_url: String,
    api_key: String,
    models: Vec<String>,
}

/// C582 #2（R1）：去重 URL 规范化——只对协议与主机名（authority）转小写，
/// 路径严格保留原始大小写（仅规范末尾斜杠）。
pub(crate) fn normalize_url_for_compare(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if let Some(scheme_pos) = trimmed.find("://") {
        let scheme = trimmed[..scheme_pos].to_ascii_lowercase();
        let rest = &trimmed[scheme_pos + 3..];
        let (authority, path_and_query) = match rest.find(|c| c == '/' || c == '?' || c == '#') {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, ""),
        };
        let authority_lc = authority.to_ascii_lowercase();
        let path_norm = path_and_query.trim_end_matches('/');
        format!("{scheme}://{authority_lc}{path_norm}")
    } else {
        trimmed.to_string()
    }
}

/// 去重键的规范基址：预设供应商按 (vendor, endpoint) 变体的 generic 绑定
/// 地址归一（同一账号的 Claude/Codex/Pi 卡协议地址不同亦收敛为一条），
/// custom / 未知供应商回退原始 base_url 归一。
pub(super) fn canonical_base_for_dedup(
    vendor_id: &str,
    endpoint_id: &str,
    base_url: &str,
    presets: &[VendorPresetFile],
) -> String {
    if vendor_id.trim().eq_ignore_ascii_case("custom") {
        return normalize_url_for_compare(base_url);
    }
    if let Some(vendor) = find_vendor(presets, vendor_id) {
        if let Some(variant) = resolve_variant(vendor, endpoint_id) {
            for group in ["generic", "codex", "pi", "claude"] {
                if let Some(base) = binding_for_group(variant, group)
                    .map(|b| b.base_url.trim().to_string())
                    .filter(|s| !s.is_empty())
                {
                    return normalize_url_for_compare(&base);
                }
            }
        }
    }
    normalize_url_for_compare(base_url)
}

/// 阶段 137 S1（T575 / I-286）：统一去重键
/// `(vendor_id, endpoint_id, normalized_urls, decrypted_plaintext_key)`，
/// **不含 `provider` 与 `name`**；解密后的明文 key 完全一致才算重复
/// （只看掩码不算）。`import_existing`、`POST /api/v1/api-pool` 与
/// `reconcile` 分组共用同一构造。
pub(super) type PoolDedupKey = (String, String, String, String);

pub(super) fn pool_dedup_key(
    vendor_id: &str,
    endpoint_id: &str,
    base_url: &str,
    plaintext_key: &str,
    presets: &[VendorPresetFile],
) -> PoolDedupKey {
    (
        vendor_id.trim().to_ascii_lowercase(),
        endpoint_id.trim().to_ascii_lowercase(),
        canonical_base_for_dedup(vendor_id, endpoint_id, base_url, presets),
        plaintext_key.to_string(),
    )
}

pub(super) fn pool_dedup_key_for_entry(
    state: &AppState,
    entry: &ApiPoolRow,
    presets: &[VendorPresetFile],
) -> PoolDedupKey {
    // 解密失败时回退密文本体作键（必然不与其他明文键相等），避免误合并。
    let plain = decrypt_pool_key(state, entry)
        .unwrap_or_else(|_| entry.encrypted_api_key.clone());
    pool_dedup_key(
        &entry.vendor_id,
        &entry.endpoint_id,
        &entry.base_url,
        &plain,
        presets,
    )
}

pub(super) fn infer_vendor_from_base_url(
    base_url: &str,
    presets: &[VendorPresetFile],
) -> Option<(String, String)> {
    let norm = normalize_url_for_compare(base_url);
    if norm.is_empty() {
        return None;
    }
    // C584 #1（R2）：只允许与预设绑定地址规范化后完全相同才归为预设；
    // 只要路径不同（哪怕主机名是已知供应商），一律返回 None 作为自定义条目保留原地址。
    for vendor in presets {
        for variant in &vendor.variants {
            for binding in [
                variant.claude.as_ref(),
                variant.codex.as_ref(),
                variant.pi.as_ref(),
                variant.generic.as_ref(),
            ] {
                if let Some(b) = binding {
                    if !b.base_url.trim().is_empty()
                        && normalize_url_for_compare(&b.base_url) == norm
                    {
                        return Some((vendor.id.clone(), variant.id.clone()));
                    }
                }
            }
        }
    }
    None
}

pub(super) fn classify_existing_profile(
    summary: &ProfileSummary,
    payload: &SecretPayload,
    presets: &[VendorPresetFile],
) -> (String, String, String) {
    let base_url = payload
        .base_url
        .clone()
        .or_else(|| summary.base_url.clone())
        .unwrap_or_default();
    let opts = &payload.provider_options;
    let opt = |key: &str| {
        opts.get(key)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };
    if let Some((vendor_id, endpoint_id)) = infer_vendor_from_base_url(&base_url, presets) {
        let provider = opt("codexModelProvider")
            .or_else(|| opt("piProviderId"))
            .or_else(|| opt("providerId"))
            .or_else(|| opt("kimiProviderId"))
            .unwrap_or_else(|| vendor_id.clone());
        return (vendor_id, endpoint_id, provider);
    }
    ("custom".to_string(), "manual".to_string(), "custom".to_string())
}

pub(super) fn import_models_for(
    summary: &ProfileSummary,
    vendor_id: &str,
    endpoint_id: &str,
    agent: AgentKind,
    presets: &[VendorPresetFile],
) -> Vec<String> {
    if let Some(cached) = &summary.cached_models {
        let ids = dedup_models(
            cached.iter().map(|m| m.id.clone()).collect::<Vec<_>>(),
        );
        if !ids.is_empty() {
            return ids;
        }
    }
    if let Some(vendor) = find_vendor(presets, vendor_id) {
        if let Some(variant) = resolve_variant(vendor, endpoint_id) {
            if let Some(models) =
                binding_for_group(variant, protocol_group_for_agent(agent)).and_then(|b| b.models.clone())
            {
                return dedup_models(models);
            }
        }
    }
    Vec::new()
}

pub(super) fn append_managed_marker(notes: Option<&str>, pool_id: &str) -> String {
    let marker = managed_marker(pool_id);
    match notes.map(str::trim).filter(|s| !s.is_empty()) {
        Some(existing) => format!("{existing}; {marker}"),
        None => marker,
    }
}

pub(super) const IMPORT_FAIL_AFTER_ENV: &str = "CODINGHUB_API_POOL_IMPORT_FAIL_AFTER";

pub(super) fn import_fail_after_from_env() -> Option<usize> {
    std::env::var(IMPORT_FAIL_AFTER_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
}

pub(super) async fn import_existing_inner(
    state: &AppState,
    dry_run: bool,
    fail_after_insert: Option<usize>,
) -> Result<Json<Value>, ApiError> {
    let presets = load_vendor_presets(&state.config.data_dir);
    let now = chrono::Utc::now().to_rfc3339();

    // 与已有池条目比对的统一去重键（阶段 137 S1 / I-286）：
    // (vendor_id, endpoint_id, normalized_urls, 明文 key)，不含 provider。
    type DedupKey = PoolDedupKey;
    let mut existing_by_key: HashMap<DedupKey, String> = HashMap::new();
    for entry in state.db.list_api_pool_entries()? {
        let key = pool_dedup_key_for_entry(state, &entry, &presets);
        existing_by_key.insert(key, entry.id.clone());
    }

    // 扫描非受管 ApiKey 卡并按去重键收敛候选。
    let mut unique: Vec<ImportCandidate> = Vec::new();
    let mut unique_keys: Vec<DedupKey> = Vec::new();
    let mut scanned_profiles: Vec<(String, DedupKey, Option<String>)> = Vec::new();
    for summary in state.db.list_profiles(None)? {
        if summary.auth_kind != AuthKind::ApiKey {
            continue;
        }
        // 阶段 137 S1：仅扫描池支持范围（claude/codex/pi）内的非受管卡，
        // omp/kimi/copilot/muse/grok 等旧卡不再迁入池。
        if !is_agent_supported_for_pool(summary.agent) {
            continue;
        }
        if pool_id_is_managed(summary.notes.as_deref()) {
            continue;
        }
        let Some(row) = state.db.get_profile(&summary.id)? else {
            continue;
        };
        let payload = match profiles::decrypt_row_payload(state, &row) {
            Ok(p) => p,
            Err(_) => continue,
        };
        let Some(api_key) = payload
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
        else {
            continue;
        };
        let (vendor_id, endpoint_id, provider) =
            classify_existing_profile(&summary, &payload, &presets);
        let base_url = payload
            .base_url
            .clone()
            .or_else(|| summary.base_url.clone())
            .unwrap_or_default()
            .trim()
            .to_string();
        let key: DedupKey = pool_dedup_key(
            &vendor_id,
            &endpoint_id,
            &base_url,
            &api_key,
            &presets,
        );
        scanned_profiles.push((summary.id.clone(), key.clone(), summary.notes.clone()));
        if !unique_keys.contains(&key) {
            unique_keys.push(key);
            let models = import_models_for(
                &summary,
                &vendor_id,
                &endpoint_id,
                summary.agent,
                &presets,
            );
            unique.push(ImportCandidate {
                profile_name: summary.name.clone(),
                agent: summary.agent,
                vendor_id,
                endpoint_id,
                provider,
                base_url,
                api_key,
                models,
            });
        }
    }

    // 每个唯一键归属：已有池条目优先复用（幂等），否则新建。
    let mut pool_id_by_key: HashMap<DedupKey, String> = HashMap::new();
    let mut new_rows: Vec<ApiPoolRow> = Vec::new();
    let mut existing_count = 0usize;
    for candidate in &unique {
        let key: DedupKey = pool_dedup_key(
            &candidate.vendor_id,
            &candidate.endpoint_id,
            &candidate.base_url,
            &candidate.api_key,
            &presets,
        );
        if let Some(id) = existing_by_key.get(&key) {
            pool_id_by_key.insert(key, id.clone());
            existing_count += 1;
            continue;
        }
        let pool_id = Uuid::new_v4().to_string();
        let custom = if candidate.vendor_id == "custom" {
            if candidate.agent == AgentKind::Claude {
                CustomUrls {
                    anthropic: Some(candidate.base_url.clone()),
                    openai: None,
                }
            } else {
                CustomUrls {
                    anthropic: None,
                    openai: Some(candidate.base_url.clone()),
                }
            }
        } else {
            CustomUrls::default()
        };
        let encrypted_api_key = state.crypto.encrypt(candidate.api_key.as_bytes())?;
        new_rows.push(ApiPoolRow {
            id: pool_id.clone(),
            name: candidate.profile_name.clone(),
            vendor_id: candidate.vendor_id.clone(),
            endpoint_id: candidate.endpoint_id.clone(),
            provider: candidate.provider.clone(),
            base_url: candidate.base_url.clone(),
            custom_urls_json: serde_json::to_string(&custom)
                .map_err(|e| ApiError::internal(e.to_string()))?,
            encrypted_api_key,
            models_json: serde_json::to_string(&candidate.models)
                .map_err(|e| ApiError::internal(e.to_string()))?,
            created_at: now.clone(),
            updated_at: now.clone(),
            quota_json: None,
            // 阶段 136 S1a：迁入旧卡来源不保证模型新鲜，首次打开提示刷新。
            models_updated_at: None,
            models_stale: true,
            model_details_json: None,
        });
        pool_id_by_key.insert(key, pool_id);
    }

    let mut profile_updates: Vec<(String, String, String)> = Vec::new();
    for (profile_id, key, notes) in &scanned_profiles {
        if let Some(pool_id) = pool_id_by_key.get(key) {
            profile_updates.push((
                profile_id.clone(),
                append_managed_marker(notes.as_deref(), pool_id),
                now.clone(),
            ));
        }
    }
    let pool_ids: Vec<String> = {
        let mut ids: Vec<String> = unique_keys
            .iter()
            .filter_map(|k| pool_id_by_key.get(k).cloned())
            .collect();
        ids.sort();
        ids.dedup();
        ids
    };

    let mut response = json!({
        "dryRun": dry_run,
        "scanned": scanned_profiles.len(),
        "candidates": unique.len(),
        "newEntries": new_rows.len(),
        "existingEntries": existing_count,
        "taggedProfiles": profile_updates.len(),
        "poolIds": pool_ids,
        "backupId": Value::Null,
    });

    if dry_run {
        return Ok(Json(response));
    }
    if new_rows.is_empty() && profile_updates.is_empty() {
        return Ok(Json(response));
    }

    // C582 #1（R1）：使用 SQLite VACUUM INTO 在线备份生成一致的单文件副本（含全部 WAL 已提交事务），
    // 并落盘 BackupRecord（事务失败时备份记录仍保留）。
    let backup_agent = unique.first().map(|c| c.agent).unwrap_or(AgentKind::Claude);
    let db_path = state.config.db_path();
    let data_dir = state.config.data_dir.clone();
    let backup_id = Uuid::new_v4().to_string();
    let short_id = &backup_id[..8];
    let now = chrono::Utc::now();
    let backup_dir = data_dir
        .join("backups")
        .join(backup_agent.as_str())
        .join(format!("{}-{short_id}", now.format("%Y%m%dT%H%M%SZ")));
    let db_rel = db_path
        .strip_prefix(&data_dir)
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            db_path
                .file_name()
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("panel.db"))
        });
    let dst_db_path = backup_dir.join(&db_rel);
    state
        .db
        .backup_sqlite_consistent(&dst_db_path)
        .map_err(|e| ApiError::internal(format!("failed to create consistent SQLite backup: {e}")))?;
    let record = crate::models::BackupRecord {
        id: backup_id,
        agent: backup_agent,
        reason: "api-pool-import-existing".to_string(),
        backup_dir: backup_dir.display().to_string(),
        files: vec![db_rel.to_string_lossy().into_owned()],
        created_at: now.to_rfc3339(),
        restore_base_dir: Some(data_dir.display().to_string()),
    };
    state.db.insert_backup(&record)?;
    response["backupId"] = json!(record.id);

    // 单事务写入：任一步失败整体回滚（池表与原卡均恢复原状）。
    state
        .db
        .import_api_pool_entries_tx(&new_rows, &profile_updates, fail_after_insert)
        .map_err(|e| ApiError::internal(e.to_string()))?;

    Ok(Json(response))
}

/// `POST /api/v1/api-pool/import-existing`：扫描非受管 ApiKey 卡去重导入
/// 账号池；非 dryRun 时先备份数据库，单事务落盘并给原卡加标记，失败整体回滚。
pub async fn import_existing(
    State(state): State<AppState>,
    body: Option<Json<ImportExistingRequest>>,
) -> Result<Json<Value>, ApiError> {
    let dry_run = body
        .and_then(|Json(r)| r.dry_run)
        .unwrap_or(false);
    import_existing_inner(&state, dry_run, import_fail_after_from_env()).await
}

// --- reconcile（阶段 137 S1，T575） -----------------------------------------

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReconcileApiPoolRequest {
    #[serde(default)]
    pub dry_run: Option<bool>,
    /// 池条目 id → 新名字。
    #[serde(default)]
    pub renames: Option<HashMap<String, String>>,
}

pub(super) const RECONCILE_FAIL_AFTER_ENV: &str = "CODINGHUB_API_POOL_RECONCILE_FAIL_AFTER";

pub(super) fn reconcile_fail_after_from_env() -> Option<usize> {
    std::env::var(RECONCILE_FAIL_AFTER_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
}

/// 从 `notes` 中剥离全部 `managed-by: api-pool:<id>` 标记，保留其余内容
/// （以 `;` 分段、trim 后以 `; ` 连接；标记与正文同段时仅删标记本体）。
pub(super) fn strip_managed_markers(notes: &str) -> String {
    let mut out = notes.to_string();
    let mut ids = pool_ids_from_notes(Some(notes));
    ids.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    for id in &ids {
        for prefix in ["managed-by: api-pool:", "managed-by:api-pool:"] {
            out = out.replace(&format!("{prefix}{id}"), "");
        }
    }
    out.split(';')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("; ")
}

/// 把 `notes` 中引用 `loser_id` 的标记改指 `winner_id`，并去除因此产生的
/// 重复 winner 标记段。只改标记本体，其余内容原样保留。
pub(super) fn replace_pool_reference(notes: &str, loser_id: &str, winner_id: &str) -> String {
    let mut out = notes.to_string();
    for prefix in ["managed-by: api-pool:", "managed-by:api-pool:"] {
        out = out.replace(
            &format!("{prefix}{loser_id}"),
            &format!("managed-by: api-pool:{winner_id}"),
        );
    }
    let winner_marker = managed_marker(winner_id);
    let mut seen_winner = false;
    let mut parts: Vec<String> = Vec::new();
    for part in out.split(';') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if part == winner_marker {
            if seen_winner {
                continue;
            }
            seen_winner = true;
        }
        parts.push(part.to_string());
    }
    parts.join("; ")
}

pub(super) fn pool_models_source_score(row: &ApiPoolRow) -> (String, bool, String) {
    (
        row.models_updated_at.clone().unwrap_or_default(),
        !entry_models(row).is_empty(),
        row.updated_at.clone(),
    )
}

pub(super) fn pool_quota_source_score(row: &ApiPoolRow) -> (String, bool, String) {
    let quota_ts = row
        .quota_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .and_then(|value| {
            value
                .get("updatedAt")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_default();
    let has_quota = row
        .quota_json
        .as_deref()
        .map(str::trim)
        .is_some_and(|raw| !raw.is_empty() && raw != "null");
    (
        quota_ts,
        has_quota,
        row.updated_at.clone(),
    )
}

pub(super) fn reconcile_response(
    dry_run: bool,
    stripped_ids: &[String],
    merged_groups: &[Value],
    loser_ids: &[String],
    renamed_entries: &[Value],
    renamed_ids: &[String],
    remaining_pool_count: usize,
    backup_id: Option<String>,
) -> Json<Value> {
    Json(json!({
        "dryRun": dry_run,
        "strippedProfiles": stripped_ids,
        "strippedProfileCount": stripped_ids.len(),
        "mergedGroups": merged_groups,
        "mergedGroupCount": merged_groups.len(),
        "deletedEntries": loser_ids,
        "renamedEntries": renamed_entries,
        "renamedEntryIds": renamed_ids,
        "renamedEntryCount": renamed_entries.len(),
        "remainingPoolCount": remaining_pool_count,
        "backupId": backup_id.map(Value::String).unwrap_or(Value::Null),
    }))
}

pub(super) async fn reconcile_inner(
    state: &AppState,
    dry_run: bool,
    renames: HashMap<String, String>,
    fail_after: Option<usize>,
) -> Result<Json<Value>, ApiError> {
    let presets = load_vendor_presets(&state.config.data_dir);
    let entries = state.db.list_api_pool_entries()?;
    let profiles = state.db.list_profiles(None)?;
    let now = chrono::Utc::now().to_rfc3339();

    // 1) 先去标记：不支持池的 agent 卡片剥离全部 managed-by 标记（保留其余 notes）。
    let mut stripped_ids: Vec<String> = Vec::new();
    let mut final_notes: HashMap<String, Option<String>> = HashMap::new();
    for profile in &profiles {
        if !is_agent_supported_for_pool(profile.agent)
            && pool_id_is_managed(profile.notes.as_deref())
        {
            stripped_ids.push(profile.id.clone());
            let cleaned = strip_managed_markers(profile.notes.as_deref().unwrap_or(""));
            final_notes.insert(
                profile.id.clone(),
                (!cleaned.trim().is_empty()).then_some(cleaned),
            );
        }
    }
    stripped_ids.sort();

    // 2) 再数引用：只按池支持 agent（claude/codex/pi）统计各池条目引用数。
    let mut ref_counts: HashMap<String, usize> = HashMap::new();
    for profile in &profiles {
        if !is_agent_supported_for_pool(profile.agent) {
            continue;
        }
        for pool_id in pool_ids_from_notes(profile.notes.as_deref()) {
            *ref_counts.entry(pool_id).or_insert(0) += 1;
        }
    }

    // 3) 按统一去重键分组（明文 key 完全一致才算重复），每组选 winner 合并。
    let mut groups_map: HashMap<PoolDedupKey, Vec<ApiPoolRow>> = HashMap::new();
    for entry in &entries {
        groups_map
            .entry(pool_dedup_key_for_entry(state, entry, &presets))
            .or_default()
            .push(entry.clone());
    }
    let mut group_list: Vec<Vec<ApiPoolRow>> = groups_map
        .into_values()
        .filter(|group| group.len() > 1)
        .collect();
    for group in &mut group_list {
        group.sort_by(|a, b| a.id.cmp(&b.id));
    }
    group_list.sort_by(|a, b| a[0].id.cmp(&b[0].id));

    let mut loser_set: BTreeSet<String> = BTreeSet::new();
    let mut loser_ids: Vec<String> = Vec::new();
    let mut merged_groups: Vec<Value> = Vec::new();
    let mut final_rows: HashMap<String, ApiPoolRow> = entries
        .iter()
        .map(|row| (row.id.clone(), row.clone()))
        .collect();

    for group in &group_list {
        let mut ranked: Vec<ApiPoolRow> = group.clone();
        ranked.sort_by(|a, b| {
            let count_a = ref_counts.get(&a.id).copied().unwrap_or(0);
            let count_b = ref_counts.get(&b.id).copied().unwrap_or(0);
            count_b
                .cmp(&count_a)
                .then_with(|| a.created_at.cmp(&b.created_at))
                .then_with(|| a.id.cmp(&b.id))
        });
        let winner = ranked[0].clone();
        let losers: Vec<ApiPoolRow> = ranked[1..].to_vec();

        // winner 模型列表取组内较新一份（models_updated_at 优先，其次非空/updated_at）。
        let mut model_candidates: Vec<ApiPoolRow> = group.clone();
        model_candidates.sort_by(|a, b| {
            pool_models_source_score(b)
                .cmp(&pool_models_source_score(a))
                .then_with(|| a.id.cmp(&b.id))
        });
        let model_source = model_candidates[0].clone();
        // winner 额度快照取组内较新一份（quota updatedAt 优先，其次非空/updated_at）。
        let mut quota_candidates: Vec<ApiPoolRow> = group.clone();
        quota_candidates.sort_by(|a, b| {
            pool_quota_source_score(b)
                .cmp(&pool_quota_source_score(a))
                .then_with(|| a.id.cmp(&b.id))
        });
        let quota_source = quota_candidates[0].clone();

        if let Some(winner_row) = final_rows.get_mut(&winner.id) {
            winner_row.models_json = model_source.models_json.clone();
            winner_row.model_details_json = model_source.model_details_json.clone();
            winner_row.models_updated_at = model_source.models_updated_at.clone();
            winner_row.models_stale = model_source.models_stale;
            winner_row.quota_json = quota_source.quota_json.clone();
        }

        // 引用 loser 的支持池卡片 notes 改指 winner。
        for profile in &profiles {
            if !is_agent_supported_for_pool(profile.agent) {
                continue;
            }
            let current_notes: Option<String> = match final_notes.get(&profile.id) {
                Some(notes) => notes.clone(),
                None => profile.notes.clone(),
            };
            let Some(notes) = current_notes else {
                continue;
            };
            let mut new_notes = notes.clone();
            for loser in &losers {
                new_notes = replace_pool_reference(&new_notes, &loser.id, &winner.id);
            }
            if new_notes != notes {
                final_notes.insert(profile.id.clone(), Some(new_notes));
            }
        }

        for loser in &losers {
            loser_ids.push(loser.id.clone());
            loser_set.insert(loser.id.clone());
        }
        merged_groups.push(json!({
            "winnerId": winner.id,
            "winnerName": winner.name,
            "loserIds": losers.iter().map(|loser| loser.id.clone()).collect::<Vec<_>>(),
            "loserNames": losers.iter().map(|loser| loser.name.clone()).collect::<Vec<_>>(),
        }));
    }
    loser_ids.sort();
    merged_groups.sort_by(|a, b| {
        a["winnerId"]
            .as_str()
            .unwrap_or("")
            .cmp(b["winnerId"].as_str().unwrap_or(""))
    });

    // 4) 按 renames 改名（池条目 id → 新名字；跳过空名/不存在/已删 loser）。
    let mut rename_keys: Vec<String> = renames.keys().cloned().collect();
    rename_keys.sort();
    let mut renamed_entries: Vec<Value> = Vec::new();
    let mut renamed_ids: Vec<String> = Vec::new();
    for rename_id in &rename_keys {
        let new_name = renames
            .get(rename_id)
            .map(|name| name.trim().to_string())
            .unwrap_or_default();
        if new_name.is_empty() || loser_set.contains(rename_id) {
            continue;
        }
        let Some(row) = final_rows.get_mut(rename_id) else {
            continue;
        };
        if row.name == new_name {
            continue;
        }
        let from_name = row.name.clone();
        row.name = new_name;
        renamed_ids.push(rename_id.clone());
        renamed_entries.push(json!({
            "id": rename_id,
            "fromName": from_name,
            "toName": row.name,
            "name": row.name,
        }));
    }

    let remaining_pool_count = entries.len().saturating_sub(loser_ids.len());

    // 变更集：卡片 notes 回写 + winner 行更新 + loser 删除。
    let mut profile_updates: Vec<(String, Option<String>, String)> = Vec::new();
    for (profile_id, notes) in &final_notes {
        let original_notes = profiles
            .iter()
            .find(|profile| &profile.id == profile_id)
            .and_then(|profile| profile.notes.clone());
        if *notes != original_notes {
            profile_updates.push((profile_id.clone(), notes.clone(), now.clone()));
        }
    }
    profile_updates.sort_by(|a, b| a.0.cmp(&b.0));

    let original_by_id: HashMap<String, ApiPoolRow> = entries
        .iter()
        .map(|row| (row.id.clone(), row.clone()))
        .collect();
    let mut winner_updates: Vec<ApiPoolRow> = Vec::new();
    for (id, row) in &final_rows {
        if loser_set.contains(id) {
            continue;
        }
        let original = &original_by_id[id];
        let changed = row.name != original.name
            || row.models_json != original.models_json
            || row.model_details_json != original.model_details_json
            || row.models_updated_at != original.models_updated_at
            || row.models_stale != original.models_stale
            || row.quota_json != original.quota_json;
        if changed {
            let mut updated = row.clone();
            updated.updated_at = now.clone();
            winner_updates.push(updated);
        }
    }
    winner_updates.sort_by(|a, b| a.id.cmp(&b.id));

    let has_changes =
        !profile_updates.is_empty() || !winner_updates.is_empty() || !loser_ids.is_empty();

    if dry_run {
        // 零写入、不创建备份。
        return Ok(reconcile_response(
            true,
            &stripped_ids,
            &merged_groups,
            &loser_ids,
            &renamed_entries,
            &renamed_ids,
            remaining_pool_count,
            None,
        ));
    }
    if !has_changes {
        // 幂等：第二次执行 0 变更（不备份、不写库）。
        return Ok(reconcile_response(
            false,
            &stripped_ids,
            &merged_groups,
            &loser_ids,
            &renamed_entries,
            &renamed_ids,
            remaining_pool_count,
            None,
        ));
    }

    // 先一致性备份面板数据库（VACUUM INTO 含全部 WAL 已提交事务），再单事务执行。
    // 只改面板数据库，绝不触碰 ~/.omp/ 或任何 CLI 目录；providerOptions /
    // runtime_settings / model / encrypted_payload 在事务内一字不动。
    let db_path = state.config.db_path();
    let data_dir = state.config.data_dir.clone();
    let backup_id = Uuid::new_v4().to_string();
    let short_id = &backup_id[..8];
    let backup_now = chrono::Utc::now();
    let backup_dir = data_dir
        .join("backups")
        .join("api-pool-reconcile")
        .join(format!("{}-{short_id}", backup_now.format("%Y%m%dT%H%M%SZ")));
    let db_rel = db_path
        .strip_prefix(&data_dir)
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            db_path
                .file_name()
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("panel.db"))
        });
    let dst_db_path = backup_dir.join(&db_rel);
    state
        .db
        .backup_sqlite_consistent(&dst_db_path)
        .map_err(|e| ApiError::internal(format!("failed to create consistent SQLite backup: {e}")))?;
    let record = crate::models::BackupRecord {
        id: backup_id.clone(),
        agent: AgentKind::Claude,
        reason: "api-pool-reconcile".to_string(),
        backup_dir: backup_dir.display().to_string(),
        files: vec![db_rel.to_string_lossy().into_owned()],
        created_at: backup_now.to_rfc3339(),
        restore_base_dir: Some(data_dir.display().to_string()),
    };
    state.db.insert_backup(&record)?;

    state
        .db
        .reconcile_api_pool_tx(&profile_updates, &winner_updates, &loser_ids, fail_after)
        .map_err(|e| ApiError::internal(e.to_string()))?;

    Ok(reconcile_response(
        false,
        &stripped_ids,
        &merged_groups,
        &loser_ids,
        &renamed_entries,
        &renamed_ids,
        remaining_pool_count,
        Some(backup_id),
    ))
}

/// `POST /api/v1/api-pool/reconcile`（阶段 137 S1，T575）：一次性整理
/// 不支持 agent 的受管标记、重复池条目与条目改名；`dryRun=true` 零写入
/// 返回计划，`dryRun=false` 先备份再单事务执行（幂等可重复）。路由注册
/// 必须位于 `/api-pool/{id}` 之前（见 `api::build_router`）。
pub async fn reconcile_api_pool(
    State(state): State<AppState>,
    body: Option<Json<ReconcileApiPoolRequest>>,
) -> Result<Json<Value>, ApiError> {
    let req = body.map(|Json(request)| request).unwrap_or_default();
    let dry_run = req.dry_run.unwrap_or(false);
    reconcile_inner(
        &state,
        dry_run,
        req.renames.unwrap_or_default(),
        reconcile_fail_after_from_env(),
    )
    .await
}
