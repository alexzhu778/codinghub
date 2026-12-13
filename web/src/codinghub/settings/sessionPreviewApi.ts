/**
 * 历史会话预览客户端（供 S1 SessionHistoryModal 使用）。
 *
 * 契约：GET /_portal/api/sessions/preview?ids=<ids>
 * - ids 为逗号分隔的会话标识；每项在带 agent 时编码为 `<agent>::<sessionId>`，否则仅 sessionId。
 * - 响应为标准记录，预览可直接以记录返回（{ id: { firstLine, lastLine } }），
 *   也可包在 `previews` 或 `data` 字段内，两种形状都接受。
 * - 空清单直接返回 {} 不发请求；请求失败一律返回 {}，绝不抛错打断历史列表渲染。
 */

export interface SessionPreviewItem {
  agent?: string;
  sessionId: string;
}

export interface SessionPreview {
  firstLine?: string;
  lastLine?: string;
}

export type SessionPreviews = Record<string, SessionPreview>;

function previewIdOf(item: SessionPreviewItem): string {
  const sessionId = String(item.sessionId ?? "").trim();
  const agent = typeof item.agent === "string" ? item.agent.trim() : "";
  return agent ? `${agent}:${sessionId}` : sessionId;
}

function previewsRecordFromBody(body: unknown): Record<string, unknown> {
  if (!body || typeof body !== "object" || Array.isArray(body)) return {};
  const rec = body as Record<string, unknown>;
  for (const key of ["previews", "data"]) {
    const nested = rec[key];
    if (nested && typeof nested === "object" && !Array.isArray(nested)) {
      return nested as Record<string, unknown>;
    }
  }
  return rec;
}

function sanitizePreview(value: unknown): SessionPreview | null {
  if (!value || typeof value !== "object" || Array.isArray(value)) return null;
  const rec = value as Record<string, unknown>;
  const out: SessionPreview = {};
  if (typeof rec.firstLine === "string") out.firstLine = rec.firstLine;
  if (typeof rec.lastLine === "string") out.lastLine = rec.lastLine;
  return out;
}

export async function fetchSessionPreviews(
  items: SessionPreviewItem[],
  fetchImpl: typeof fetch = fetch,
): Promise<SessionPreviews> {
  const ids = [...new Set((items ?? []).map(previewIdOf).filter((id) => id !== ""))];
  if (ids.length === 0) return {};
  const url = `/_portal/api/sessions/preview?ids=${encodeURIComponent(ids.join(","))}`;
  try {
    const res = await fetchImpl(url);
    let body: unknown = null;
    try {
      body = await res.json();
    } catch {
      return {};
    }
    if (!res.ok) return {};
    const record = previewsRecordFromBody(body);
    const out: SessionPreviews = {};
    for (const [key, value] of Object.entries(record)) {
      if (key === "ok") continue;
      const preview = sanitizePreview(value);
      if (preview) out[key] = preview;
    }
    for (const item of items ?? []) {
      const sid = String(item.sessionId ?? "").trim();
      const agent = typeof item.agent === "string" ? item.agent.trim() : "";
      if (!sid) continue;
      const hit = out[sid] ?? (agent ? out[`${agent}:${sid}`] ?? out[`${agent}::${sid}`] : undefined);
      if (hit) {
        out[sid] = hit;
        if (agent) out[`${agent}::${sid}`] = hit;
      }
    }
    return out;
  } catch {
    return {};
  }
}
