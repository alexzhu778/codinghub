export type AgentKind =
  | 'antigravity'
  | 'claude'
  | 'codex'
  | 'gemini'
  | 'copilot'
  | 'grok'
  | 'zcode'
  | 'kimi'
  | 'devin'
  | 'muse'
  | 'pi'
  | 'omp'
  | 'opencode';

export type AuthKind = 'live_snapshot' | 'oauth' | 'api_key';

export type OAuthMode = 'callback_url' | 'code_state' | 'device_code';

export type OAuthSessionStatus = 'pending' | 'completed' | 'failed';

export type CheckStatus = 'valid' | 'ok' | 'warning' | 'error';

export interface HealthResponse {
  status: string;
  version: string;
  herdrConnected: boolean;
  authEnabled?: boolean;
}

export interface CliStatus {
  name: string;
  binary: string;
  installed: boolean;
  path?: string | null;
}

export interface HerdrStatus {
  connected: boolean;
  socketPath: string;
  message?: string | null;
}

export interface OverviewCounts {
  profilesTotal: number;
  profilesByAgent: Record<string, number>;
  runningInstances: number;
  backupsTotal: number;
}

export interface ActiveDefaultInfo {
  profileId?: string | null;
  profileName?: string | null;
  detectedLive: boolean;
  summary: string;
}

export interface NetworkInfo {
  bindHost: string;
  port: number;
  allowedCidrs: string[];
  accessUrls: string[];
}

export interface OverviewResponse {
  version: string;
  dataDir: string;
  clis: CliStatus[];
  herdr: HerdrStatus;
  counts: OverviewCounts;
  activeDefaults: Record<AgentKind, ActiveDefaultInfo | null>;
  network?: NetworkInfo;
}

export interface BackupRecord {
  id: string;
  agent: AgentKind;
  reason: string;
  backupDir: string;
  files: string[];
  createdAt: string;
}

export interface RestoreBackupResponse {
  restored: boolean;
  backup: BackupRecord;
}

export interface QuotaWindow {
  id: string;
  label: string;
  group?: string | null;
  remainingPercent: number;
  resetAt?: string | null;
  detail?: string | null;
}

export interface QuotaSnapshot {
  supported: boolean;
  planTier?: string | null;
  accountEmail?: string | null;
  windows: QuotaWindow[];
  isForbidden?: boolean;
  error?: string | null;
  updatedAt: string;
}

export interface ProfileSummary {
  id: string;
  agent: AgentKind;
  name: string;
  authKind: AuthKind;
  baseUrl?: string | null;
  model?: string | null;
  credentialHint: string;
  tags: string[];
  notes?: string | null;
  isActiveDefault: boolean;
  /** Pi 多厂商共存（048）：该卡落盘的 Pi 原生/自定义 provider id（非 Pi 卡为 null/缺省） */
  piProviderId?: string | null;
  /** Pi 多厂商共存（048）：该卡密钥当前是否已合并写入 ~/.pi/agent/auth.json 生效（同 provider_id 至多 1 张为 true） */
  piLiveEnabled?: boolean | null;
  createdAt: string;
  updatedAt: string;
  lastCheckedAt?: string | null;
  lastCheckStatus?: CheckStatus | string | null;
  lastCheckMessage?: string | null;
  quota?: QuotaSnapshot | null;
  /** 每卡独立运行配置（S1 models.rs camelCase 线格式；未设置时为 null/缺省） */
  runtimeSettings?: ProfileRuntimeSettings | null;
  /** 074/S1+S2：内置宿主默认坑位卡（后端运行态派生标注；缺省/undefined = 非内置卡，旧手动 host_default 卡不置位） */
  isHostDefault?: boolean;
  /** 074/S1+S2：宿主默认目录旧第三方 API 残留文件清单（仅 isHostDefault 卡由后端只读派生填充，非空时前端给一键清理登录） */
  hostApiRemnants?: string[];
  /** 089/S4：由 GET /api/v1/profiles 附带的运行设置能力矩阵（仅读展示；缺省视同全支持以兼容单卡更新回包） */
  runtimeCapabilities?: AgentRuntimeCapabilities | null;
}

