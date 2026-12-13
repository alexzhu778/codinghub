/**
 * GitHub 账号读写接口（`/_panel/api/v1/github`，与 agent-panel 后端
 * `agent-panel/src/api/github.rs` + `github_auth.rs` 1:1 对齐）：
 * GET    /_panel/api/v1/github/accounts                          列表
 * POST   /_panel/api/v1/github/accounts                          PAT 直录验活入库
 * PUT    /_panel/api/v1/github/accounts/{id}                     编辑（token 留空/缺省 = 不更换）
 * DELETE /_panel/api/v1/github/accounts/{id}                     删除
 * POST   /_panel/api/v1/github/accounts/{id}/activate            设为当前
 * POST   /_panel/api/v1/github/accounts/{id}/verify              重新验证
 * POST   /_panel/api/v1/github/oauth/start                       设备码登录发起
 * GET    /_panel/api/v1/github/oauth/{sessionId}/status          设备码状态轮询
 * DELETE /_panel/api/v1/github/oauth/{sessionId}                 取消设备码会话
 *
 * 响应字段以 serde camelCase 为准（`sessionId` / `userCode` / `verificationUri` /
 * `expiresIn` / `interval`；状态 `pending` | `completed` | `failed` | `expired`）。
 * 归一化同时容错 snake_case 与个别别名，绝不把明文 token 带进列表视图。
 */

export interface GitHubAccountSummary {
  id: string;
  label: string;
  login: string;
  displayName: string | null;
  email: string | null;
  authKind: string;
  scopes: string[];
  tokenHint: string;
  gitUserName: string | null;
  gitUserEmail: string | null;
  isActive: boolean;
  createdAt: string;
  updatedAt: string;
  lastVerifiedAt: string | null;
  lastError: string | null;
}

export interface CreateGitHubPatInput {
  token: string;
  label?: string;
  gitUserName?: string;
  gitUserEmail?: string;
}

export interface UpdateGitHubAccountInput {
  label?: string;
  gitUserName?: string;
  gitUserEmail?: string;
  token?: string;
}

export interface StartGitHubDeviceFlowInput {
  label?: string;
  gitUserName?: string;
  gitUserEmail?: string;
}

export interface GitHubDeviceStartResponse {
  sessionId: string;
  userCode: string;
  verificationUri: string;
  expiresIn: number;
  interval: number;
}

export interface GitHubDeviceStatusResponse {
  status: string;
  account: GitHubAccountSummary | null;
  error: string | null;
}

export interface GitHubApiResult<T> {
  status: number;
  ok: boolean;
  body: T;
  error: string | null;
}

export const GITHUB_ACCOUNTS_URL = "/_panel/api/v1/github/accounts";
export const GITHUB_OAUTH_URL = "/_panel/api/v1/github/oauth";

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function stringOf(value: unknown): string {
  return typeof value === "string" ? value : value == null ? "" : String(value);
}

function nullableStringOf(value: unknown): string | null {
  if (typeof value !== "string") return null;
  return value === "" ? null : value;
}

function stringListOf(value: unknown): string[] {
  if (typeof value === "string") {
    return value.split(/[\s,]+/).map((item) => item.trim()).filter((item) => item !== "");
  }
  if (!Array.isArray(value)) return [];
  const out: string[] = [];
  for (const item of value) {
    const text = typeof item === "string" ? item : isRecord(item) ? stringOf(item.id || item.name) : "";
    if (text !== "" && !out.includes(text)) out.push(text);
  }
  return out;
}

function numberOf(value: unknown, fallback: number): number {
  return typeof value === "number" && Number.isFinite(value) ? value : fallback;
}

export function normalizeGitHubAccount(raw: unknown): GitHubAccountSummary | null {
  if (!isRecord(raw)) return null;
  const id = stringOf(raw.id).trim();
  if (id === "") return null;
  return {
    id,
    label: stringOf(raw.label),
    login: stringOf(raw.login),
    displayName: nullableStringOf(raw.displayName ?? raw.display_name),
    email: nullableStringOf(raw.email),
    authKind: stringOf(raw.authKind ?? raw.auth_kind),
    scopes: stringListOf(raw.scopes),
    tokenHint: stringOf(raw.tokenHint ?? raw.token_hint),
    gitUserName: nullableStringOf(raw.gitUserName ?? raw.git_user_name),
    gitUserEmail: nullableStringOf(raw.gitUserEmail ?? raw.git_user_email),
    isActive: raw.isActive === true || raw.is_active === true,
    createdAt: stringOf(raw.createdAt ?? raw.created_at),
    updatedAt: stringOf(raw.updatedAt ?? raw.updated_at),
    lastVerifiedAt: nullableStringOf(raw.lastVerifiedAt ?? raw.last_verified_at),
    lastError: nullableStringOf(raw.lastError ?? raw.last_error),
  };
}

export function normalizeGitHubDeviceStart(raw: unknown): GitHubDeviceStartResponse | null {
  if (!isRecord(raw)) return null;
  const sessionId = stringOf(raw.sessionId ?? raw.flowId ?? raw.session_id ?? raw.flow_id).trim();
  if (sessionId === "") return null;
  return {
    sessionId,
    userCode: stringOf(raw.userCode ?? raw.user_code),
    verificationUri: stringOf(raw.verificationUri ?? raw.verification_uri),
    expiresIn: numberOf(raw.expiresIn ?? raw.expires_in, 900),
    interval: numberOf(raw.interval, 5),
  };
}

