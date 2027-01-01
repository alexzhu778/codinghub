/**
 * 阶段 134 S4：工作区内「新建会话」后端客户端（走 agent-panel POST /_panel/api/v1/instances/launch）。
 *
 * 模型与思考强度候选严格按 C536 批准的三层复用链（零改动封箱的 profiles.rs）：
 *   1. pi / omp → GET /_panel/api/v1/agents/{agent}/global-runtime-settings
 *   2. 其余引擎已选定 profileId → GET /_panel/api/v1/profiles/{profileId}/runtime-settings
 *   3. 兜底 → GET /_panel/api/v1/system/rotate-capabilities + GET /_panel/api/v1/system/engines
 */
import type { PanelProfile } from "../sidebar/types.ts";
import { orderAgentIds } from "../settings/agents/displayOrder.ts";

export interface LaunchModelCandidates {
  models: string[];
  efforts: string[];
  supportsEffort: boolean;
  supportsModel: boolean;
}

export interface LaunchInstanceRequest {
  agent: string;
  profileId?: string;
  name: string;
  cwd: string;
  model?: string;
  effort?: string;
  fullAccess: boolean;
  extraArgs?: string[];
  initialPrompt?: string;
}

export interface LaunchInstanceResult {
  ok: boolean;
  status: number;
  error: string | null;
  data: {
    name?: string;
    address?: string;
    ignored?: string[];
    [key: string]: unknown;
  } | null;
}

export interface LaunchProfileSummary extends PanelProfile {
  isHostDefault?: boolean;
  accountMode?: string | null;
}

/**
 * 使用原生环境（无 panel 账户绑定）的 agent 单源名单：
 * 新建会话时隐藏账户下拉、提交 `profileId: ""`，模型走全局可用模型来源。
 */
export const NATIVE_ENV_AGENTS = ["pi", "omp", "opencode", "copilot"] as const;

/** 判定 agent 是否属于原生环境四家（大小写/空白不敏感）。 */
export function isNativeEnvAgent(agent: string): boolean {
  const normalized = agent.trim().toLowerCase();
  return (NATIVE_ENV_AGENTS as readonly string[]).includes(normalized);
}

async function fetchJsonSafe(url: string, init?: RequestInit, fetchImpl: typeof fetch = fetch) {
  try {
    const res = await fetchImpl(url, {
      credentials: "same-origin",
      ...init,
      headers: {
        "Content-Type": "application/json",
        ...(init?.headers ?? {}),
      },
    });
    let body: unknown = null;
    try {
      body = await res.json();
    } catch {
      body = null;
    }
    const err =
      body && typeof body === "object"
        ? (typeof (body as Record<string, unknown>).error === "string"
          ? ((body as Record<string, unknown>).error as string)
          : typeof (body as Record<string, unknown>).message === "string"
            ? ((body as Record<string, unknown>).message as string)
            : null)
        : null;
    return { ok: res.ok, status: res.status, data: body, error: res.ok ? null : err || `HTTP ${res.status}` };
  } catch (e) {
    return {
      ok: false,
      status: 0,
      data: null,
      error: e instanceof Error ? e.message : String(e),
    };
  }
}

const LAUNCH_AGENT_LABELS: Record<string, string> = {
  claude: "Claude Code",
  codex: "Codex",
  antigravity: "Antigravity",
  opencode: "OpenCode",
  pi: "Pi",
  kimi: "Kimi",
  omp: "OMP",
  copilot: "GitHub Copilot",
};

/** 可启动 agent（按统一显示顺序排列）。 */
export const LAUNCH_AGENTS: ReadonlyArray<{ id: string; label: string }> = orderAgentIds(
  Object.keys(LAUNCH_AGENT_LABELS),
).map((id) => ({ id, label: LAUNCH_AGENT_LABELS[id]! }));

