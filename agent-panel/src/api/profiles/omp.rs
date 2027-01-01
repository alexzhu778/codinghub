use super::*;


#[derive(Debug, Deserialize)]
pub struct ListProfilesQuery {
    pub agent: Option<String>,
}


/// 089 整改：列表卡片 + 该卡实时能力矩阵。能力矩阵不是 DB 字段（零迁移），
/// 由读路径按卡实时探测，前端据此裁剪模型列表里的不支持字段。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileListEntry {
    #[serde(flatten)]
    pub summary: ProfileSummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_capabilities: Option<AgentRuntimeCapabilities>,
}


/// 090 S1 (C188)：OMP 已录 API 只读视图。仅暴露 provider id / 展示名 /
/// 鉴权类型与配置关联信息；绝不读取或回传凭据列、密钥字段或宿主绝对路径。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OmpProviderEntry {
    pub provider_id: String,
    pub display_name: String,
    pub auth_type: String,
    #[serde(default)]
    pub sources: Vec<String>,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub api: Option<String>,
    pub disabled: bool,
    #[serde(default)]
    pub configured_models: Vec<String>,
}


#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OmpConfigSummary {
    #[serde(default)]
    pub default_model: Option<String>,
    #[serde(default)]
    pub model_roles: BTreeMap<String, String>,
    #[serde(default)]
    pub enabled_models: Vec<String>,
}


#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OmpProvidersResponse {
    pub providers: Vec<OmpProviderEntry>,
    pub config_summary: OmpConfigSummary,
    #[serde(default)]
    pub warning: Option<String>,
}


#[derive(Debug, Default)]
pub(super) struct OmpProviderAccum {
    pub(super) auth_type: Option<String>,
    pub(super) display_name: Option<String>,
    pub(super) base_url: Option<String>,
    pub(super) api: Option<String>,
    pub(super) disabled: bool,
    pub(super) sources: Vec<String>,
    pub(super) configured_models: Vec<String>,
}


#[derive(Debug, Default)]
pub(super) struct OmpModelsProviderInfo {
    pub(super) display_name: Option<String>,
    pub(super) base_url: Option<String>,
    pub(super) api: Option<String>,
}


#[derive(Debug, Default)]
pub(super) struct OmpConfigScan {
    pub(super) default_model: Option<String>,
    pub(super) default_provider: Option<String>,
    pub(super) model_roles: BTreeMap<String, String>,
    pub(super) enabled_models: Vec<String>,
}


#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum OmpConfigSection {
    ModelRoles,
    EnabledModels,
}


/// `GET /api/v1/agents/omp/providers`：只读列出 OMP 宿主目录中已录 provider。
/// 数据源全部只读（agent.db 先复制到面板临时快照目录，再以
/// SQLITE_OPEN_READ_ONLY 打开副本），缺失文件不报错，单个来源失败仅追加非致命
/// warning。快照父目录固定为面板自己的 `data_dir/tmp`，绝不在 omp_dir 写任何文件。
pub async fn list_omp_providers(
    State(state): State<AppState>,
) -> Result<Json<OmpProvidersResponse>, ApiError> {
    let omp_dir = crate::providers::pi::pi_family_dir(&state.config.user_home, AgentKind::Omp);
    let snapshot_parent = state.config.data_dir.join("tmp");
    Ok(Json(collect_omp_providers_with_snapshot_parent(
        &omp_dir,
        &snapshot_parent,
    )))
}


/// 兼容既有调用点的薄包装：单测等无 AppState 场景默认使用系统临时目录下的
/// 面板专属快照父目录；真实 HTTP 路径始终显式传入 `data_dir/tmp`。
#[allow(dead_code)]
pub(super) fn collect_omp_providers(omp_dir: &FsPath) -> OmpProvidersResponse {
    let snapshot_parent = std::env::temp_dir().join("agent-panel-omp-snapshots");
    collect_omp_providers_with_snapshot_parent(omp_dir, &snapshot_parent)
}