/** 每卡独立运行配置（后端 models.rs ProfileRuntimeSettings：Option → null，HashMap 缺省可空） */
export interface ProfileRuntimeSettings {
  defaultModel?: string | null;
  defaultThinkingLevel?: string | null;
  modelThinkingLevels?: Record<string, string>;
  subagentModel?: string | null;
  subagentThinkingLevel?: string | null;
  autoCompactEnabled?: boolean | null;
  autoCompactTriggerTokens?: number | null;
  autoCompactKeepRecentTokens?: number | null;
  modelCompactOverrides?: Record<string, number>;
  /** 088/C158：符号化 Compact 触发表达式（如 "15%" / "800K" / "0.5M"；agy / opencode 优先于 tokens） */
  autoCompactTriggerExpr?: string | null;
  /** 088/C158：逐模型 keepRecentTokens 覆盖（Pi `compaction.modelOverrides.<provider/id>.keepRecentTokens`） */
  modelKeepRecentOverrides?: Record<string, number>;
  /** 088/C158：Claude 内置子代理（Explore/Plan）是否纳入 Subagent 模型覆写；null/undefined = 默认开启 */
  subagentModelForce?: boolean | null;
  /** S3：本卡启用模型列表（api_key 的 pi/codex/opencode 卡保存时回写；claude 及官方鉴权卡恒为 null 不回写） */
  enabledModels?: RuntimeModelOption[] | null;
}

/** 该卡专属可选模型（后端 models.rs RuntimeModelOption） */
export interface RuntimeModelOption {
  id: string;
  name?: string | null;
  contextWindow?: number | null;
  reasoningLevels?: string[] | null;
}

/** 该卡 agent/auth 实际能生效的运行配置能力矩阵（后端 models.rs AgentRuntimeCapabilities） */
export interface AgentRuntimeCapabilities {
  supported: boolean;
  supportsDefaultModel: boolean;
  supportsGlobalThinking: boolean;
  supportsPerModelThinking: boolean;
  thinkingLevels: string[];
  perModelThinkingLevels: string[];
  supportsSubagentModel: boolean;
  supportsSubagentThinking: boolean;
  subagentThinkingLevels: string[];
  supportsAutoCompactToggle: boolean;
  supportsAutoCompactTrigger: boolean;
  supportsPerModelCompact: boolean;
  supportsKeepRecentTokens: boolean;
  minCompactTokens?: number | null;
  /** 088 S8：逐设置 partial 说明（键为 TOML 设置名，如 default_thinking / subagent_model） */
  settingNotes?: Record<string, string>;
  note?: string | null;
}

/** GET /api/v1/profiles/{id}/runtime-settings 响应（S2；providerId 为契约补充字段，可选以兼容当前线格式） */
export interface ProfileRuntimeSettingsResponse {
  runtimeSettings: ProfileRuntimeSettings;
  capabilities: AgentRuntimeCapabilities;
  availableModels: RuntimeModelOption[];
  providerId?: string | null;
  isFallback?: boolean | null;
  cachedAt?: string | null;
  staleModelWarning?: string | null;
  suggestedModels?: string[];
}

/** GET /api/v1/agents/{agent}/global-runtime-settings 响应（049：Pi 全局运行配置；
 * 088/D4：OMP 退出配置体系，agent 仅接受 'pi'；availableModels 仅含 activeProviders
 * 已接入厂商模型且全带 <provider>/<model> 前缀） */
export interface GlobalRuntimeSettingsResponse {
  runtimeSettings: ProfileRuntimeSettings;
  /** 全带 <provider_id>/<model_id> 前缀；无已接入厂商时为 [] */
  availableModels: RuntimeModelOption[];
  capabilities: AgentRuntimeCapabilities;
  /** 当前 <agent_dir>/auth.json 生效厂商 id 列表（空 = 未接入任何厂商） */
  activeProviders: string[];
  /** 已启用模型硬上限（后端恒 10） */
  maxEnabledModels: number;
}

