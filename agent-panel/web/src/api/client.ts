import type {
  AccountManifest,
  AccountManifestsResponse,
  ActivateProfileResponse,
  ActiveProjectsResponse,
  AgentKind,
  AntigravityAccountResponse,
  AntigravityLoginTerminalResponse,
  CreateAntigravityAccountRequest,
  CreateGitHubPatRequest,
  CreateZeroCopyAccountRequest,
  BackupRecord,
  CancelOAuthResponse,
  CompleteOAuthRequest,
  CreateProfileRequest,
  DeleteSessionTarget,
  DeleteSessionsResponse,
  DiscoveredSession,
  GlobalRuntimeSettingsResponse,
  HealthResponse,
  ImportLiveRequest,
  ImportOAuthProfileRequest,
  InstanceScreenResponse,
  InstanceView,
  LaunchInstanceRequest,
  LaunchAccountLoginTerminalResponse,
  OAuthSessionResponse,
  OmpProvidersResponse,
  OverviewResponse,
  PiAttachProfileResponse,
  PiDetachProfileResponse,
  ProfileCheckResult,
  ProfileDetail,
  ProfileRuntimeSettings,
  ProfileRuntimeSettingsResponse,
  ProfileSummary,
  RestartInstanceRequest,
  RestoreBackupResponse,
  ResumeSessionRequest,
  RuntimeModelOption,
  SendKeysRequest,
  SendTextRequest,
  StartGitHubDeviceFlowRequest,
  StartOAuthRequest,
  StartOAuthResponse,
  SubcliPoolEntry,
  SwitchInstanceProfileRequest,
  SystemEnginesResponse,
  TestEndpointRequest,
  TestEndpointResponse,
  FetchModelsResponse,
  GitHubAccountSummary,
  GitHubDeviceStartResponse,
  GitHubDeviceStatusResponse,
  UpdateProfileRequest,
  UpdateGitHubAccountRequest,
  ZeroCopyAccountResponse,
} from '../types/api';

const TOKEN_STORAGE_KEY = 'agent_panel_token';

export class ApiError extends Error {
  status: number;

  constructor(message: string, status: number) {
    super(message);
    this.name = 'ApiError';
    this.status = status;
  }
}

let unauthorizedHandler: (() => void) | null = null;
const cacheClearListeners = new Set<() => void>();

export function setUnauthorizedHandler(handler: (() => void) | null): void {
  unauthorizedHandler = handler;
}

export function registerCacheClearListener(listener: () => void): () => void {
  cacheClearListeners.add(listener);
  return () => {
    cacheClearListeners.delete(listener);
  };
}

export function clearApiCaches(): void {
  for (const listener of cacheClearListeners) {
    try {
      listener();
    } catch {
      // ignore listener errors
    }
  }
}

export function getStoredToken(): string {
  try {
    return localStorage.getItem(TOKEN_STORAGE_KEY) ?? '';
  } catch {
    return '';
  }
}

export function getStoredPanelToken(): string {
  return getStoredToken();
}

export function setStoredToken(token: string): void {
  try {
    const trimmed = token.trim();
    if (trimmed) {
      localStorage.setItem(TOKEN_STORAGE_KEY, trimmed);
    } else {
      localStorage.removeItem(TOKEN_STORAGE_KEY);
      clearApiCaches();
    }
  } catch {
    // ignore storage errors
  }
}

interface RequestOptions extends RequestInit {
  skipUnauthorizedHandler?: boolean;
}

export function getPanelBasePath(): string {
  if (typeof window === 'undefined') return '';
  return /^\/_panel(\/|$)/.test(window.location.pathname) ? '/_panel' : '';
}