pub(crate) fn collect_omp_providers_with_snapshot_parent(
    omp_dir: &FsPath,
    snapshot_parent: &FsPath,
) -> OmpProvidersResponse {
    let mut warnings: Vec<String> = Vec::new();
    let mut acc: BTreeMap<String, OmpProviderAccum> = BTreeMap::new();

    collect_omp_providers_from_agent_db(omp_dir, snapshot_parent, &mut acc, &mut warnings);

    match read_omp_text_candidate(omp_dir, &["models.yml", "models.yaml"]) {
        Ok(Some(text)) => {
            for (provider_id, info) in scan_omp_models_yaml(&text) {
                let entry = acc.entry(provider_id).or_default();
                add_omp_source(entry, "models_yml");
                if let Some(name) = info.display_name.filter(|s| !s.trim().is_empty()) {
                    // models.yml 的 name 是唯一允许覆盖友好名/ID 的展示名来源。
                    entry.display_name = Some(name);
                }
                if let Some(base_url) = info.base_url.filter(|s| !s.trim().is_empty()) {
                    entry.base_url = Some(base_url);
                }
                if let Some(api) = info.api.filter(|s| !s.trim().is_empty()) {
                    entry.api = Some(api);
                }
            }
        }
        Ok(None) => {}
        Err(()) => push_omp_warning(
            &mut warnings,
            "models.yml 读取失败，已跳过该数据源",
        ),
    }

    // S8a / I-213：`agent.db` 是当前 OMP 的权威 provider 库。只要它存在，
    // 遗留 `auth.json` 就已被完全取代 —— 绝不读取或并入其中残留的旧 provider
    // （如 `kimi-coding` / `zai-coding-cn`）污染面板列表。仅在 `agent.db` 缺失
    // 的旧安装上保留 `auth.json` 回退兼容。以下遗留读取仍只取顶层 provider 键
    // 与 type；key/access/refresh/token 等字段不进入任何结构体，更不会写入
    // 响应或日志。
    let has_agent_db = omp_dir.join("agent.db").is_file();
    if !has_agent_db {
        let auth_path = omp_dir.join("auth.json");
        if auth_path.exists() {
            match std::fs::read_to_string(&auth_path) {
                Ok(text) => {
                    match serde_json::from_str::<BTreeMap<String, OmpLegacyAuthEntry>>(&text) {
                        Ok(entries) => {
                            for (provider_id, entry) in entries {
                                let provider_id = provider_id.trim();
                                if provider_id.is_empty() {
                                    continue;
                                }
                                let provider = acc.entry(provider_id.to_string()).or_default();
                                add_omp_source(provider, "auth_json");
                                if provider.auth_type.is_none() {
                                    provider.auth_type = normalize_omp_auth_type(entry.auth_type);
                                }
                            }
                        }
                        Err(_) => push_omp_warning(
                            &mut warnings,
                            "auth.json 解析失败，已跳过该数据源",
                        ),
                    }
                }
                Err(_) => push_omp_warning(
                    &mut warnings,
                    "auth.json 读取失败，已跳过该数据源",
                ),
            }
        }
    }

    let config_scan = match read_omp_text_candidate(omp_dir, &["config.yml", "config.yaml"]) {
        Ok(Some(text)) => Some(scan_omp_config_yaml(&text)),
        Ok(None) => None,
        Err(()) => {
            push_omp_warning(
                &mut warnings,
                "config.yml 读取失败，已跳过该数据源",
            );
            None
        }
    };

    let (default_model, model_roles, enabled_models) = if let Some(scan) = config_scan {
        // 配置只用于给已发现 provider 补充模型提示，绝不凭空新增“未录 API”。
        for value in scan.model_roles.values() {
            attach_omp_model_ref(&mut acc, value);
        }
        for value in &scan.enabled_models {
            attach_omp_model_ref(&mut acc, value);
        }
        if let (Some(default_provider), Some(default_model)) =
            (scan.default_provider.as_deref(), scan.default_model.as_deref())
        {
            attach_omp_model_for_provider(&mut acc, default_provider, default_model);
        }
        let summary_default = scan
            .default_model
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                scan.model_roles.get("default").map(|raw| {
                    split_omp_model_ref(raw)
                        .map(|(_, model)| model)
                        .unwrap_or_else(|| strip_omp_thinking_suffix(raw))
                })
            });
        (summary_default, scan.model_roles, scan.enabled_models)
    } else {
        (None, BTreeMap::new(), Vec::new())
    };

    let mut providers: Vec<OmpProviderEntry> = Vec::with_capacity(acc.len());
    for (provider_id, accum) in acc {
        let mut configured_models = accum.configured_models;
        configured_models.sort();
        configured_models.dedup();
        let display_name = accum
            .display_name
            .filter(|s| !s.trim().is_empty())
            .or_else(|| friendly_omp_provider_name(&provider_id).map(str::to_string))
            .unwrap_or_else(|| provider_id.clone());
        let auth_type = accum
            .auth_type
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "api_key".to_string());
        providers.push(OmpProviderEntry {
            provider_id,
            display_name,
            auth_type,
            sources: accum.sources,
            base_url: accum.base_url,
            api: accum.api,
            disabled: accum.disabled,
            configured_models,
        });
    }

    OmpProvidersResponse {
        providers,
        config_summary: OmpConfigSummary {
            default_model,
            model_roles,
            enabled_models,
        },
        warning: if warnings.is_empty() {
            None
        } else {
            Some(warnings.join("；"))
        },
    }
}


