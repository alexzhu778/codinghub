export interface LimitsValues { maxWrite: number; maxRunning: number; buildSlots: number; }
export interface LimitsRange { min: number; max: number; }
export interface LimitsResponse { ok?: boolean; limits?: Partial<LimitsValues>; defaults?: Partial<LimitsValues>; ranges?: Partial<Record<keyof LimitsValues, LimitsRange>>; clamped?: string[]; path?: string; error?: string; }
export interface LimitsApiResult { status: number; ok: boolean; body: LimitsResponse; }

async function requestLimits(init?: RequestInit, fetchImpl: typeof fetch = fetch): Promise<LimitsApiResult> {
  const res = await fetchImpl("/_init/api/limits", init);
  let body: LimitsResponse = {};
  try {
    const raw: unknown = await res.json();
    if (raw && typeof raw === "object" && !Array.isArray(raw)) body = raw as LimitsResponse;
  } catch { /* ignore */ }
  return { status: res.status, ok: res.ok && body.ok !== false, body };
}

const jsonPost = (data: unknown): RequestInit => ({ method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(data) });
export const fetchLimits = (fetchImpl: typeof fetch = fetch) => requestLimits(undefined, fetchImpl);
export const saveLimits = (limits: LimitsValues, fetchImpl: typeof fetch = fetch) => requestLimits(jsonPost(limits), fetchImpl);
export const resetLimits = (fetchImpl: typeof fetch = fetch) => requestLimits(jsonPost({ reset: true }), fetchImpl);