async function request<T>(path: string, init: RequestOptions = {}): Promise<T> {
  const { skipUnauthorizedHandler, ...fetchInit } = init;
  const headers = new Headers(fetchInit.headers);
  const token = getStoredToken();
  if (token) {
    headers.set('Authorization', `Bearer ${token}`);
  }
  if (fetchInit.body !== undefined && !headers.has('Content-Type')) {
    headers.set('Content-Type', 'application/json');
  }

  const base = getPanelBasePath();
  const resolvedPath = base && path.startsWith('/') && !path.startsWith(`${base}/`) ? `${base}${path}` : path;
  const res = await fetch(resolvedPath, {
    ...fetchInit,
    headers,
  });

  if (res.status === 401 && !skipUnauthorizedHandler) {
    clearApiCaches();
    unauthorizedHandler?.();
  }

  const text = await res.text();
  let parsed: unknown = null;
  if (text) {
    try {
      parsed = JSON.parse(text);
    } catch {
      parsed = null;
    }
  }

  if (!res.ok) {
    const errMsg =
      parsed &&
      typeof parsed === 'object' &&
      'error' in parsed &&
      typeof (parsed as { error: unknown }).error === 'string'
        ? (parsed as { error: string }).error
        : `请求失败 (${res.status})`;
    throw new ApiError(errMsg, res.status);
  }

  return (parsed ?? {}) as T;
}