#[derive(Debug, Default, Deserialize)]
pub(super) struct OmpLegacyAuthEntry {
    #[serde(rename = "type", default)]
    pub(super) auth_type: Option<String>,
}


/// 快照临时目录 RAII 守卫：无论成功、失败、提前 return 还是 panic，读完即删。
pub(super) struct SnapshotDirGuard(PathBuf);


impl Drop for SnapshotDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}


pub(super) fn create_omp_snapshot_dir(snapshot_parent: &FsPath) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(snapshot_parent)?;
    let snapshot_dir = snapshot_parent.join(format!("omp-db-snapshot-{}", Uuid::new_v4()));
    #[allow(unused_mut)]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&snapshot_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // 显式 set_permissions，防止进程 umask 放大临时目录权限。
        std::fs::set_permissions(&snapshot_dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(snapshot_dir)
}


pub(super) fn collect_omp_providers_from_agent_db(
    omp_dir: &FsPath,
    snapshot_parent: &FsPath,
    acc: &mut BTreeMap<String, OmpProviderAccum>,
    warnings: &mut Vec<String>,
) {
    let db_path = omp_dir.join("agent.db");
    if !db_path.exists() {
        return;
    }

    // 真实 omp 的 agent.db 使用 SQLite WAL 模式。若直接在 omp_dir 内以只读方式打开，
    // SQLite 仍会在源目录新建或改写 agent.db-wal / agent.db-shm 伴生文件，违反
    // 「不写任何 omp 文件」的只读合同。因此先把 agent.db（以及可能存在的 -wal）
    // 复制到面板自己的临时快照目录，再在副本上只读查询；-shm 绝不复制，由 SQLite
    // 在快照目录内按 WAL 自行重建。
    let snapshot_dir = match create_omp_snapshot_dir(snapshot_parent) {
        Ok(dir) => dir,
        Err(_) => {
            push_omp_warning(warnings, "agent.db 快照目录创建失败，已跳过该数据源");
            return;
        }
    };
    // 守卫必须声明在 Connection 之前：Drop 顺序保证连接先关闭句柄，守卫后删目录。
    let _snapshot_guard = SnapshotDirGuard(snapshot_dir.clone());

    let snapshot_db = snapshot_dir.join("agent.db");
    if std::fs::copy(&db_path, &snapshot_db).is_err() {
        push_omp_warning(warnings, "agent.db 快照复制失败，已跳过该数据源");
        return;
    }
    let mut snapshot_files = vec![snapshot_db.clone()];

    // 未 checkpoint 的 WAL 帧里可能有最新行，必须一并复制；没有 -wal（NotFound）
    // 属于正常情况，其余复制错误按该数据源失败处理。
    let wal_src = omp_dir.join("agent.db-wal");
    let snapshot_wal = snapshot_dir.join("agent.db-wal");
    match std::fs::copy(&wal_src, &snapshot_wal) {
        Ok(_) => snapshot_files.push(snapshot_wal),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => {
            push_omp_warning(warnings, "agent.db 快照复制失败，已跳过该数据源");
            return;
        }
    }

    // 副本仅当前进程可读：既防止敏感内容被其他用户读取，也避免源文件的只读权限
    // 影响 SQLite 在副本目录内按 WAL 重建 -shm。
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for path in &snapshot_files {
            if std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).is_err() {
                push_omp_warning(warnings, "agent.db 快照复制失败，已跳过该数据源");
                return;
            }
        }
    }

    // C188：只在快照副本上只读打开，绝不重试写锁、绝不在 omp_dir 创建任何文件。
    let conn = match rusqlite::Connection::open_with_flags(
        &snapshot_db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    ) {
        Ok(conn) => conn,
        Err(_) => {
            push_omp_warning(
                warnings,
                "agent.db 只读打开失败，已跳过该数据源",
            );
            return;
        }
    };

    // 白名单三列：绝不 SELECT data / salt / identity_key。
    let rows: rusqlite::Result<Vec<(Option<String>, Option<String>, Option<String>)>> = (|| {
        let mut stmt = conn.prepare(
            "SELECT provider, credential_type, disabled_cause FROM auth_credentials ORDER BY id ASC",
        )?;
        let mapped = stmt.query_map([], |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in mapped {
            out.push(row?);
        }
        Ok(out)
    })();

    match rows {
        Ok(rows) => {
            for (provider, credential_type, disabled_cause) in rows {
                let Some(provider) = provider.as_deref().map(str::trim).filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let entry = acc.entry(provider.to_string()).or_default();
                add_omp_source(entry, "agent_db");
                if entry.auth_type.is_none() {
                    entry.auth_type = normalize_omp_auth_type(credential_type);
                }
                if disabled_cause
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty())
                {
                    entry.disabled = true;
                }
            }
        }
        Err(_) => push_omp_warning(
            warnings,
            "agent.db 只读读取失败，已跳过该数据源",
        ),
    }
}