export interface ProfileDetail extends ProfileSummary {
  hasApiKey: boolean;
  extraEnvKeys: string[];
  snapshotFiles: string[];
  providerOptions?: Record<string, string>;
}

export interface CreateProfileRequest {
  agent: AgentKind;
  name: string;
  authKind?: 'api_key';
  apiKey?: string;
  baseUrl?: string;
  model?: string;
  extraEnv?: Record<string, string>;
  providerOptions?: Record<string, string>;
  tags?: string[];
  notes?: string;
}

export interface ImportLiveRequest {
  agent: AgentKind;
  name: string;
  tags?: string[];
  notes?: string;
}

export interface UpdateProfileRequest {
  name?: string;
  apiKey?: string;
  clearApiKey?: boolean;
  baseUrl?: string;
  model?: string;
  extraEnv?: Record<string, string>;
  extraEnvPatch?: Record<string, string | null>;
  providerOptions?: Record<string, string>;
  tags?: string[];
  notes?: string;
}

export interface TestEndpointRequest {
  agent: AgentKind;
  baseUrl?: string;
  apiKey?: string;
  profileId?: string;
  providerOptions?: Record<string, string>;
  /** 覆盖拉模探测 URL（后端 camelCase：models_url_override） */
  modelsUrlOverride?: string;
}

export interface TestEndpointResponse {
  ok: boolean;
  statusCode?: number | null;
  latencyMs: number;
  endpointUrl: string;
  message: string;
  modelsSample: string[];
  models?: string[];
}

export interface FetchedModelDetail {
  id: string;
  name?: string;
  reasoning?: boolean;
  input?: string[];
  contextWindow?: number;
  maxTokens?: number;
  /** 支持的思考等级清单（上游 supported_reasoning_levels，后端 models.rs camelCase 线上） */
  reasoningLevels?: string[];
  /** 上游声明默认思考等级 */
  defaultReasoningLevel?: string;
}

export interface FetchModelsResponse {
  ok: boolean;
  statusCode?: number | null;
  latencyMs: number;
  endpointUrl: string;
  message: string;
  models: string[];
  modelDetails?: FetchedModelDetail[];
}

/** Pi 七档思考等级键（三态映射：值 / null 不可用 / 缺省跟随默认） */
export type ThinkingLevelKey =
  | 'off'
  | 'minimal'
  | 'low'
  | 'medium'
  | 'high'
  | 'xhigh'
  | 'max';

/** Pi 模型级 compat 常用开关（透传 pi models.json 模型 compat 节点） */
export interface PiModelCompat {
  thinkingFormat?: 'zai' | 'deepseek' | 'openai' | 'anthropic' | 'google';
  supportsReasoningEffort?: boolean;
  supportsStore?: boolean;
  supportsStrictMode?: boolean;
  maxTokensField?: string;
  reasoningContentField?: string;
  zaiToolStream?: boolean;
  /** DeepSeek/Kimi 官方端点行为：assistant 消息必须携带 reasoning_content 才合法 */
  requiresReasoningContentOnAssistantMessages?: boolean;
  /** Kimi 官方内置目录（048）：会话中段 system 消息是否原位保留（关闭则折叠为首条） */
  supportsMidConvoSystemMessages?: boolean;
  /** Kimi 官方内置目录（048）：会话中段工具追加是否就地声明（关闭则重建顶层工具列表） */
  supportsMidConvoToolAdditions?: boolean;
}