export async function fetchLaunchProfiles(
  agent: string,
  fetchImpl: typeof fetch = fetch,
): Promise<LaunchProfileSummary[]> {
  const res = await fetchJsonSafe(
    `/_panel/api/v1/profiles?agent=${encodeURIComponent(agent)}`,
    undefined,
    fetchImpl,
  );
  if (!res.ok || !Array.isArray(res.data)) return [];
  return (res.data as LaunchProfileSummary[]).filter((p) => {
    const ak = String(p?.authKind ?? "").trim().toLowerCase();
    const id = String(p?.id ?? "").trim().toLowerCase();
    const name = String(p?.name ?? "").trim().toLowerCase();
    return ak !== "live_snapshot" && id !== "opencode-live" && name !== "opencode-live";
  });
}

export interface AgentApiEnvironment {
  agent: string;
  mountedProfileId: string | null;
  mountedName: string | null;
  sessions: Array<{ name: string; terminalId: string; profileId: string; profileName: string }>;
}

export function emptyAgentApiEnvironment(agent: string): AgentApiEnvironment {
  return { agent, mountedProfileId: null, mountedName: null, sessions: [] };
}

/** 拉取 claude/codex 的 API 专用环境挂载（404 容错降级为未挂载）。 */
export async function fetchAgentApiEnvironment(
  agent: string,
  fetchImpl: typeof fetch = fetch,
): Promise<AgentApiEnvironment> {
  const res = await fetchJsonSafe(
    `/_panel/api/v1/agents/${encodeURIComponent(agent)}/api-environment`,
    undefined,
    fetchImpl,
  );
  if (!res.ok || !res.data || typeof res.data !== "object") {
    return emptyAgentApiEnvironment(agent);
  }
  const body = res.data as Record<string, unknown>;
  const pick = (...keys: string[]): string => {
    for (const key of keys) {
      const value = body[key];
      if (typeof value === "string" && value.trim() !== "") return value;
    }
    return "";
  };
  const mountedProfileId = pick("mountedProfileId", "mounted_profile_id");
  const mountedName = pick("mountedName", "mounted_name");
  const sessions: AgentApiEnvironment["sessions"] = [];
  if (Array.isArray(body.sessions)) {
    for (const item of body.sessions) {
      if (!item || typeof item !== "object") continue;
      const rec = item as Record<string, unknown>;
      const str = (...keys: string[]): string => {
        for (const key of keys) {
          const value = rec[key];
          if (typeof value === "string") return value;
        }
        return "";
      };
      sessions.push({
        name: str("name"),
        terminalId: str("terminalId", "terminal_id"),
        profileId: str("profileId", "profile_id"),
        profileName: str("profileName", "profile_name"),
      });
    }
  }
  return {
    agent: typeof body.agent === "string" && body.agent !== "" ? body.agent : agent,
    mountedProfileId: mountedProfileId !== "" ? mountedProfileId : null,
    mountedName: mountedName !== "" ? mountedName : null,
    sessions,
  };
}
export const fetchApiEnvironment = fetchAgentApiEnvironment;

export async function fetchExistingInstanceNames(
  fetchImpl: typeof fetch = fetch,
): Promise<string[]> {
  const res = await fetchJsonSafe("/_panel/api/v1/instances", undefined, fetchImpl);
  if (!res.ok || !Array.isArray(res.data)) return [];
  return (res.data as Array<{ name?: string }>)
    .map((x) => (typeof x?.name === "string" ? x.name : ""))
    .filter(Boolean);
}

/** 生成不与现有实例冲突的自动递增名称（沿用 panel `<agent>-<N>` 规则）。 */
export function nextLaunchInstanceName(agent: string, existingNames: readonly string[]): string {
  const prefix = agent.toLowerCase().replace(/[^a-z0-9-_]/g, "") || "agent";
  const used = new Set(existingNames.map((n) => n.toLowerCase()));
  for (let i = 1; i <= 999; i += 1) {
    const cand = `${prefix}-${i}`;
    if (!used.has(cand)) return cand;
  }
  return `${prefix}-${Date.now() % 10000}`;
}

/**
 * 模型候选去重：大小写不敏感地去掉完全重复项；裸模型名与同名带前缀模型
 * （如 `glm-5.4` 与 `zai-coding-cn/glm-5.4`）视为同一模型，只保留带前缀的
 * 完整 id（不同前缀的同名模型仍各自保留）。
 */