pub(super) fn normalize_omp_auth_type(raw: Option<String>) -> Option<String> {
    raw.map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
}


pub(super) fn add_omp_source(entry: &mut OmpProviderAccum, source: &str) {
    if !entry.sources.iter().any(|s| s == source) {
        entry.sources.push(source.to_string());
    }
}


pub(super) fn push_omp_warning(warnings: &mut Vec<String>, warning: &str) {
    if !warnings.iter().any(|s| s == warning) {
        warnings.push(warning.to_string());
    }
}


pub(super) fn read_omp_text_candidate(omp_dir: &FsPath, names: &[&str]) -> Result<Option<String>, ()> {
    for name in names {
        let path = omp_dir.join(name);
        if path.exists() {
            return std::fs::read_to_string(path).map(Some).map_err(|_| ());
        }
    }
    Ok(None)
}


pub(super) fn friendly_omp_provider_name(provider_id: &str) -> Option<&'static str> {
    match provider_id {
        "zhipu-coding-plan" => Some("智谱 Coding Plan"),
        "kimi-code" => Some("Kimi Code"),
        "kimi-code-global" => Some("Kimi Code (Global)"),
        "deepseek" => Some("DeepSeek"),
        "opencode-go" => Some("OpenCode Go"),
        "moonshot" => Some("Moonshot"),
        "anthropic" => Some("Anthropic"),
        "openai" => Some("OpenAI"),
        "google" => Some("Google"),
        "zai" => Some("Z.AI"),
        _ => None,
    }
}


pub(super) fn attach_omp_model_ref(acc: &mut BTreeMap<String, OmpProviderAccum>, raw: &str) {
    let Some((provider_id, model)) = split_omp_model_ref(raw) else {
        return;
    };
    attach_omp_model_for_provider(acc, &provider_id, &model);
}


pub(super) fn attach_omp_model_for_provider(
    acc: &mut BTreeMap<String, OmpProviderAccum>,
    provider_id: &str,
    model: &str,
) {
    let Some(entry) = acc.get_mut(provider_id.trim()) else {
        return;
    };
    let model = strip_omp_thinking_suffix(model.trim());
    if !model.is_empty() && !entry.configured_models.iter().any(|m| m == &model) {
        entry.configured_models.push(model);
    }
}


pub(super) fn split_omp_model_ref(raw: &str) -> Option<(String, String)> {
    let raw = raw.trim();
    let (provider_id, model) = raw.split_once('/')?;
    let provider_id = provider_id.trim();
    let model = strip_omp_thinking_suffix(model.trim());
    if provider_id.is_empty() || model.is_empty() {
        return None;
    }
    Some((provider_id.to_string(), model))
}