export const api = {
  // System & Health
  getHealth(): Promise<HealthResponse> {
    return request<HealthResponse>('/api/v1/health');
  },

  getSystemEngines(): Promise<SystemEnginesResponse> {
    return request<SystemEnginesResponse>('/api/v1/system/engines');
  },

  /** S2（037）：refresh=true 时请求 ?refresh=1 穿透后端 30s 缓存（仪表盘顶栏手动刷新用） */
  getOverview(options?: {
    skipUnauthorizedHandler?: boolean;
    refresh?: boolean;
  }): Promise<OverviewResponse> {
    const path =
      options?.refresh === true
        ? '/api/v1/system/overview?refresh=1'
        : '/api/v1/system/overview';
    return request<OverviewResponse>(path, {
      skipUnauthorizedHandler: options?.skipUnauthorizedHandler,
    });
  },

  getBackups(): Promise<BackupRecord[]> {
    return request<BackupRecord[]>('/api/v1/system/backups');
  },

  restoreBackup(id: string): Promise<RestoreBackupResponse> {
    return request<RestoreBackupResponse>(
      `/api/v1/system/backups/${encodeURIComponent(id)}/restore`,
      { method: 'POST' },
    );
  },

  // Profiles
  listProfiles(agent?: AgentKind | 'all'): Promise<ProfileSummary[]> {
    const query =
      agent && agent !== 'all' ? `?agent=${encodeURIComponent(agent)}` : '';
    return request<ProfileSummary[]>(`/api/v1/profiles${query}`);
  },

  getProfile(id: string): Promise<ProfileDetail> {
    return request<ProfileDetail>(`/api/v1/profiles/${encodeURIComponent(id)}`);
  },

  /** 090 S1：OMP 已录 API 只读汇总，用于分组展示（零密钥、零路径、零写入）。 */
  listOmpProviders(): Promise<OmpProvidersResponse> {
    return request<OmpProvidersResponse>('/api/v1/agents/omp/providers');
  },

  revealProfileKey(
    id: string,
  ): Promise<{ hasApiKey: boolean; apiKey: string | null }> {
    return request<{ hasApiKey: boolean; apiKey: string | null }>(
      `/api/v1/profiles/${encodeURIComponent(id)}/reveal-key`,
      { method: 'POST' },
    );
  },

  createProfile(payload: CreateProfileRequest): Promise<ProfileSummary> {
    return request<ProfileSummary>('/api/v1/profiles', {
      method: 'POST',
      body: JSON.stringify(payload),
    });
  },

  importLiveProfile(payload: ImportLiveRequest): Promise<ProfileSummary> {
    return request<ProfileSummary>('/api/v1/profiles/import-live', {
      method: 'POST',
      body: JSON.stringify(payload),
    });
  },

  importOAuthProfile(payload: ImportOAuthProfileRequest): Promise<ProfileSummary> {
    return request<ProfileSummary>('/api/v1/profiles/import-oauth', {
      method: 'POST',
      body: JSON.stringify(payload),
    });
  },

  updateProfile(id: string, payload: UpdateProfileRequest): Promise<ProfileSummary> {
    return request<ProfileSummary>(`/api/v1/profiles/${encodeURIComponent(id)}`, {
      method: 'PUT',
      body: JSON.stringify(payload),
    });
  },

  deleteProfile(id: string): Promise<{ deleted?: boolean; ok?: boolean }> {
    return request<{ deleted?: boolean; ok?: boolean }>(
      `/api/v1/profiles/${encodeURIComponent(id)}`,
      { method: 'DELETE' },
    );
  },

  activateProfile(id: string): Promise<ActivateProfileResponse> {
    return request<ActivateProfileResponse>(
      `/api/v1/profiles/${encodeURIComponent(id)}/activate`,
      { method: 'POST' },
    );
  },

  /** S2（048）：Pi 家族多厂商共存——把该卡密钥合并写入对应 agent 目录 auth.json
   *（不动其他厂商键；049 起后端按卡 agent 分派 Pi/OMP 目录，端点不变） */
  attachPiProfile(id: string): Promise<PiAttachProfileResponse> {
    return request<PiAttachProfileResponse>(
      `/api/v1/profiles/${encodeURIComponent(id)}/pi-attach`,
      { method: 'POST' },
    );
  },

  /** S2（048）：Pi 家族多厂商共存——从对应 agent 目录 auth.json 与 models.json 移除该卡 provider 键
   *（049 起后端按卡 agent 分派 Pi/OMP 目录，端点不变） */
  detachPiProfile(id: string): Promise<PiDetachProfileResponse> {
    return request<PiDetachProfileResponse>(
      `/api/v1/profiles/${encodeURIComponent(id)}/pi-detach`,
      { method: 'POST' },
    );
  },

  checkProfile(id: string): Promise<ProfileCheckResult> {
    return request<ProfileCheckResult>(
      `/api/v1/profiles/${encodeURIComponent(id)}/check`,
      { method: 'POST' },
    );
  },

  testEndpoint(payload: TestEndpointRequest): Promise<TestEndpointResponse> {
    return request<TestEndpointResponse>('/api/v1/profiles/test-endpoint', {
      method: 'POST',
      body: JSON.stringify(payload),
    });
  },

  fetchModels(payload: TestEndpointRequest): Promise<FetchModelsResponse> {
    return request<FetchModelsResponse>('/api/v1/profiles/fetch-models', {
      method: 'POST',
      body: JSON.stringify(payload),
    });
  },

  /** S2：读取该卡独立运行配置 + 该卡专属可用模型 + 能力矩阵（仅读写 CLI 运行参数文件） */
  getProfileRuntimeSettings(id: string): Promise<ProfileRuntimeSettingsResponse> {
    return request<ProfileRuntimeSettingsResponse>(
      `/api/v1/profiles/${encodeURIComponent(id)}/runtime-settings`,
    );
  },

  /** S2：保存该卡独立运行配置（PUT 全量覆盖 Option 语义：null = 清除回默认）；
   * 088/S9-B：线格式契约同后端 handler——返回更新后的 ProfileSummary（非 runtimeSettings）。 */
  updateProfileRuntimeSettings(
    id: string,
    settings: ProfileRuntimeSettings,
  ): Promise<ProfileSummary> {
    return request<ProfileSummary>(
      `/api/v1/profiles/${encodeURIComponent(id)}/runtime-settings`,
      {
        method: 'PUT',
        body: JSON.stringify(settings),
      },
    );
  },

  /** S3：后端拉模（POST /runtime-settings/refresh-models），返回该卡最新可用模型 + 来源 + 告警 */
  refreshProfileRuntimeModels(
    id: string,
  ): Promise<{
    models: RuntimeModelOption[];
    source: string;
    warning?: string | null;
    isFallback?: boolean | null;
    cachedAt?: string | null;
  }> {
    return request<{
      models: RuntimeModelOption[];
      source: string;
      warning?: string | null;
      isFallback?: boolean | null;
      cachedAt?: string | null;
    }>(
      `/api/v1/profiles/${encodeURIComponent(id)}/runtime-settings/refresh-models`,
      { method: 'POST' },
    );
  },

  /** 049：Pi 全局运行配置——读取全局配置 + 已接入厂商候选模型 + 能力矩阵
   *（未保存过全局配置时后端只读回显 settings.json，enabledModels 恒空不自动灌入）
   * 088（S2-B/D4）：OMP 退出配置体系，参数收窄为 'pi'。 */
  getGlobalRuntimeSettings(
    agent: 'pi',
  ): Promise<GlobalRuntimeSettingsResponse> {
    return request<GlobalRuntimeSettingsResponse>(
      `/api/v1/agents/${agent}/global-runtime-settings`,
    );
  },

  /** 049：Pi 全局运行配置——保存（PUT 全量覆盖 Option 语义；
   * enabledModels ≤ 10 超限后端返 400；只落全局 settings，绝不触碰 auth.json/models.json；
   * 后端返回与 GET 同形响应。088（S2-B/D4）：参数收窄为 'pi'。 */
  updateGlobalRuntimeSettings(
    agent: 'pi',
    settings: ProfileRuntimeSettings,
  ): Promise<GlobalRuntimeSettingsResponse> {
    return request<GlobalRuntimeSettingsResponse>(
      `/api/v1/agents/${agent}/global-runtime-settings`,
      {
        method: 'PUT',
        body: JSON.stringify(settings),
      },
    );
  },

  /** 049：Pi 全局运行配置——按当前已接入厂商刷新候选模型
   *（返回形状沿 refreshProfileRuntimeModels；零未接入厂商模型）
   * 088（S2-B/D4）：参数收窄为 'pi'。 */
  refreshGlobalRuntimeModels(
    agent: 'pi',
  ): Promise<{
    models: RuntimeModelOption[];
    source: string;
    warning?: string | null;
  }> {
    return request<{
      models: RuntimeModelOption[];
      source: string;
      warning?: string | null;
    }>(
      `/api/v1/agents/${agent}/global-runtime-settings/refresh-models`,
      { method: 'POST' },
    );
  },

  refreshProfileQuota(id: string): Promise<ProfileSummary> {
    return request<ProfileSummary>(
      `/api/v1/profiles/${encodeURIComponent(id)}/quota`,
      { method: 'POST' },
    );
  },

  refreshProfileToken(id: string): Promise<ProfileSummary> {
    return request<ProfileSummary>(
      `/api/v1/profiles/${encodeURIComponent(id)}/refresh-token`,
      { method: 'POST' },
    );
  },

  refreshAllQuotas(body?: {
    agent?: AgentKind;
    profileIds?: string[];
  }): Promise<ProfileSummary[]> {
    return request<ProfileSummary[]>('/api/v1/profiles/refresh-quotas', {
      method: 'POST',
      body: JSON.stringify(body ?? {}),
    });
  },

  // OAuth Login Sessions
  startOAuth(payload: StartOAuthRequest): Promise<StartOAuthResponse> {
    return request<StartOAuthResponse>('/api/v1/oauth/start', {
      method: 'POST',
      body: JSON.stringify(payload),
    });
  },

  getOAuthSession(sessionId: string): Promise<OAuthSessionResponse> {
    return request<OAuthSessionResponse>(
      `/api/v1/oauth/sessions/${encodeURIComponent(sessionId)}`,
    );
  },

  completeOAuth(
    sessionId: string,
    payload: CompleteOAuthRequest,
  ): Promise<ProfileSummary> {
    return request<ProfileSummary>(
      `/api/v1/oauth/sessions/${encodeURIComponent(sessionId)}/complete`,
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    );
  },

  cancelOAuth(sessionId: string): Promise<CancelOAuthResponse> {
    return request<CancelOAuthResponse>(
      `/api/v1/oauth/sessions/${encodeURIComponent(sessionId)}`,
      { method: 'DELETE' },
    );
  },

  // Antigravity 合规独立账号（S4·D-015 方案 A1：每账号独立 HOME + 原版 agy 登录）
  /** S4：创建 Antigravity 合规账号（host_default 绑定宿主 HOME / isolated 新建独立账号目录） */
  createAntigravityAccount(
    payload: CreateAntigravityAccountRequest,
  ): Promise<AntigravityAccountResponse> {
    return request<AntigravityAccountResponse>(
      '/api/v1/profiles/antigravity/accounts',
      { method: 'POST', body: JSON.stringify(payload) },
    );
  },

  /** S4：拉起原版 agy 登录终端（后端 CLI 未安装时返回 400） */
  launchAntigravityLoginTerminal(
    profileId: string,
  ): Promise<AntigravityLoginTerminalResponse> {
    return request<AntigravityLoginTerminalResponse>(
      `/api/v1/profiles/${encodeURIComponent(profileId)}/antigravity/login-terminal`,
      { method: 'POST' },
    );
  },

  // 五平台零拷贝独立账号（S4·060/D-017：antigravity/claude/codex/kimi/grok 统一固定目录 + 原版 CLI 登录）
  /** S4：创建零拷贝独立账号（host_default 绑定宿主默认目录 / isolated 新建副号目录，可选首次导入宿主登录态） */
  createZeroCopyAccount(
    payload: CreateZeroCopyAccountRequest,
  ): Promise<ZeroCopyAccountResponse> {
    return request<ZeroCopyAccountResponse>('/api/v1/profiles/accounts', {
      method: 'POST',
      body: JSON.stringify(payload),
    });
  },

  /** S4：按卡片固定目录拉起原版 CLI 交互登录终端（后端 CLI 未安装时返回 400）；
   * D-021（073）：传入 opts 时发送 JSON body { cleanHostApiRemnants }（host_default 登录前自动备份清理宿主旧第三方 API 残留），未传时保持无 body 完全向后兼容 */
  launchAccountLoginTerminal(
    profileId: string,
    opts?: { cleanHostApiRemnants?: boolean },
  ): Promise<LaunchAccountLoginTerminalResponse> {
    return request<LaunchAccountLoginTerminalResponse>(
      `/api/v1/profiles/${encodeURIComponent(profileId)}/login-terminal`,
      opts
        ? {
            method: 'POST',
            body: JSON.stringify({
              cleanHostApiRemnants: Boolean(opts.cleanHostApiRemnants),
            }),
          }
        : { method: 'POST' },
    );
  },

  /** S4：读取五家当前生效的账号目录清单及落盘文件路径（热更新 JSON 实时生效） */
  getAccountManifests(): Promise<AccountManifestsResponse> {
    return request<AccountManifestsResponse>('/api/v1/system/account-manifests');
  },

  /** S4：校验并原子热更新某家账号目录清单（落盘 <data_dir>/account-manifests/<agent>.json 即刻生效） */
  updateAccountManifest(
    agent: AgentKind,
    manifest: AccountManifest,
  ): Promise<{ ok?: boolean; manifest?: AccountManifest }> {
    return request<{ ok?: boolean; manifest?: AccountManifest }>(
      `/api/v1/system/account-manifests/${encodeURIComponent(agent)}`,
      { method: 'PUT', body: JSON.stringify(manifest) },
    );
  },

  // Instances & Sessions
  listSessions(agent?: AgentKind | 'all', limit = 50): Promise<DiscoveredSession[]> {
    const agentParam =
      agent && agent !== 'all' ? `&agent=${encodeURIComponent(agent)}` : '';
    return request<DiscoveredSession[]>(
      `/api/v1/sessions?limit=${limit}${agentParam}`,
    );
  },

  listInstances(onlyManaged: boolean): Promise<InstanceView[]> {
    return request<InstanceView[]>(
      `/api/v1/instances?onlyManaged=${onlyManaged ? 'true' : 'false'}`,
    );
  },

  /** D2/D3（D-034 第 6 点）：只读 subcli 子代理池（无 server / 无 session 时后端返回空数组） */
  listSubcliPool(): Promise<SubcliPoolEntry[]> {
    return request<SubcliPoolEntry[]>('/api/v1/instances/subclis');
  },

  launchInstance(payload: LaunchInstanceRequest): Promise<InstanceView> {
    return request<InstanceView>('/api/v1/instances/launch', {
      method: 'POST',
      body: JSON.stringify(payload),
    });
  },

  resumeSession(payload: ResumeSessionRequest): Promise<InstanceView> {
    return request<InstanceView>('/api/v1/instances/resume', {
      method: 'POST',
      body: JSON.stringify(payload),
    });
  },

  switchInstanceProfile(
    target: string,
    payload: SwitchInstanceProfileRequest,
  ): Promise<InstanceView> {
    return request<InstanceView>(
      `/api/v1/instances/${encodeURIComponent(target)}/switch-profile`,
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    );
  },

  restartInstance(
    target: string,
    payload: RestartInstanceRequest = {},
  ): Promise<InstanceView> {
    return request<InstanceView>(
      `/api/v1/instances/${encodeURIComponent(target)}/restart`,
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    );
  },

  getInstanceScreen(target: string, lines = 200): Promise<InstanceScreenResponse> {
    return request<InstanceScreenResponse>(
      `/api/v1/instances/${encodeURIComponent(target)}/screen?lines=${lines}`,
    );
  },

  sendInstanceText(target: string, payload: SendTextRequest): Promise<{ ok?: boolean }> {
    return request<{ ok?: boolean }>(
      `/api/v1/instances/${encodeURIComponent(target)}/send`,
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    );
  },

  sendInstanceKeys(target: string, payload: SendKeysRequest): Promise<{ ok?: boolean }> {
    return request<{ ok?: boolean }>(
      `/api/v1/instances/${encodeURIComponent(target)}/keys`,
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    );
  },

  interruptInstance(target: string): Promise<{ ok: boolean }> {
    return request<{ ok: boolean }>(
      `/api/v1/instances/${encodeURIComponent(target)}/interrupt`,
      { method: 'POST' },
    );
  },

  killInstance(
    target: string,
    options?: { force?: boolean },
  ): Promise<{ ok: boolean }> {
    const qs = options?.force ? '?force=true' : '';
    return request<{ ok: boolean }>(
      `/api/v1/instances/${encodeURIComponent(target)}/kill${qs}`,
      { method: 'POST' },
    );
  },

  deleteInstance(
    target: string,
    cleanupDir = true,
  ): Promise<{ deleted?: boolean; target?: string; cleanedDir?: boolean }> {
    return request<{ deleted?: boolean; target?: string; cleanedDir?: boolean }>(
      `/api/v1/instances/${encodeURIComponent(target)}?cleanupDir=${cleanupDir ? 'true' : 'false'}`,
      { method: 'DELETE' },
    );
  },

  deleteSessions(items: DeleteSessionTarget[]): Promise<DeleteSessionsResponse> {
    return request<DeleteSessionsResponse>('/api/v1/sessions/delete', {
      method: 'POST',
      body: JSON.stringify({ items }),
    });
  },

  // ── 065/S3（I-048）：GitHub 独立非 Agent 鉴权（9 端点，与 S2 api/github.rs 路由 1:1 对齐；
  // 物理隔离红线：绝不进入 profiles / instances / rotate-capabilities；响应零明文 token）──

  /** GET /api/v1/github/accounts：GitHub 账号列表（脱敏 tokenHint，零明文 token） */
  listGitHubAccounts(): Promise<GitHubAccountSummary[]> {
    return request<GitHubAccountSummary[]>('/api/v1/github/accounts');
  },

  /** POST /api/v1/github/accounts：PAT 直录（后端 GET /user 验活入库） */
  createGitHubAccount(
    payload: CreateGitHubPatRequest,
  ): Promise<GitHubAccountSummary> {
    return request<GitHubAccountSummary>('/api/v1/github/accounts', {
      method: 'POST',
      body: JSON.stringify(payload),
    });
  },

  /** PUT /api/v1/github/accounts/{id}：更新 label / Git 署名 / 可选替换 token */
  updateGitHubAccount(
    id: string,
    payload: UpdateGitHubAccountRequest,
  ): Promise<GitHubAccountSummary> {
    return request<GitHubAccountSummary>(
      `/api/v1/github/accounts/${encodeURIComponent(id)}`,
      {
        method: 'PUT',
        body: JSON.stringify(payload),
      },
    );
  },

  /** DELETE /api/v1/github/accounts/{id}：删除（删当前激活号后端自动清 git-credentials） */
  deleteGitHubAccount(id: string): Promise<{ deleted?: boolean }> {
    return request<{ deleted?: boolean }>(
      `/api/v1/github/accounts/${encodeURIComponent(id)}`,
      { method: 'DELETE' },
    );
  },

  /** POST /api/v1/github/accounts/{id}/activate：一键激活（后端 0o600 原子写 git-credentials +
   * 精准限定 credential.https://github.com.helper，零 gh CLI 强依赖） */
  activateGitHubAccount(id: string): Promise<GitHubAccountSummary> {
    return request<GitHubAccountSummary>(
      `/api/v1/github/accounts/${encodeURIComponent(id)}/activate`,
      { method: 'POST' },
    );
  },

  /** POST /api/v1/github/accounts/{id}/verify：按需验活刷新 login/scopes/状态 */
  verifyGitHubAccount(id: string): Promise<GitHubAccountSummary> {
    return request<GitHubAccountSummary>(
      `/api/v1/github/accounts/${encodeURIComponent(id)}/verify`,
      { method: 'POST' },
    );
  },

  /** POST /api/v1/github/oauth/start：RFC 8628 Device Flow 启动（独立 client_id，与 Copilot 物理分离） */
  startGitHubDeviceFlow(
    payload: StartGitHubDeviceFlowRequest,
  ): Promise<GitHubDeviceStartResponse> {
    return request<GitHubDeviceStartResponse>('/api/v1/github/oauth/start', {
      method: 'POST',
      body: JSON.stringify(payload),
    });
  },

  /** GET /api/v1/github/oauth/{session_id}/status：查询换票状态（pending 时由前端受控递归
   * setTimeout 续轮询，弹窗关闭/卸载即清理，零 setInterval） */
  getGitHubDeviceFlowStatus(
    sessionId: string,
  ): Promise<GitHubDeviceStatusResponse> {
    return request<GitHubDeviceStatusResponse>(
      `/api/v1/github/oauth/${encodeURIComponent(sessionId)}/status`,
    );
  },

  /** DELETE /api/v1/github/oauth/{session_id}：取消设备码会话 */
  cancelGitHubDeviceFlow(sessionId: string): Promise<{ cancelled?: boolean }> {
    return request<{ cancelled?: boolean }>(
      `/api/v1/github/oauth/${encodeURIComponent(sessionId)}`,
      { method: 'DELETE' },
    );
  },

  /** I-139: 只读获取 CodingHub 活跃项目列表 */
  getActiveProjects(): Promise<ActiveProjectsResponse> {
    return request<ActiveProjectsResponse>('/api/v1/system/active-projects');
  },
};