function dedupeModelIds(values: readonly string[]): string[] {
  const out: string[] = [];
  for (const raw of values) {
    const value = raw.trim();
    if (!value) continue;
    const lower = value.toLowerCase();
    if (out.some((existing) => existing.toLowerCase() === lower)) continue;
    const bareOf = (id: string): string => {
      const idx = id.lastIndexOf("/");
      return idx >= 0 ? id.slice(idx + 1) : id;
    };
    const bare = bareOf(lower);
    const hasPrefix = lower.includes("/");
    const clashIndex = out.findIndex((existing) => {
      const existingLower = existing.toLowerCase();
      const existingHasPrefix = existingLower.includes("/");
      // 仅「裸名 vs 带前缀同名」算重复，两个不同前缀不互相覆盖。
      return existingHasPrefix !== hasPrefix && bareOf(existingLower) === bare;
    });
    if (clashIndex >= 0) {
      if (hasPrefix) out[clashIndex] = value;
      continue;
    }
    out.push(value);
  }
  return out;
}

/** 普通字符串列表去重（大小写不敏感，保留首次出现写法）。 */
function dedupeStringList(values: readonly string[]): string[] {
  const out: string[] = [];
  const seen = new Set<string>();
  for (const raw of values) {
    const value = raw.trim();
    if (!value) continue;
    const key = value.toLowerCase();
    if (seen.has(key)) continue;
    seen.add(key);
    out.push(value);
  }
  return out;
}

function extractModelsFromRuntimePayload(raw: unknown): {
  models: string[];
  efforts: string[];
  supportsEffort?: boolean;
} {
  if (!raw || typeof raw !== "object") return { models: [], efforts: [] };
  const obj = raw as Record<string, unknown>;
  const models: string[] = [];
  const rawModels = obj.availableModels ?? obj.models;
  if (Array.isArray(rawModels)) {
    for (const item of rawModels) {
      if (typeof item === "string" && item.trim()) {
        models.push(item.trim());
      } else if (item && typeof item === "object") {
        const id = (item as Record<string, unknown>).id ?? (item as Record<string, unknown>).name;
        if (typeof id === "string" && id.trim()) models.push(id.trim());
      }
    }
  }
  const caps = (obj.capabilities && typeof obj.capabilities === "object"
    ? (obj.capabilities as Record<string, unknown>)
    : null);
  const rawEfforts = caps?.thinkingLevels ?? caps?.efforts ?? obj.efforts;
  const efforts = Array.isArray(rawEfforts)
    ? rawEfforts.filter((e): e is string => typeof e === "string" && e.trim().length > 0)
    : [];
  const supportsEffort = typeof caps?.supportsThinking === "boolean"
    ? caps.supportsThinking
    : efforts.length > 0
      ? true
      : undefined;
  return {
    models: dedupeModelIds(models),
    efforts: dedupeStringList(efforts),
    supportsEffort,
  };
}

/**
 * Stage 166 M4-1 + C536 三层兜底链：
 * 优先按所选环境目录读 GET /_panel/api/v1/agents/{agent}/env-summary（env_models 单一真源；
 * 命中空副本严格返回空模型列表，绝不回落引擎级模型）；env-summary 不可用时平滑回落旧三层链。
 */