pub(super) fn strip_omp_thinking_suffix(model: &str) -> String {
    const THINKING_LEVELS: &[&str] = &[
        "off", "none", "minimal", "low", "medium", "high", "xhigh", "max",
    ];
    if let Some((base, level)) = model.rsplit_once(':') {
        let level = level.trim().to_ascii_lowercase();
        if !base.trim().is_empty() && THINKING_LEVELS.contains(&level.as_str()) {
            return base.trim().to_string();
        }
    }
    model.trim().to_string()
}


/// 轻量行级 YAML 扫描：只提取 `providers.<id>` 的直接非密标量属性。
/// 任何 apiKey / key / token / secret 行直接丢弃，既不进入结构体也不写日志。
pub(super) fn scan_omp_models_yaml(text: &str) -> BTreeMap<String, OmpModelsProviderInfo> {
    let mut providers: BTreeMap<String, OmpModelsProviderInfo> = BTreeMap::new();
    let mut in_providers = false;
    let mut providers_indent = 0usize;
    let mut provider_indent: Option<usize> = None;
    let mut current_provider: Option<String> = None;

    for raw_line in text.lines() {
        let line = omp_yaml_strip_comment(raw_line);
        if line.trim().is_empty() {
            continue;
        }
        let indent = omp_yaml_indent(line);
        let trimmed = line.trim_start();

        if !in_providers {
            if let Some((key, _)) = omp_yaml_split_key_value(trimmed) {
                if omp_yaml_unquote(&key) == "providers" {
                    in_providers = true;
                    providers_indent = indent;
                    provider_indent = None;
                    current_provider = None;
                }
            }
            continue;
        }

        if indent <= providers_indent {
            in_providers = false;
            provider_indent = None;
            current_provider = None;
            continue;
        }

        if provider_indent.is_none() {
            provider_indent = Some(indent);
        }
        let p_indent = provider_indent.unwrap_or(indent);
        if indent < p_indent {
            in_providers = false;
            provider_indent = None;
            current_provider = None;
            continue;
        }

        if indent == p_indent {
            current_provider = None;
            if trimmed.starts_with("- ") {
                continue;
            }
            let Some((key, value)) = omp_yaml_split_key_value(trimmed) else {
                continue;
            };
            let provider_id = omp_yaml_unquote(&key);
            if provider_id.is_empty() {
                continue;
            }
            let value = value.trim();
            if value.is_empty() || value == "{}" {
                providers.entry(provider_id.clone()).or_default();
                current_provider = Some(provider_id);
            }
            continue;
        }

        // 只接受 provider 的直接子标量；更深层的 models[] 属性一律忽略。
        if indent != p_indent + 2 {
            continue;
        }
        let Some(provider_id) = current_provider.as_deref() else {
            continue;
        };
        let Some((key, value)) = omp_yaml_split_key_value(trimmed) else {
            continue;
        };
        let key = omp_yaml_unquote(&key);
        if is_omp_secret_yaml_key(&key) {
            continue;
        }
        let value = omp_yaml_unquote(&value);
        if value.trim().is_empty() {
            continue;
        }
        let Some(info) = providers.get_mut(provider_id) else {
            continue;
        };
        match key.as_str() {
            "name" => info.display_name = Some(value),
            "baseUrl" => info.base_url = Some(value),
            "api" => info.api = Some(value),
            _ => {}
        }
    }

    providers
}


pub(super) fn is_omp_secret_yaml_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    lower.contains("apikey")
        || lower.contains("token")
        || lower.contains("secret")
        || lower == "key"
        || lower.ends_with("key")
}


