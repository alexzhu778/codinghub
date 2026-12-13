/**
 * Agent 统一显示顺序（阶段 138 S7 单源）。
 *
 * 五处界面（Agent 页、用量页、模型页、权限页、新建会话弹窗）一律按本表排序，
 * 不再各自维护顺序常量。`capabilities.ts` 的镜像 `AGENT_ORDER` 保持不动
 * （那是封箱镜像的原始顺序，仅供能力表派生使用）。
 */
export const AGENT_DISPLAY_ORDER: readonly string[] = [
  "claude",
  "codex",
  "antigravity",
  "grok",
  "muse",
  "kimi",
  "opencode",
  "pi",
  "omp",
  "copilot",
  "gemini",
  "devin",
];

/** agy 是 antigravity 的别名，排序/查表统一归一为 antigravity。 */
export function canonicalAgentId(agentId: string): string {
  const id = (agentId ?? "").trim().toLowerCase();
  return id === "agy" ? "antigravity" : id;
}

/** 未知 agent 排在已知之后（rank = 列表长度）。 */
export function agentDisplayRank(agentId: string): number {
  const idx = AGENT_DISPLAY_ORDER.indexOf(canonicalAgentId(agentId));
  return idx >= 0 ? idx : AGENT_DISPLAY_ORDER.length;
}

export function compareAgentDisplayOrder(a: string, b: string): number {
  const rankDiff = agentDisplayRank(a) - agentDisplayRank(b);
  if (rankDiff !== 0) return rankDiff;
  return a < b ? -1 : a > b ? 1 : 0;
}

/** 按统一显示顺序稳定排序（拷贝，不改原数组）；同 rank 保持原相对顺序由比较器兜底名称。 */
export function sortByAgentDisplayOrder<T>(items: readonly T[], getAgentId: (item: T) => string): T[] {
  return items
    .map((item, index) => ({ item, index }))
    .sort((a, b) => {
      const diff = compareAgentDisplayOrder(getAgentId(a.item), getAgentId(b.item));
      return diff !== 0 ? diff : a.index - b.index;
    })
    .map((entry) => entry.item);
}

/** id 列表按统一顺序排列并去重（保留首次出现的原写法）。 */
export function orderAgentIds(ids: readonly string[]): string[] {
  const seen = new Set<string>();
  const unique: string[] = [];
  for (const id of ids) {
    if (!seen.has(id)) {
      seen.add(id);
      unique.push(id);
    }
  }
  return sortByAgentDisplayOrder(unique, (id) => id);
}

/* ---------------------------------------------------------------- installed */

/** 用户自定义供应商 id 形态：`user-<8 位十六进制>`（容错任意 user- 前缀）。 */
export function isUserVendorId(vendorId: string | null | undefined): boolean {
  return /^user-/i.test((vendorId ?? "").trim());
}

function isRecordValue(v: unknown): v is Record<string, unknown> {
  return typeof v === "object" && v !== null && !Array.isArray(v);
}

function installedOfRecord(rec: Record<string, unknown>): boolean | undefined {
  for (const key of ["installed", "available", "cliInstalled", "present", "exists"]) {
    if (typeof rec[key] === "boolean") return rec[key] as boolean;
  }
  return undefined;
}

/**
 * 解析 `GET /_panel/api/v1/system/engines` 响应为 agent → installed 映射。
 * 形状兼容数组 / `{ engines: [...] | {...} }` / 以 agent id 为键的记录；
 * agy 与 antigravity 互为别名各存一份。没有任何布尔字段时返回 null
 * （调用方按「探测失败/未知」降级：不标红、不隐藏任何 agent）。
 */
export function parseInstalledEngines(body: unknown): Record<string, boolean> | null {
  const out: Record<string, boolean> = {};
  const add = (idRaw: string, meta: Record<string, unknown>) => {
    const id = canonicalAgentId(idRaw);
    if (id === "") return;
    const installed = installedOfRecord(meta);
    if (installed === undefined) return;
    out[id] = installed;
    if (id === "antigravity") out["agy"] = installed;
  };
  const takeId = (rec: Record<string, unknown>): string => {
    for (const key of ["id", "agent", "engine", "name"]) {
      const v = rec[key];
      if (typeof v === "string" && v.trim() !== "") return v;
    }
    return "";
  };
  const ingest = (payload: unknown): void => {
    if (Array.isArray(payload)) {
      for (const item of payload) {
        if (isRecordValue(item)) add(takeId(item), item);
      }
      return;
    }
    if (!isRecordValue(payload)) return;
    if ("engines" in payload) {
      ingest(payload["engines"]);
      return;
    }
    for (const [id, meta] of Object.entries(payload)) {
      if (isRecordValue(meta)) add(id, meta);
    }
  };
  ingest(body);
  return Object.keys(out).length > 0 ? out : null;
}

/** 拉取已安装映射；请求失败或无 installed 字段时返回 null（降级保留原列表）。 */
export async function fetchInstalledAgents(
  fetchImpl: typeof fetch = fetch,
): Promise<Record<string, boolean> | null> {
  try {
    const res = await fetchImpl("/_panel/api/v1/system/engines", { credentials: "same-origin" });
    if (!res.ok) return null;
    let body: unknown = null;
    try {
      body = await res.json();
    } catch {
      return null;
    }
    return parseInstalledEngines(body);
  } catch {
    return null;
  }
}

/**
 * 可见 agent 列表（模型/权限/新建会话用）：探测成功时排除 installed === false 的
 * agent，未知（无该 agent 字段）保留；探测失败（null）或过滤后全空时降级为
 * 按统一顺序的原列表，避免整页全空。
 */
export function visibleAgentIds(
  ids: readonly string[],
  installedMap: Record<string, boolean> | null,
): string[] {
  const ordered = orderAgentIds(ids);
  if (!installedMap) return ordered;
  const filtered = ordered.filter((id) => installedMap[canonicalAgentId(id)] !== false);
  return filtered.length > 0 ? filtered : ordered;
}
