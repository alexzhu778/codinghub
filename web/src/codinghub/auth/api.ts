/**
 * CodingHub 独立鉴权 API 封装：与门户后端的 `/_portal/api/auth/*` 契约一一对应。
 * 纯 fetch 薄封装 + 少量纯校验助手；组件层只管步骤状态与文案，网络形状收口在此。
 */

export interface AuthDevice {
  id: string;
  label: string;
  source: string;
  role: string;
  created_at?: string | null;
  last_seen_at?: string | null;
}

export interface AuthStatus {
  ok?: boolean;
  authenticated?: boolean;
  passwordStepPassed?: boolean;
  firstBootstrapAvailable?: boolean;
  bootstrapPasswordChangeRequired?: boolean;
  tokenWindowOpen?: boolean;
  tokenExpiresAt?: string | null;
  tokenRemainingSeconds?: number;
  tokenCreatedBy?: string | null;
  isDefaultPassword?: boolean;
  testMode?: boolean;
  username?: string;
  deviceId?: string | null;
  devices?: AuthDevice[];
  [key: string]: unknown;
}

export interface AuthApiResult {
  httpStatus: number;
  ok: boolean;
  body: Record<string, unknown>;
}

async function parseJsonBody(response: Response): Promise<Record<string, unknown>> {
  try {
    const value: unknown = await response.json();
    return value && typeof value === "object" && !Array.isArray(value) ? (value as Record<string, unknown>) : {};
  } catch {
    return {};
  }
}

async function postAuthJson(path: string, payload: Record<string, unknown>): Promise<AuthApiResult> {
  const response = await fetch(path, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(payload),
  });
  const body = await parseJsonBody(response);
  return { httpStatus: response.status, ok: response.ok, body };
}

export async function fetchAuthStatus(): Promise<AuthStatus> {
  const response = await fetch("/_portal/api/auth/status");
  return (await parseJsonBody(response)) as unknown as AuthStatus;
}

export function loginWithPasswordGate(username: string, password: string): Promise<AuthApiResult> {
  return postAuthJson("/_portal/api/auth/login-password", { username, password });
}

export function completeBootstrapPassword(newPassword: string, label: string): Promise<AuthApiResult> {
  return postAuthJson("/_portal/api/auth/bootstrap-complete", { newPassword, label });
}

export function verifyPairingToken(token: string, label: string): Promise<AuthApiResult> {
  return postAuthJson("/_portal/api/auth/verify-token", { token, label });
}

export async function generatePairingToken(): Promise<AuthApiResult> {
  return postAuthJson("/_portal/api/auth/token/generate", {});
}

export async function closePairingToken(): Promise<AuthApiResult> {
  return postAuthJson("/_portal/api/auth/token/close", {});
}

export function revokeAllowlistedDevice(id: string): Promise<AuthApiResult> {
  return postAuthJson("/_portal/api/auth/devices/revoke", { id });
}

export function changeAccountPassword(currentPassword: string, newPassword: string): Promise<AuthApiResult> {
  return postAuthJson("/_portal/api/auth/change-password", { currentPassword, newPassword });
}

/** 首机强制改密的客户端校验：返回 i18n 键（无错误时为 null），顺序与门户原流程一致。 */
export function validateBootstrapPasswords(first: string, second: string): string | null {
  if (first.length < 6 || first.length > 128) return "auth.error.passwordLength";
  if (first === "111111") return "auth.error.defaultPasswordForbidden";
  if (first !== second) return "auth.error.passwordMismatch";
  return null;
}

/** 修改密码表单的客户端校验：两次新密码一致才放行。 */
export function validatePasswordChange(current: string, first: string, second: string): string | null {
  void current;
  if (first !== second) return "auth.error.passwordMismatch";
  return null;
}

/** 由到期时间戳计算剩余秒数（向上取整、永不为负）。 */
export function remainingSecondsUntil(expiresAt: string | null | undefined, nowMs: number = Date.now()): number {
  if (!expiresAt) return 0;
  const target = Date.parse(expiresAt);
  if (!Number.isFinite(target)) return 0;
  return Math.max(0, Math.ceil((target - nowMs) / 1000));
}

/** 剩余秒数格式化为 `m:ss`（供倒计时文案 `{time}` 占位）。 */
export function formatRemaining(totalSeconds: number): string {
  const safe = Math.max(0, Math.floor(totalSeconds));
  const minutes = Math.floor(safe / 60);
  const seconds = String(safe % 60).padStart(2, "0");
  return `${minutes}:${seconds}`;
}

export function errorTextFromBody(body: Record<string, unknown>, fallback: string): string {
  const value = body.error;
  return typeof value === "string" && value.trim() !== "" ? value : fallback;
}

export function codeFromBody(body: Record<string, unknown>): string | null {
  const value = body.code;
  return typeof value === "string" ? value : null;
}

export function devicesFromBody(body: Record<string, unknown>): AuthDevice[] | null {
  const value = body.devices;
  return Array.isArray(value) ? (value as AuthDevice[]) : null;
}