/** Pi / OpenCode / Kimi / Copilot 逐模型能力配置（providerOptions JSON 数组项） */
export interface PiModelConfig {
  id: string;
  name?: string;
  reasoning?: boolean;
  input?: string[];
  contextWindow?: number;
  maxTokens?: number;
  /** 严禁写入空对象：仅在非空映射时序列化 */
  thinkingLevelMap?: Partial<Record<ThinkingLevelKey, string | null>>;
  compat?: PiModelCompat;
  cost?: {
    input?: number;
    output?: number;
    cacheRead?: number;
    cacheWrite?: number;
  };
  /** Pi 内置 provider：继承官方内置目录，不覆写 models.json */
  builtinInherit?: boolean;
}

/** Codex 思考档位（与后端 codex.rs / cc-switch codex_config.rs 8 档规范顺序一致） */
export const CODEX_REASONING_LEVELS = [
  'none',
  'minimal',
  'low',
  'medium',
  'high',
  'xhigh',
  'max',
  'ultra',
] as const;

export type CodexReasoningLevel = (typeof CODEX_REASONING_LEVELS)[number];

/** codexModelConfigs JSON 数组项（后端 codex.rs 解析后生成 ~/.codex/agent-panel-model-catalog.json） */
export interface CodexCatalogModelConfig {
  id: string;
  displayName?: string;
  contextWindow?: number;
  input?: string[];
  reasoningLevels?: string[];
  defaultReasoningLevel?: string;
  supportsParallelToolCalls?: boolean;
}

export interface ActivateProfileResponse {
  activated: boolean;
  backupId: string;
  profile: ProfileSummary;
}

/** POST /profiles/{id}/pi-attach 响应（048：Pi 多厂商共存接入；键为后端 camelCase 序列化） */
export interface PiAttachProfileResponse {
  attached: boolean;
  backupId: string;
  profile: ProfileSummary;
}

/** POST /profiles/{id}/pi-detach 响应（048：Pi 多厂商共存移出；仅删本卡 provider 键） */
export interface PiDetachProfileResponse {
  detached: boolean;
  backupId: string | null;
  profile: ProfileSummary;
}

export interface ProfileCheckResult {
  ok: boolean;
  status: CheckStatus;
  message: string;
  details?: unknown;
  checkedAt: string;
}

export interface InstanceView {
  name: string;
  address: string;
  agent?: AgentKind | string | null;
  profileId?: string | null;
  profileName?: string | null;
  sessionId?: string | null;
  managedByPanel: boolean;
  cwd?: string | null;
  state?: string | null;
  status: string;
  turn?: number | null;
  attachCommand: string;
  labels?: Record<string, string>;
  profileDir?: string | null;
  createdAt?: string | null;
  reusedShell?: boolean | null;
  lifecycle?: 'rotating' | 'rotating_blocked' | string | null;
}

export interface DiscoveredSession {
  agent: AgentKind;
  sessionId: string;
  title: string;
  cwd: string;
  updatedAt: string;
  stepCount?: number | null;
  runningInstanceName?: string | null;
  runningInstanceAddress?: string | null;
  projectActive?: boolean;
  lifecycle?: 'rotating' | 'rotating_blocked' | string | null;
  profileId?: string | null;
  profileName?: string | null;
}

export interface LaunchInstanceRequest {
  agent: AgentKind;
  profileId?: string;
  name: string;
  cwd: string;
  fullAccess?: boolean;
  extraArgs?: string[];
  initialPrompt?: string;
}

/** 090 S1：OMP 已录 API 只读条目（后端绝不返回密钥或宿主绝对路径）。 */
export interface OmpProviderEntry {
  providerId: string;
  displayName: string;
  authType: 'api_key' | 'oauth' | string;
  sources: Array<'agent_db' | 'models_yml' | 'auth_json' | string>;
  baseUrl?: string | null;
  api?: string | null;
  disabled: boolean;
  configuredModels: string[];
}

export interface OmpConfigSummary {
  defaultModel?: string | null;
  modelRoles: Record<string, string>;
  enabledModels: string[];
}

export interface OmpProvidersResponse {
  providers: OmpProviderEntry[];
  configSummary: OmpConfigSummary;
  warning?: string | null;
}