export function normalizeGitHubDeviceStatus(raw: unknown): GitHubDeviceStatusResponse {
  if (!isRecord(raw)) return { status: "failed", account: null, error: null };
  return {
    status: stringOf(raw.status),
    account: normalizeGitHubAccount(raw.account),
    error: nullableStringOf(raw.error),
  };
}

async function parseJson(res: Response): Promise<unknown> {
  try {
    return await res.json();
  } catch {
    return null;
  }
}

function errorTextOf(body: unknown, status: number): string | null {
  if (isRecord(body)) {
    if (typeof body.error === "string" && body.error !== "") return body.error;
    if (typeof body.message === "string" && body.message !== "") return body.message;
    if (isRecord(body.detail) && typeof body.detail.message === "string" && body.detail.message !== "") {
      return body.detail.message;
    }
    if (typeof body.detail === "string" && body.detail !== "") return body.detail;
  }
  return `HTTP ${status}`;
}

async function requestJson<T>(
  fetchImpl: typeof fetch,
  url: string,
  init: RequestInit,
  normalize: (body: unknown) => T,
  fallback: T,
): Promise<GitHubApiResult<T>> {
  const res = await fetchImpl(url, { credentials: "same-origin", ...init });
  const body = await parseJson(res);
  if (!res.ok) {
    return { status: res.status, ok: false, body: fallback, error: errorTextOf(body, res.status) };
  }
  return { status: res.status, ok: true, body: normalize(body), error: null };
}

function jsonInit(method: string, input: unknown): RequestInit {
  return {
    method,
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(input),
  };
}

export async function listGitHubAccounts(
  fetchImpl: typeof fetch = fetch,
): Promise<GitHubApiResult<GitHubAccountSummary[]>> {
  return requestJson(
    fetchImpl,
    GITHUB_ACCOUNTS_URL,
    {},
    (body) => {
      const list = Array.isArray(body)
        ? body
        : isRecord(body)
          ? (body.accounts ?? body.items ?? body.data ?? [])
          : [];
      if (!Array.isArray(list)) return [];
      return list
        .map((item) => normalizeGitHubAccount(item))
        .filter((item): item is GitHubAccountSummary => item !== null);
    },
    [],
  );
}

export async function createGitHubAccount(
  input: CreateGitHubPatInput,
  fetchImpl: typeof fetch = fetch,
): Promise<GitHubApiResult<GitHubAccountSummary | null>> {
  return requestJson(
    fetchImpl,
    GITHUB_ACCOUNTS_URL,
    jsonInit("POST", input),
    (body) => normalizeGitHubAccount(body),
    null,
  );
}

export async function updateGitHubAccount(
  id: string,
  input: UpdateGitHubAccountInput,
  fetchImpl: typeof fetch = fetch,
): Promise<GitHubApiResult<GitHubAccountSummary | null>> {
  return requestJson(
    fetchImpl,
    `${GITHUB_ACCOUNTS_URL}/${encodeURIComponent(id)}`,
    jsonInit("PUT", input),
    (body) => normalizeGitHubAccount(body),
    null,
  );
}

export async function deleteGitHubAccount(
  id: string,
  fetchImpl: typeof fetch = fetch,
): Promise<GitHubApiResult<Record<string, unknown>>> {
  return requestJson(
    fetchImpl,
    `${GITHUB_ACCOUNTS_URL}/${encodeURIComponent(id)}`,
    { method: "DELETE" },
    (body) => (isRecord(body) ? body : {}),
    {},
  );
}

export async function activateGitHubAccount(
  id: string,
  fetchImpl: typeof fetch = fetch,
): Promise<GitHubApiResult<GitHubAccountSummary | null>> {
  return requestJson(
    fetchImpl,
    `${GITHUB_ACCOUNTS_URL}/${encodeURIComponent(id)}/activate`,
    { method: "POST" },
    (body) => normalizeGitHubAccount(body),
    null,
  );
}

export async function verifyGitHubAccount(
  id: string,
  fetchImpl: typeof fetch = fetch,
): Promise<GitHubApiResult<GitHubAccountSummary | null>> {
  return requestJson(
    fetchImpl,
    `${GITHUB_ACCOUNTS_URL}/${encodeURIComponent(id)}/verify`,
    { method: "POST" },
    (body) => normalizeGitHubAccount(body),
    null,
  );
}

export async function startGitHubDeviceFlow(
  input: StartGitHubDeviceFlowInput,
  fetchImpl: typeof fetch = fetch,
): Promise<GitHubApiResult<GitHubDeviceStartResponse | null>> {
  return requestJson(
    fetchImpl,
    `${GITHUB_OAUTH_URL}/start`,
    jsonInit("POST", input),
    (body) => normalizeGitHubDeviceStart(body),
    null,
  );
}

export async function getGitHubDeviceFlowStatus(
  sessionId: string,
  fetchImpl: typeof fetch = fetch,
): Promise<GitHubApiResult<GitHubDeviceStatusResponse>> {
  return requestJson(
    fetchImpl,
    `${GITHUB_OAUTH_URL}/${encodeURIComponent(sessionId)}/status`,
    {},
    (body) => normalizeGitHubDeviceStatus(body),
    { status: "failed", account: null, error: null },
  );
}

export async function cancelGitHubDeviceFlow(
  sessionId: string,
  fetchImpl: typeof fetch = fetch,
): Promise<GitHubApiResult<Record<string, unknown>>> {
  return requestJson(
    fetchImpl,
    `${GITHUB_OAUTH_URL}/${encodeURIComponent(sessionId)}`,
    { method: "DELETE" },
    (body) => (isRecord(body) ? body : {}),
    {},
  );
}