/// `config.yml` 只取展示信息：defaultModel / modelRoles / enabledModels。
pub(super) fn scan_omp_config_yaml(text: &str) -> OmpConfigScan {
    let mut scan = OmpConfigScan::default();
    let mut section: Option<OmpConfigSection> = None;
    let mut section_child_indent: Option<usize> = None;

    for raw_line in text.lines() {
        let line = omp_yaml_strip_comment(raw_line);
        if line.trim().is_empty() {
            continue;
        }
        let indent = omp_yaml_indent(line);
        let trimmed = line.trim_start();

        if indent == 0 {
            section = None;
            section_child_indent = None;
            let Some((raw_key, raw_value)) = omp_yaml_split_key_value(trimmed) else {
                continue;
            };
            let key = omp_yaml_unquote(&raw_key);
            let value = raw_value.trim();
            match key.as_str() {
                "defaultModel" => {
                    let value = omp_yaml_unquote(value);
                    if !value.trim().is_empty() {
                        scan.default_model = Some(value);
                    }
                }
                "defaultProvider" => {
                    let value = omp_yaml_unquote(value);
                    if !value.trim().is_empty() {
                        scan.default_provider = Some(value);
                    }
                }
                "modelRoles" => {
                    if value.starts_with('{') {
                        for (role, model) in parse_omp_inline_map(value) {
                            if !role.trim().is_empty() {
                                scan.model_roles.insert(role, model);
                            }
                        }
                    } else {
                        section = Some(OmpConfigSection::ModelRoles);
                    }
                }
                "enabledModels" => {
                    if value.starts_with('[') {
                        for model in parse_omp_inline_list(value) {
                            push_omp_unique(&mut scan.enabled_models, model);
                        }
                    } else {
                        section = Some(OmpConfigSection::EnabledModels);
                    }
                }
                _ => {}
            }
            continue;
        }

        let Some(current_section) = section else {
            continue;
        };
        if section_child_indent.is_none() {
            section_child_indent = Some(indent);
        }
        if indent != section_child_indent.unwrap_or(indent) {
            continue;
        }
        match current_section {
            OmpConfigSection::ModelRoles => {
                let Some((role, model)) = omp_yaml_split_key_value(trimmed) else {
                    continue;
                };
                let role = omp_yaml_unquote(&role);
                if role.trim().is_empty() {
                    continue;
                }
                scan.model_roles.insert(role, omp_yaml_unquote(&model));
            }
            OmpConfigSection::EnabledModels => {
                let Some(model) = trimmed.strip_prefix("- ") else {
                    continue;
                };
                let model = omp_yaml_unquote(model);
                if !model.trim().is_empty() {
                    push_omp_unique(&mut scan.enabled_models, model);
                }
            }
        }
    }

    scan
}


pub(super) fn push_omp_unique(values: &mut Vec<String>, value: String) {
    if !value.trim().is_empty() && !values.iter().any(|v| v == &value) {
        values.push(value);
    }
}


pub(super) fn parse_omp_inline_list(raw: &str) -> Vec<String> {
    let inner = raw
        .trim()
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw);
    omp_split_top_level(inner, ',')
        .into_iter()
        .map(omp_yaml_unquote)
        .filter(|s| !s.trim().is_empty())
        .collect()
}


pub(super) fn parse_omp_inline_map(raw: &str) -> Vec<(String, String)> {
    let inner = raw
        .trim()
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .unwrap_or(raw);
    omp_split_top_level(inner, ',')
        .into_iter()
        .filter_map(|part| {
            let (key, value) = omp_yaml_split_key_value(part)?;
            let key = omp_yaml_unquote(&key);
            if key.trim().is_empty() {
                return None;
            }
            Some((key, omp_yaml_unquote(&value)))
        })
        .collect()
}


pub(super) fn omp_yaml_indent(line: &str) -> usize {
    line.bytes().take_while(|b| *b == b' ').count()
}


pub(super) fn omp_yaml_strip_comment(raw: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = raw.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        if in_double {
            match ch {
                '\\' => {
                    chars.next();
                }
                '"' => in_double = false,
                _ => {}
            }
            continue;
        }
        if in_single {
            if ch == '\'' {
                if matches!(chars.peek(), Some((_, '\''))) {
                    chars.next();
                } else {
                    in_single = false;
                }
            }
            continue;
        }
        match ch {
            '\'' => in_single = true,
            '"' => in_double = true,
            '#' if idx == 0
                || raw[..idx]
                    .chars()
                    .next_back()
                    .is_some_and(char::is_whitespace) =>
            {
                return raw[..idx].trim_end();
            }
            _ => {}
        }
    }
    raw.trim_end()
}