export interface EngineLaunchMeta {
  binary: string;
  fullAccessFlags: string[];
  fullAccessHint: string;
  supportsResume: boolean;
}

export interface SystemEnginesResponse {
  engines: Partial<Record<AgentKind, EngineLaunchMeta>>;
}

export interface ResumeSessionRequest {
  agent: AgentKind;
  sessionId: string;
  profileId?: string;
  cwd: string;
  name?: string;
  fullAccess?: boolean;
  extraArgs?: string[];
  initialPrompt?: string;
}

export interface SwitchInstanceProfileRequest {
  profileId: string;
  sessionId?: string;
  fullAccess?: boolean;
}

export interface RestartInstanceRequest {
  sessionId?: string;
  fullAccess?: boolean;
}

export interface InstanceScreenResponse {
  target: string;
  text: string;
  status: string;
}

export interface SendTextRequest {
  text: string;
}

export interface SendKeysRequest {
  keys: string[];
}

export interface StartOAuthRequest {
  agent: AgentKind;
  name?: string;
  tags?: string[];
  notes?: string;
}

export interface StartOAuthResponse {
  sessionId: string;
  agent: AgentKind;
  authUrl: string;
  redirectUri: string;
  mode: OAuthMode;
  instructions: string;
  expiresAt: string;
}

export interface OAuthSessionResponse {
  sessionId: string;
  agent: AgentKind;
  status: OAuthSessionStatus;
  error?: string | null;
  profile?: ProfileSummary | null;
}

export interface CompleteOAuthRequest {
  callbackInput: string;
  name?: string;
  tags?: string[];
  notes?: string;
}

export interface CancelOAuthResponse {
  cancelled: boolean;
}

/** S4（D-015 方案 A1）：Antigravity 合规账号模式 —— host_default 绑定宿主 HOME 默认账号；isolated 新建独立账号目录（副号） */
export type AntigravityAccountMode = 'host_default' | 'isolated';

/** S4：POST /api/v1/profiles/antigravity/accounts 请求体（S2 models.rs camelCase 线格式） */
export interface CreateAntigravityAccountRequest {
  name: string;
  mode: AntigravityAccountMode;
  tags?: string[];
  notes?: string;
}

/** S4：POST /api/v1/profiles/antigravity/accounts 响应（S2 并行施工：除 profile 外字段容错 undefined） */
export interface AntigravityAccountResponse {
  profile: ProfileSummary;
  /** 账号 HOME 目录（副号为独立目录，主号为宿主 HOME） */
  accountHome?: string | null;
  /** 原版 agy 登录命令（一键复制即可在任意终端完成官方登录） */
  loginCommand?: string | null;
  /** 是否宿主默认账号（缺省按请求 mode 判定） */
  isHostDefault?: boolean;
}

/** S4：POST /api/v1/profiles/{id}/antigravity/login-terminal 响应（CLI 未安装 → 400；字段容错 undefined） */
export interface AntigravityLoginTerminalResponse {
  /** 拉起的原版 agy 登录终端地址 */
  terminal?: string | null;
  /** 终端内执行的原版 agy 登录命令 */
  loginCommand?: string | null;
}

/** S4（060/D-017）：五平台零拷贝账号目录模式 —— host_default 绑定宿主默认目录；isolated 新建独立副号目录 */
export type ZeroCopyAccountMode = 'host_default' | 'isolated';

/** S4：POST /api/v1/profiles/accounts 请求体（D-017 零拷贝独立账号；camelCase 线格式） */
export interface CreateZeroCopyAccountRequest {
  agent: AgentKind;
  name: string;
  mode: ZeroCopyAccountMode;
  /** 首次收编：把宿主已有登录态导入独立副号目录（仅 isolated 模式有意义） */
  importHostCredentials?: boolean;
  /** D-021（073）：host_default 时可选请求后端先备份并清理宿主旧第三方 API 残留（缺省零触碰宿主目录） */
  cleanHostApiRemnants?: boolean;
  tags?: string[];
  notes?: string;
}