export async function fetchLaunchModelCandidates(
  agent: string,
  profileId: string,
  fetchImpl: typeof fetch = fetch,
): Promise<LaunchModelCandidates> {
  const normalizedAgent = agent.trim().toLowerCase();
  const trimmedProfileId = profileId.trim();

  // Stage 166 D-105: 优先读 env-summary 按所选环境精准取模型与思考档位
  const envRes = await fetchJsonSafe(
    `/_panel/api/v1/agents/${encodeURIComponent(normalizedAgent)}/env-summary`,
    undefined,
    fetchImpl,
  );
  if (
    envRes.ok &&
    envRes.data &&
    typeof envRes.data === "object" &&
    Array.isArray((envRes.data as Record<string, unknown>).envs)
  ) {
    const envs = (envRes.data as { envs: unknown[] }).envs.filter(
      (item): item is Record<string, unknown> => Boolean(item) && typeof item === "object",
    );
    const matchedEnv =
      trimmedProfileId === "" || trimmedProfileId === "native"
        ? (envs.find(
            (e) =>
              e.isNative === true ||
              e.is_native === true ||
              (typeof e.profileId === "string" && e.profileId.startsWith("builtin-host-")),
          ) ?? (envs.length === 1 ? envs[0] : undefined))
        : envs.find((e) => e.profileId === trimmedProfileId || e.profile_id === trimmedProfileId);

    if (matchedEnv) {
      const rawModels = Array.isArray(matchedEnv.models) ? matchedEnv.models : [];
      const envModels: string[] = [];
      const envEfforts: string[] = [];
      for (const item of rawModels) {
        if (typeof item === "string" && item.trim()) {
          envModels.push(item.trim());
        } else if (item && typeof item === "object") {
          const rec = item as Record<string, unknown>;
          const id = rec.id ?? rec.name;
          if (typeof id === "string" && id.trim()) envModels.push(id.trim());
          if (Array.isArray(rec.efforts)) {
            for (const lv of rec.efforts) {
              if (typeof lv === "string" && lv.trim()) envEfforts.push(lv.trim());
            }
          }
        }
      }
      const dedupedModels = dedupeModelIds(envModels);
      let dedupedEfforts = dedupeStringList(envEfforts);
      if (
        dedupedEfforts.length === 0 &&
        dedupedModels.length > 0 &&
        ["claude", "codex", "antigravity", "pi", "omp"].includes(normalizedAgent)
      ) {
        dedupedEfforts = ["low", "medium", "high"];
      }
      const supportsModel =
        normalizedAgent !== "zcode" && (dedupedModels.length > 0 || normalizedAgent !== "opencode");
      return {
        models: dedupedModels,
        efforts: dedupedEfforts,
        supportsEffort: dedupedEfforts.length > 0,
        supportsModel,
      };
    }
  }

  let models: string[] = [];
  let efforts: string[] = [];
  let supportsEffort: boolean | undefined;

  // 第 1 层（原生环境四家优先走全局可用模型来源，与 profileId 无关）：
  // pi / omp 走 global-runtime-settings；opencode / copilot 走
  // default-runtime-settings（失败/为空时再走下方第 3 层兜底链）。
  if (normalizedAgent === "pi" || normalizedAgent === "omp") {
    const res = await fetchJsonSafe(
      `/_panel/api/v1/agents/${encodeURIComponent(normalizedAgent)}/global-runtime-settings`,
      undefined,
      fetchImpl,
    );
    if (res.ok && res.data) {
      const parsed = extractModelsFromRuntimePayload(res.data);
      models = parsed.models;
      efforts = parsed.efforts;
      supportsEffort = parsed.supportsEffort;
    }
  } else if (isNativeEnvAgent(normalizedAgent)) {
    const res = await fetchJsonSafe(
      `/_panel/api/v1/agents/${encodeURIComponent(normalizedAgent)}/default-runtime-settings`,
      undefined,
      fetchImpl,
    );
    if (res.ok && res.data) {
      const parsed = extractModelsFromRuntimePayload(res.data);
      models = parsed.models;
      efforts = parsed.efforts;
      supportsEffort = parsed.supportsEffort;
    }
  } else if (profileId.trim()) {
    // 第 2 层：其他引擎已选定 profileId 走 profiles/{id}/runtime-settings
    const res = await fetchJsonSafe(
      `/_panel/api/v1/profiles/${encodeURIComponent(profileId.trim())}/runtime-settings`,
      undefined,
      fetchImpl,
    );
    if (res.ok && res.data) {
      const parsed = extractModelsFromRuntimePayload(res.data);
      models = parsed.models;
      efforts = parsed.efforts;
      supportsEffort = parsed.supportsEffort;
    }
  }

  // 第 3 层：兜底（rotate-capabilities + system/engines）
  let supportsModel = normalizedAgent !== "opencode" && normalizedAgent !== "zcode";
  if (models.length === 0 || efforts.length === 0) {
    const [capRes, engRes] = await Promise.all([
      fetchJsonSafe("/_panel/api/v1/system/rotate-capabilities", undefined, fetchImpl),
      fetchJsonSafe("/_panel/api/v1/system/engines", undefined, fetchImpl),
    ]);
    if (capRes.ok && capRes.data && typeof capRes.data === "object") {
      const enginesArr = (capRes.data as Record<string, unknown>).engines ?? (capRes.data as Record<string, unknown>).agents;
      if (Array.isArray(enginesArr)) {
        const hit = enginesArr.find((e) => {
          if (!e || typeof e !== "object") return false;
          const eng = String((e as Record<string, unknown>).engine ?? (e as Record<string, unknown>).agent ?? "").toLowerCase();
          return eng === normalizedAgent || (normalizedAgent === "antigravity" && eng === "agy");
        }) as Record<string, unknown> | undefined;
        if (hit) {
          const parsed = extractModelsFromRuntimePayload(hit);
          if (models.length === 0) models = parsed.models;
          if (efforts.length === 0) efforts = parsed.efforts;
        }
      }
    }
    if (engRes.ok && engRes.data && typeof engRes.data === "object") {
      const engMap = (engRes.data as Record<string, unknown>).engines as Record<string, Record<string, unknown>> | undefined;
      const meta = engMap?.[normalizedAgent];
      if (meta) {
        if (typeof meta.modelFlag === "string" || meta.modelFlag === null) {
          supportsModel = Boolean(meta.modelFlag);
        }
        if (supportsEffort === undefined && (typeof meta.effortFlag === "string" || meta.effortFlag === null)) {
          supportsEffort = Boolean(meta.effortFlag);
        }
      }
    }
  }

  if (efforts.length === 0 && (supportsEffort ?? ["claude", "codex", "antigravity", "pi", "omp"].includes(normalizedAgent))) {
    efforts = ["low", "medium", "high"];
  }

  // 合并兜底后统一再去重一遍（大小写/裸名与带前缀重复），保证返回列表干净。
  models = dedupeModelIds(models);
  efforts = dedupeStringList(efforts);

  return {
    models,
    efforts,
    supportsEffort: supportsEffort ?? efforts.length > 0,
    supportsModel,
  };
}

