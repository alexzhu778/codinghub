/**
 * 「启动会话时的默认权限」读写接口（7320 后端 initializer）：
 * GET/PUT /_portal/api/launch-defaults
 * 载荷形状：{ agents: { [agent]: { fullAccess: boolean, extraArgs: string } } }
 * 接口不可用时容错返回空 agents，不抛错。
 */

export interface LaunchDefaultEntry {
  fullAccess: boolean;
  extraArgs: string;
}

export interface LaunchDefaults {
  agents: Record<string, LaunchDefaultEntry>;
}

export interface LaunchDefaultsResult {
  status: number;
  ok: boolean;
  body: Record<string, unknown>;
  defaults: LaunchDefaults;
}

export interface SaveLaunchDefaultsResult {
  status: number;
  ok: boolean;
  body: Record<string, unknown>;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function normalizeExtraArgs(value: unknown): string {
  if (typeof value === "string") return value;
  if (Array.isArray(value)) {
    return value
      .filter((item): item is string => typeof item === "string")
      .map((item) => (/\s/.test(item) ? `"${item}"` : item))
      .join(" ");
  }
  return "";
}

function normalizeEntry(value: unknown): LaunchDefaultEntry {
  if (!isRecord(value)) return { fullAccess: false, extraArgs: "" };
  const fullAccess =
    typeof value.fullAccess === "boolean"
      ? value.fullAccess
      : typeof value.full_access === "boolean"
        ? value.full_access
        : false;
  const extraArgs = normalizeExtraArgs(value.extraArgs ?? value.extra_args ?? value.args ?? "");
  return { fullAccess, extraArgs };
}

export function normalizeLaunchDefaults(raw: unknown): LaunchDefaults {
  if (!isRecord(raw)) return { agents: {} };
  const candidates: unknown[] = [raw.agents, raw.launchDefaults, raw.defaults, raw.data];
  let map: Record<string, unknown> | null = null;
  for (const candidate of candidates) {
    if (isRecord(candidate)) {
      map = candidate;
      break;
    }
  }
  if (!map) {
    // 裸映射形状 { claude: {...}, codex: {...} }
    const bareEntries = Object.entries(raw).filter(([, v]) => isRecord(v));
    if (bareEntries.length === 0) return { agents: {} };
    map = Object.fromEntries(bareEntries);
  }
  const agents: Record<string, LaunchDefaultEntry> = {};
  for (const [agent, entry] of Object.entries(map)) {
    agents[agent] = normalizeEntry(entry);
  }
  return { agents };
}

async function parseBody(res: Response): Promise<Record<string, unknown>> {
  try {
    const body: unknown = await res.json();
    return isRecord(body) ? body : {};
  } catch {
    return {};
  }
}

/** 读取启动默认值；接口不可用（404/网络失败/形状异常）时返回空 agents。 */
export async function fetchLaunchDefaults(
  fetchImpl: typeof fetch = fetch,
): Promise<LaunchDefaults> {
  try {
    const res = await fetchImpl("/_portal/api/launch-defaults", { credentials: "same-origin" });
    if (!res.ok) return { agents: {} };
    const body = await parseBody(res);
    return normalizeLaunchDefaults(body);
  } catch {
    return { agents: {} };
  }
}

/** 保存启动默认值（PUT 全量载荷 { agents }）。 */
export async function saveLaunchDefaults(
  payload: LaunchDefaults,
  fetchImpl: typeof fetch = fetch,
): Promise<SaveLaunchDefaultsResult> {
  const agents: Record<string, LaunchDefaultEntry> = {};
  for (const [agent, entry] of Object.entries(payload?.agents ?? {})) {
    agents[agent] = {
      fullAccess: entry?.fullAccess === true,
      extraArgs: typeof entry?.extraArgs === "string" ? entry.extraArgs : normalizeExtraArgs(entry?.extraArgs),
    };
  }
  const res = await fetchImpl("/_portal/api/launch-defaults", {
    method: "PUT",
    credentials: "same-origin",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ agents }),
  });
  const body = await parseBody(res);
  return { status: res.status, ok: res.ok && body.ok !== false, body };
}