/** S4：POST /api/v1/profiles/accounts 响应（S3 后端并行施工：除 profile 外字段容错 undefined） */
export interface ZeroCopyAccountResponse {
  profile: ProfileSummary;
  /** 零拷贝账号配置目录（即 CLAUDE_CONFIG_DIR / CODEX_HOME / KIMI_CODE_HOME / GROK_HOME 值；宿主默认时为宿主默认目录） */
  accountDir?: string | null;
  /** 账号 HOME（仅 antigravity 语义；其余平台可缺省） */
  accountHome?: string | null;
  /** 原版 CLI 登录命令（一键复制即可在任意终端完成官方登录） */
  loginCommand?: string | null;
  /** 是否宿主默认账号（缺省按请求 mode 判定） */
  isHostDefault?: boolean;
  /** D-021（073）：创建后检测到的宿主默认目录旧第三方 API 残留文件名（isolated 恒为空数组；后端未返回时容错 undefined） */
  hostApiRemnants?: string[];
}

/** S4：POST /api/v1/profiles/{id}/login-terminal 响应（通用版；CLI 未安装 → 400；字段容错 undefined） */
export interface LaunchAccountLoginTerminalResponse {
  /** 拉起的原版 CLI 登录终端地址 */
  terminal?: string | null;
  /** 终端内执行的原版 CLI 登录命令 */
  loginCommand?: string | null;
  /** D-021（073）：本次启动前实际备份并清理的宿主旧第三方 API 残留文件名（未清理时为空数组/缺省） */
  cleanedHostApiRemnants?: string[];
  /** D-021（073）：清理前落盘备份的记录 id（无清理时为 null/缺省） */
  backupId?: string | null;
}

/** S4：GET/PUT /api/v1/system/account-manifests[/{agent}] 清单条目（account_dirs.rs AccountManifest camelCase 线格式） */
export interface AccountManifest {
  version: number;
  agent: string;
  cliBinary: string;
  envVar: string;
  bypassEnvVar: string;
  hostDirRel: string;
  fallbackHostDirRels?: string[];
  homeIsAccountRoot?: boolean;
  isolated: string[];
  shared: string[];
  seedOnceFromHost: string[];
  sanitizeJsonStripKeys?: Record<string, string[]>;
  protectTokens: string[];
}

/** S4：GET /api/v1/system/account-manifests 响应（五家当前生效清单 + 各自落盘文件路径） */
export interface AccountManifestsResponse {
  manifests: AccountManifest[];
  /** agent → <data_dir>/account-manifests/<agent>.json 文件路径（后端未返回时容错为空对象） */
  files?: Record<string, string>;
}

/**
 * D2/D3（D-034 第 6 点）：GET /api/v1/instances/subclis 的只读子代理池条目。
 * 字段与后端 `SubcliPoolEntry` 的 camelCase 线格式一一对应；meta 缺失时除 tmux
 * 字段外均为 null，`metaFound=false` 表示该 pane 未关联到任务 meta。
 */
export interface SubcliPoolEntry {
  session: string;
  window: string;
  paneId: string;
  panePid: number;
  paneDead: boolean;
  /** tmux `@codinghub_job` 标签原值；无标签时为空字符串。 */
  job: string;
  metaFound: boolean;
  projectDir: string | null;
  projectName: string | null;
  subcli: string | null;
  parentName: string | null;
  parentTerm: string | null;
  parentNativeId: string | null;
  cli: string | null;
  model: string | null;
  effort: string | null;
  role: string | null;
  status: string | null;
  title: string | null;
  startedAt: string | null;
  attempts: number | null;
  reviewResumes: number | null;
}

export interface ImportOAuthProfileRequest {
  agent: AgentKind;
  name?: string;
  rawJson?: string;
  refreshToken?: string;
  tags?: string[];
  notes?: string;
}