/** 解析空格分隔的自定义参数（支持简单单/双引号）。 */
export function parseExtraArgsInput(raw: string): string[] {
  const out: string[] = [];
  let cur = "";
  let quote: "'" | '"' | null = null;
  for (let i = 0; i < raw.length; i += 1) {
    const ch = raw[i]!;
    if (quote) {
      if (ch === quote) quote = null;
      else cur += ch;
      continue;
    }
    if (ch === "'" || ch === '"') {
      quote = ch;
    } else if (/\s/.test(ch)) {
      if (cur) {
        out.push(cur);
        cur = "";
      }
    } else {
      cur += ch;
    }
  }
  if (cur) out.push(cur);
  return out;
}

export async function launchPanelInstance(
  req: LaunchInstanceRequest,
  fetchImpl: typeof fetch = fetch,
): Promise<LaunchInstanceResult> {
  const res = await fetchJsonSafe(
    "/_panel/api/v1/instances/launch",
    {
      method: "POST",
      body: JSON.stringify({
        agent: req.agent,
        profileId: req.profileId ?? "",
        name: req.name,
        cwd: req.cwd,
        fullAccess: req.fullAccess,
        ...(req.model ? { model: req.model } : {}),
        ...(req.effort ? { effort: req.effort } : {}),
        ...(req.extraArgs && req.extraArgs.length > 0 ? { extraArgs: req.extraArgs } : {}),
        ...(req.initialPrompt ? { initialPrompt: req.initialPrompt } : {}),
      }),
    },
    fetchImpl,
  );
  return {
    ok: res.ok,
    status: res.status,
    error: res.error,
    data: res.data && typeof res.data === "object" ? (res.data as LaunchInstanceResult["data"]) : null,
  };
}