pub(super) fn omp_yaml_split_key_value(raw: &str) -> Option<(String, String)> {
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = raw.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        if in_double {
            match ch {
                '\\' => {
                    chars.next();
                }
                '"' => in_double = false,
                _ => {}
            }
            continue;
        }
        if in_single {
            if ch == '\'' {
                if matches!(chars.peek(), Some((_, '\''))) {
                    chars.next();
                } else {
                    in_single = false;
                }
            }
            continue;
        }
        match ch {
            '\'' => in_single = true,
            '"' => in_double = true,
            ':' => {
                let key = raw[..idx].trim();
                if key.is_empty() {
                    return None;
                }
                return Some((key.to_string(), raw[idx + 1..].trim().to_string()));
            }
            _ => {}
        }
    }
    None
}


pub(super) fn omp_yaml_unquote(raw: &str) -> String {
    let value = raw.trim();
    if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
        let inner = &value[1..value.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch != '\\' {
                out.push(ch);
                continue;
            }
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some(other) => out.push(other),
                None => out.push('\\'),
            }
        }
        return out;
    }
    if value.len() >= 2 && value.starts_with('\'') && value.ends_with('\'') {
        return value[1..value.len() - 1].replace("''", "'");
    }
    value.to_string()
}


pub(super) fn omp_split_top_level(raw: &str, delimiter: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (idx, ch) in raw.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            continue;
        }
        match ch {
            '\'' => in_single = true,
            '"' => in_double = true,
            _ if ch == delimiter => {
                parts.push(raw[start..idx].trim());
                start = idx + ch.len_utf8();
            }
            _ => {}
        }
    }
    parts.push(raw[start..].trim());
    parts.into_iter().filter(|s| !s.is_empty()).collect()
}


pub async fn list_profiles(
    State(state): State<AppState>,
    Query(query): Query<ListProfilesQuery>,
) -> Result<Json<Vec<ProfileListEntry>>, ApiError> {
    let agent = match query.agent.as_deref().filter(|s| !s.trim().is_empty()) {
        Some(raw) => {
            Some(AgentKind::from_str(raw).map_err(|e| ApiError::bad_request(e.to_string()))?)
        }
        None => None,
    };

    let mut profiles = state.db.list_profiles(agent)?;
    // 老 API 卡惰性迁移：仅对缺 runtime_settings 的 ApiKey 卡逐个回填
    // （解密 + 落盘一次），后续列表查询零解密。单卡失败不阻塞整张列表。
    for p in profiles.iter_mut() {
        if p.runtime_settings.is_none()
            && p.auth_kind == AuthKind::ApiKey
            && supports_runtime_settings_agent(p.agent)
        {
            if let Some(row) = state.db.get_profile(&p.id)? {
                match ensure_api_runtime_settings_seeded(&state, &row) {
                    Ok(Some(seeded)) => p.runtime_settings = Some(seeded),
                    Ok(None) => {}
                    Err(err) => {
                        tracing::warn!(
                            "lazy runtime-settings seed failed for profile '{}': {}",
                            p.name,
                            err.message
                        );
                    }
                }
            }
        }
    }
    // I-064: Pi 多厂商共存态实时标注（provider_id / 是否当前生效密钥）。
    annotate_pi_live_status(&state, &mut profiles);
    // 074 S1：宿主默认目录元数据运行态标注（isHostDefault / hostApiRemnants）。
    annotate_host_default_metadata(&state, &mut profiles);
    // 089 整改：能力矩阵读时裁剪。Pi 扩展探测整张列表只做一次（仅当存在 Pi
    // 卡时才探测），随后逐卡按自身 agent/authKind 求 caps；过滤只作用于本次
    // 响应副本，绝不回写 DB（历史残留字段在下次保存时由写路径清理）。
    let pi_subagents_installed = profiles
        .iter()
        .any(|p| p.agent == AgentKind::Pi)
        .then(|| crate::providers::pi::detect_pi_subagents_extension(&state.config.user_home));
    let mut entries = Vec::with_capacity(profiles.len());
    for mut p in profiles {
        let caps = runtime_capabilities_for_paths(
            p.agent,
            Some(p.auth_kind),
            pi_subagents_installed,
            &state.config.data_dir,
            &state.config.user_home,
        );
        // C182：存储裁剪仅按 TOML 静态 support="no"（pi_subagents_installed = None），
        // 避免运行时环境探测缺失洗掉 partial 能力已存配置；返回 UI 的 caps 仍用实时探测。
        let storage_caps = runtime_capabilities_for_paths(
            p.agent,
            Some(p.auth_kind),
            None,
            &state.config.data_dir,
            &state.config.user_home,
        );
        if let Some(rt) = p.runtime_settings.as_mut() {
            strip_unsupported_runtime_settings(rt, &storage_caps);
        }
        entries.push(ProfileListEntry {
            summary: p,
            runtime_capabilities: Some(caps),
        });
    }
    Ok(Json(entries))
}