export interface DeleteSessionTarget {
  agent: AgentKind;
  sessionId: string;
}

export interface DeleteSessionsRequest {
  items: DeleteSessionTarget[];
}

export interface DeleteSessionItemResult {
  agent: AgentKind;
  sessionId: string;
  deleted: boolean;
  removedCount: number;
  skippedRunning: boolean;
  error?: string | null;
}

export interface DeleteSessionsResponse {
  deletedCount: number;
  failedCount: number;
  skippedRunningCount: number;
  results: DeleteSessionItemResult[];
}

// ── 065/S3（I-048）：独立非 Agent「GitHub 鉴权」账号（I-048 物理隔离红线：GitHub 账号不是 AI Agent，
// 绝不进入 AgentKind / AGENT_ORDER / profiles / instances；与 Copilot OAuth 物理隔离）──────────
// 线格式与 S2 github_auth.rs 响应结构体（#[serde(rename_all = "camelCase")]）逐字段 1:1；
// 所有类型绝不含明文 token 字段（仅脱敏 tokenHint）。

/** S2 db.rs github_accounts.auth_kind：PAT 直录验活 / RFC 8628 Device Flow 换票 */
export type GitHubAccountAuthKind = 'pat' | 'device_flow';

/** S2 GET/POST/PUT /api/v1/github/accounts* 响应行（github_auth.rs GitHubAccountSummary camelCase 线格式） */
export interface GitHubAccountSummary {
  id: string;
  label: string;
  login: string;
  displayName?: string | null;
  email?: string | null;
  authKind: GitHubAccountAuthKind | string;
  /** 验活时从 x-oauth-scopes 响应头解析的权限 scopes（逗号分隔 trim 去空） */
  scopes: string[];
  /** 脱敏 token 摘要（长度 >= 10：前 4 + ... + 后 4，其余 ***；绝无明文） */
  tokenHint: string;
  gitUserName?: string | null;
  gitUserEmail?: string | null;
  isActive: boolean;
  createdAt: string;
  updatedAt: string;
  lastVerifiedAt?: string | null;
  lastError?: string | null;
}

/** S2 POST /api/v1/github/accounts 请求体（PAT 直录 + 后端 GET /user 验活入库） */
export interface CreateGitHubPatRequest {
  label: string;
  token: string;
  gitUserName?: string;
  gitUserEmail?: string;
}

/** S2 PUT /api/v1/github/accounts/{id} 请求体（更新 label / Git 署名 / 可选替换 token） */
export interface UpdateGitHubAccountRequest {
  label?: string;
  gitUserName?: string;
  gitUserEmail?: string;
  token?: string;
}

/** S2 POST /api/v1/github/oauth/start 请求体（RFC 8628 Device Flow 启动；独立 client_id，与 Copilot 分离） */
export interface StartGitHubDeviceFlowRequest {
  label: string;
  gitUserName?: string;
  gitUserEmail?: string;
}

/** S2 POST /api/v1/github/oauth/start 响应（github_auth.rs GitHubDeviceStartResponse camelCase 线格式） */
export interface GitHubDeviceStartResponse {
  sessionId: string;
  userCode: string;
  verificationUri: string;
  /** 设备码有效期（秒） */
  expiresIn: number;
  /** 轮询间隔（秒）——前端按此受控递归 setTimeout 轮询，零 setInterval */
  interval: number;
}

/** S2 GET /api/v1/github/oauth/{session_id}/status 响应（GitHubDeviceStatusResponse camelCase 线格式） */
export interface GitHubDeviceStatusResponse {
  status: 'pending' | 'completed' | 'failed' | 'expired';
  account?: GitHubAccountSummary | null;
  error?: string | null;
}

/** I-139 GET /api/v1/system/active-projects 响应 */
export interface ActiveProjectEntry {
  path: string;
  name?: string | null;
  mode?: string | null;
}

export interface ActiveProjectsResponse {
  projects: ActiveProjectEntry[];
}
