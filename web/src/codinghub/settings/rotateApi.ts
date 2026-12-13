/**
 * 全局会话重生（rotation）阈值设置 API 薄封装，与
 * GET/POST /_init/api/rotate/settings、POST /_init/api/rotate/settings/reset 一一对应。
 * 字段集与范围与 scripts/rotate-config.mjs 的 DEFAULT_ROTATE_SETTINGS / NUMERIC_LIMITS 一致。
 */

export interface RotateSettingsValues {
  warnEnabled: boolean;
  agyDbMb: number;
  agyJsonlMb: number;
  jsonlMb: number;
  zcodeRssMb: number;
  warnCooldownMin: number;
  prepareTimeoutMin: number;
  maxPrepareRetries: number;
  switchDeadlockMin: number;
}

export interface RotateSettingsResponse {
  ok?: boolean;
  settings?: Partial<RotateSettingsValues>;
  defaults?: Partial<RotateSettingsValues>;
  path?: string;
  error?: string;
  [key: string]: unknown;
}

export interface RotateApiResult {
  status: number;
  ok: boolean;
  body: RotateSettingsResponse;
}

async function parseBody(res: Response): Promise<RotateSettingsResponse> {
  try {
    const body: unknown = await res.json();
    return body && typeof body === "object" && !Array.isArray(body)
      ? (body as RotateSettingsResponse)
      : {};
  } catch {
    return {};
  }
}

export async function fetchRotateSettings(
  fetchImpl: typeof fetch = fetch,
): Promise<RotateApiResult> {
  const res = await fetchImpl("/_init/api/rotate/settings");
  const body = await parseBody(res);
  return { status: res.status, ok: res.ok && body.ok !== false, body };
}

export async function saveRotateSettings(
  settings: RotateSettingsValues,
  fetchImpl: typeof fetch = fetch,
): Promise<RotateApiResult> {
  const res = await fetchImpl("/_init/api/rotate/settings", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ settings }),
  });
  const body = await parseBody(res);
  return { status: res.status, ok: res.ok && body.ok !== false, body };
}

export async function resetRotateSettings(
  fetchImpl: typeof fetch = fetch,
): Promise<RotateApiResult> {
  const res = await fetchImpl("/_init/api/rotate/settings/reset", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({}),
  });
  const body = await parseBody(res);
  return { status: res.status, ok: res.ok && body.ok !== false, body };
}