/// Stage 166 (M2-4 / M3-2): 严格只读扫描 `~/.omp/agent/` 中的 `auth.json` 与
/// `models.yml` / `models.yaml`，在内存中计算 API Key 的 SHA-256 指纹并立即丢弃明文。
/// 绝不向 `omp_dir` 写入任何字节，绝不返回明文或掩码。
pub(crate) fn collect_omp_provider_fingerprints(
    omp_dir: &FsPath,
) -> HashMap<String, String> {
    use sha2::{Digest, Sha256};

    fn sha256_trimmed(raw: &str) -> Option<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('$') {
            return None;
        }
        let digest = Sha256::digest(trimmed.as_bytes());
        let mut out = String::with_capacity(64);
        for byte in digest {
            use std::fmt::Write;
            let _ = write!(&mut out, "{byte:02x}");
        }
        Some(out)
    }

    let mut out: HashMap<String, String> = HashMap::new();

    // 1) auth.json (JSON map: provider -> { type, key | apiKey | api_key })
    let auth_path = omp_dir.join("auth.json");
    if let Ok(text) = std::fs::read_to_string(&auth_path) {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) {
            if let Some(obj) = val.as_object() {
                for (pid, entry) in obj {
                    let pid = pid.trim();
                    if pid.is_empty() {
                        continue;
                    }
                    let auth_type = entry
                        .get("type")
                        .and_then(|v| v.as_str())
                        .map(|s| s.trim().to_ascii_lowercase())
                        .unwrap_or_default();
                    if auth_type == "oauth" || auth_type == "login" {
                        continue;
                    }
                    for key_field in ["key", "apiKey", "api_key", "token"] {
                        if let Some(secret) = entry.get(key_field).and_then(|v| v.as_str()) {
                            if let Some(fp) = sha256_trimmed(secret) {
                                out.insert(pid.to_string(), fp);
                                break;
                            }
                        }
                    }
                }
            }
        }
    }

    // 2) models.yml / models.yaml (simple YAML line scan under `providers:`)
    if let Ok(Some(text)) = read_omp_text_candidate(omp_dir, &["models.yml", "models.yaml"]) {
        let mut in_providers = false;
        let mut providers_indent: Option<usize> = None;
        let mut current_provider: Option<String> = None;
        let mut provider_indent: Option<usize> = None;
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let indent = line.len() - line.trim_start_matches(' ').len();
            if !in_providers {
                if trimmed == "providers:" {
                    in_providers = true;
                    providers_indent = Some(indent);
                }
                continue;
            }
            if let Some(p_ind) = providers_indent {
                if indent <= p_ind {
                    in_providers = false;
                    current_provider = None;
                    continue;
                }
            }
            if let Some(cur_ind) = provider_indent {
                if indent <= cur_ind {
                    current_provider = None;
                    provider_indent = None;
                }
            }
            if current_provider.is_none() {
                if let Some(key) = trimmed.strip_suffix(':') {
                    let k = key.trim().trim_matches('"').trim_matches('\'');
                    if !k.is_empty() {
                        current_provider = Some(k.to_string());
                        provider_indent = Some(indent);
                    }
                }
                continue;
            }
            if let Some(ref pid) = current_provider {
                if let Some((k, v)) = trimmed.split_once(':') {
                    let k = k.trim();
                    if matches!(k, "apiKey" | "api_key" | "key") {
                        let v = v.trim().trim_matches('"').trim_matches('\'');
                        if let Some(fp) = sha256_trimmed(v) {
                            out.entry(pid.clone()).or_insert(fp);
                        }
                    }
                }
            }
        }
    }

    out
}
