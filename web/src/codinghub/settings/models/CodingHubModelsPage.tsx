import { useCallback, useEffect, useRef, useState, type ReactNode } from "react";
import "../settings.css";

import { AgentMark } from "../../../components/AgentMark.tsx";
import { SettingsRow } from "../../../components/SettingsControls.tsx";
import { useT } from "../../../lib/i18n.ts";
import { SettingsProvider, useSettings } from "../../../lib/settings.ts";
import { AGENT_CAPABILITIES } from "../agents/capabilities.ts";
import {
  fetchInstalledAgents,
  orderAgentIds,
  visibleAgentIds,
} from "../agents/displayOrder.ts";
import { ActionButton, ModelCombobox, SettingsSection, agentMarkId } from "../ui/index.ts";

import {
  fetchAgentDefaultRuntimeSettings,
  formatModelsUpdatedAt,
  normalizeAgentDefaultRuntimeSettingsResponse,
  normalizeEnabledModels,
  normalizeModelOptions,
  normalizeThinkingLevels,
  refreshAgentModels,
  saveAgentDefaultRuntimeSettings,
  type AgentDefaultRuntimeSettingsResponse,
  type AgentDefaultRuntimeSettings,
  type AgentRuntimeAccount,
  type AgentRuntimeCapabilitiesLike,
  type PiEffectiveRuntime,
  type RuntimeModelOptionLike,
} from "./api.ts";

export interface CodingHubModelsPageProps {
  watching?: boolean;
  fetchImpl?: typeof fetch;
}

export const MODEL_AGENTS: readonly string[] = orderAgentIds([
  "claude",
  "codex",
  "antigravity",
  "kimi",
  "grok",
  "opencode",
  "pi",
  "omp",
]);

type TranslateFn = (key: string, vars?: Record<string, string | number>) => string;

function isSingleApiAgent(agent: string): boolean {
  return agent !== "pi" && agent !== "omp" && agent !== "opencode";
}

/** 单一 API agent（除 pi/omp/opencode 外）仅管官方鉴权账户；pi/opencode 仍管所有账户。 */
function backupNoteFor(agent: string, t: TranslateFn): string {
  return isSingleApiAgent(agent) ? t("models.officialBackupNote") : t("models.backupNote");
}
const FALLBACK_THINKING_LEVELS = ["low", "medium", "high"];

interface Draft {
  defaultModel: string;
  defaultThinkingLevel: string;
  subagentModel: string;
  subagentThinkingLevel: string;
  /** 三选下拉值：""=默认（提交 null）/"true"=开启/"false"=关闭，与后端 boolean|null 对齐。 */
  autoCompactEnabled: string;
  autoCompactTriggerTokens: string;
}

type PiEnabledEntry = Record<string, unknown> & { id: string };

interface AgentState {
  draft: Draft;
  /** 加载时基线（用于只提交改动字段、改回原值即无改动）。 */
  baselineDraft: Draft;
  capabilities: AgentRuntimeCapabilitiesLike | null;
  availableModels: string[];
  availableModelOptions: RuntimeModelOptionLike[];
  reasoningLevelsByModel: Record<string, string[]>;
  maxEnabledModels: number | null;
  accounts: AgentRuntimeAccount[] | null;
  loaded: boolean;
  loadError: string | null;
  piEffective: PiEffectiveRuntime | null;
  modelsUpdatedAt: string | null;
  /** pi 逐模型条目草稿（已启用模型对象，保留原额外字段）。 */
  piEnabledModels: PiEnabledEntry[];
  piBaselineEnabledModels: PiEnabledEntry[];
  piModelThinkingLevels: Record<string, string>;
  piBaselineModelThinkingLevels: Record<string, string>;
  piAddSearch: string;
  piAddSelection: string;
}

function emptyDraft(): Draft {
  return {
    defaultModel: "",
    defaultThinkingLevel: "",
    subagentModel: "",
    subagentThinkingLevel: "",
    autoCompactEnabled: "",
    autoCompactTriggerTokens: "",
  } as Draft;
}

function draftFrom(settings: AgentDefaultRuntimeSettings | undefined): Draft {
  return {
    defaultModel: typeof settings?.defaultModel === "string" ? settings.defaultModel : "",
    defaultThinkingLevel:
      typeof settings?.defaultThinkingLevel === "string" ? settings.defaultThinkingLevel : "",
    subagentModel: typeof settings?.subagentModel === "string" ? settings.subagentModel : "",
    subagentThinkingLevel:
      typeof settings?.subagentThinkingLevel === "string" ? settings.subagentThinkingLevel : "",
    autoCompactEnabled:
      settings?.autoCompactEnabled === true
        ? "true"
        : settings?.autoCompactEnabled === false
          ? "false"
          : "",
    autoCompactTriggerTokens:
      typeof settings?.autoCompactTriggerTokens === "number"
        ? String(settings.autoCompactTriggerTokens)
        : "",
  };
}

function cloneEnabled(entries: PiEnabledEntry[]): PiEnabledEntry[] {
  return entries.map((e) => ({ ...e }));
}

function cloneThinking(map: Record<string, string>): Record<string, string> {
  return { ...map };
}

/** pi 条目 id 并集：enabledModels 顺序优先，其后补仅在 thinking map 中的 id。 */
function piEntryIds(enabled: PiEnabledEntry[], thinking: Record<string, string>): string[] {
  const out: string[] = [];
  for (const e of enabled) if (!out.includes(e.id)) out.push(e.id);
  for (const id of Object.keys(thinking)) if (!out.includes(id)) out.push(id);
  return out;
}

/** 草稿条目 → 提交用 enabledModels（已有条目保留原对象，新条目 {id}）。 */
function buildPiEnabledList(state: AgentState): PiEnabledEntry[] {
  const baselineById = new Map(state.piBaselineEnabledModels.map((e) => [e.id, e]));
  const draftById = new Map(state.piEnabledModels.map((e) => [e.id, e]));
  return piEntryIds(state.piEnabledModels, state.piModelThinkingLevels).map((id) => {
    const draftEntry = draftById.get(id);
    if (draftEntry) return { ...draftEntry };
    const baselineEntry = baselineById.get(id);
    return baselineEntry ? { ...baselineEntry } : { id };
  });
}

function buildPiThinkingMap(state: AgentState): Record<string, string> {
  const out: Record<string, string> = {};
  for (const id of piEntryIds(state.piEnabledModels, state.piModelThinkingLevels)) {
    const level = state.piModelThinkingLevels[id];
    if (typeof level === "string" && level.trim() !== "") out[id] = level;
  }
  return out;
}

function sameEnabled(a: PiEnabledEntry[], b: PiEnabledEntry[]): boolean {
  return JSON.stringify(a) === JSON.stringify(b);
}

function sameThinking(a: Record<string, string>, b: Record<string, string>): boolean {
  const aKeys = Object.keys(a).sort();
  const bKeys = Object.keys(b).sort();
  if (aKeys.length !== bKeys.length || aKeys.some((k, i) => k !== bKeys[i])) return false;
  return aKeys.every((k) => a[k] === b[k]);
}

function parseTriggerValue(raw: string): number | null {
  const trimmed = raw.trim();
  if (trimmed === "") return null;
  const num = Number(trimmed);
  return Number.isFinite(num) ? Math.trunc(num) : null;
}

const ACCOUNT_FIELDS = [
  "defaultModel",
  "defaultThinkingLevel",
  "subagentModel",
  "subagentThinkingLevel",
  "autoCompactEnabled",
  "autoCompactTriggerTokens",
] as const;
type AccountField = (typeof ACCOUNT_FIELDS)[number];

/** 账户字段归一比较值：字符串 trim、空=null、bool 三态（true/false/空=未设置）、token 按数字串。 */
function normalizedAccountValue(field: AccountField, value: unknown): string {
  if (field === "autoCompactEnabled") {
    if (value === true || value === "true") return "true";
    if (value === false || value === "false") return "false";
    return "";
  }
  if (field === "autoCompactTriggerTokens") {
    return typeof value === "number" && Number.isFinite(value) ? String(value) : "";
  }
  return typeof value === "string" ? value.trim() : "";
}

function formatAccountValue(value: unknown): string {
  if (typeof value === "boolean") return String(value);
  if (typeof value === "number") return String(value);
  return typeof value === "string" ? value : "";
}

function stringList(value: unknown): string[] {
  return Array.isArray(value)
    ? value.filter((v): v is string => typeof v === "string" && v.trim() !== "")
    : [];
}

/** 能力解析：capabilities 缺失（接口失败容错）时默认可用；显式 false 时置灰。 */
function resolveCapabilities(caps: AgentRuntimeCapabilitiesLike | null) {
  if (!caps) {
    return {
      supportsDefaultModel: true,
      supportsThinking: true,
      thinkingLevels: [...FALLBACK_THINKING_LEVELS],
      supportsSubagentModel: true,
      supportsSubagentThinking: true,
      subagentThinkingLevels: [...FALLBACK_THINKING_LEVELS],
      supportsCompactToggle: true,
      supportsCompactTrigger: true,
      perModelThinkingLevels: [...FALLBACK_THINKING_LEVELS],
      supportsPerModelThinking: true,
    };
  }
  const thinkingLevels = stringList(caps.thinkingLevels ?? caps.efforts ?? caps.levels);
  const perModelThinkingLevels = stringList(
    caps.perModelThinkingLevels ?? caps.per_model_thinking_levels ?? caps.thinkingLevels ?? caps.efforts,
  );
  const subagentThinkingLevels = stringList(
    caps.subagentThinkingLevels ?? caps.subagentEfforts ?? caps.thinkingLevels ?? caps.efforts,
  );
  const flag = (...keys: string[]): boolean | undefined => {
    for (const key of keys) {
      if (typeof caps[key] === "boolean") return caps[key] as boolean;
    }
    return undefined;
  };
  const supportsThinking =
    flag("supportsGlobalThinking", "supportsThinking", "supportsDefaultThinking") ??
    (thinkingLevels.length > 0 ? true : caps.supported === false ? false : thinkingLevels.length > 0);
  const supportsSubagentModel =
    flag("supportsSubagentModel", "supportsSubagent") ??
    (caps.supported === false ? false : true);
  const supportsSubagentThinking =
    flag("supportsSubagentThinking", "supportsSubagentThinkingLevel") ??
    (supportsSubagentModel && subagentThinkingLevels.length > 0
      ? true
      : supportsSubagentModel && caps.supported !== false
        ? subagentThinkingLevels.length > 0
        : false);
  const supportsCompactToggle =
    flag("supportsAutoCompactToggle", "supportsCompactToggle", "supportsCompact") ??
    (caps.supported === false ? false : true);
  const supportsCompactTrigger =
    flag("supportsAutoCompactTrigger", "supportsCompactTrigger", "supportsCompact") ??
    supportsCompactToggle;
  const supportsDefaultModel =
    flag("supportsDefaultModel", "supportsModel") ?? (caps.supported === false ? false : true);
  return {
    supportsDefaultModel,
    supportsThinking: supportsThinking && thinkingLevels.length > 0 ? true : supportsThinking,
    thinkingLevels: thinkingLevels.length > 0 ? thinkingLevels : supportsThinking ? [...FALLBACK_THINKING_LEVELS] : [],
    supportsSubagentModel,
    supportsSubagentThinking: supportsSubagentModel ? supportsSubagentThinking : false,
    subagentThinkingLevels:
      subagentThinkingLevels.length > 0
        ? subagentThinkingLevels
        : supportsSubagentThinking
          ? [...FALLBACK_THINKING_LEVELS]
          : [],
    supportsCompactToggle,
    supportsCompactTrigger,
    perModelThinkingLevels:
      perModelThinkingLevels.length > 0
        ? perModelThinkingLevels
        : thinkingLevels.length > 0
          ? thinkingLevels
          : supportsThinking
            ? [...FALLBACK_THINKING_LEVELS]
            : [],
    supportsPerModelThinking:
      flag("supportsPerModelThinking", "supports_per_model_thinking") ?? true,
  };
}

/** 后端给出的上限（无则 null=无上限）；标题计数按此展示，达到上限的判定另见 maxEnabledFor。 */
function rawMaxEnabledFor(state: AgentState): number | null {
  const fromCaps = state.capabilities?.maxEnabledModels;
  if (typeof fromCaps === "number" && Number.isFinite(fromCaps) && fromCaps > 0) {
    return Math.trunc(fromCaps);
  }
  if (state.maxEnabledModels && state.maxEnabledModels > 0) return state.maxEnabledModels;
  return null;
}

function maxEnabledFor(state: AgentState): number {
  return rawMaxEnabledFor(state) ?? 10;
}

/** 构建补丁请求体：只含相对基线改动过的键（默认/Subagent 成对提交）。 */
function buildPatch(
  agent: string,
  state: AgentState,
): Record<string, unknown> {
  const caps = resolveCapabilities(state.capabilities);
  const draft = state.draft;
  const baseline = state.baselineDraft;
  const settings: Record<string, unknown> = {};
  const str = (v: string) => v.trim() || null;
  if (
    draft.defaultModel.trim() !== baseline.defaultModel.trim() ||
    draft.defaultThinkingLevel.trim() !== baseline.defaultThinkingLevel.trim()
  ) {
    if (caps.supportsDefaultModel) settings.defaultModel = str(draft.defaultModel);
    if (caps.supportsThinking) settings.defaultThinkingLevel = str(draft.defaultThinkingLevel);
  }
  if (
    draft.subagentModel.trim() !== baseline.subagentModel.trim() ||
    draft.subagentThinkingLevel.trim() !== baseline.subagentThinkingLevel.trim()
  ) {
    if (caps.supportsSubagentModel) settings.subagentModel = str(draft.subagentModel);
    if (caps.supportsSubagentModel && caps.supportsSubagentThinking) {
      settings.subagentThinkingLevel = str(draft.subagentThinkingLevel);
    }
  }
  if (draft.autoCompactEnabled !== baseline.autoCompactEnabled && caps.supportsCompactToggle) {
    settings.autoCompactEnabled =
      draft.autoCompactEnabled === "true" ? true : draft.autoCompactEnabled === "false" ? false : null;
  }
  if (caps.supportsCompactTrigger) {
    const next = parseTriggerValue(draft.autoCompactTriggerTokens);
    const prev = parseTriggerValue(baseline.autoCompactTriggerTokens);
    // 原始串不同但数值同（如仅空白差异）不算改动；数值不同才提交。
    if (next !== prev || (draft.autoCompactTriggerTokens.trim() !== baseline.autoCompactTriggerTokens.trim() && next !== prev)) {
      settings.autoCompactTriggerTokens = next;
    }
  }
  if (agent === "pi") {
    const enabledDraft = buildPiEnabledList(state);
    const enabledBaseline = buildPiEnabledList({
      ...state,
      piEnabledModels: state.piBaselineEnabledModels,
      piModelThinkingLevels: state.piBaselineModelThinkingLevels,
    });
    if (!sameEnabled(enabledDraft, enabledBaseline)) {
      settings.enabledModels = enabledDraft;
    }
    const thinkingDraft = buildPiThinkingMap(state);
    if (!sameThinking(thinkingDraft, state.piBaselineModelThinkingLevels)) {
      settings.modelThinkingLevels = thinkingDraft;
    }
  }
  return settings;
}

/** 某字段的 accounts 小字：磁盘差异（优先原生账户）与多账户不一致。 */
function accountHints(
  state: AgentState,
  field: AccountField,
): { diskValue: string | null; differCount: number | null } {
  const accounts = state.accounts;
  if (!accounts || accounts.length === 0) return { diskValue: null, differCount: null };
  const baselineRaw = (state.baselineDraft as unknown as Record<string, unknown>)[field];
  const baselineValue =
    field === "autoCompactTriggerTokens"
      ? parseTriggerValue(state.baselineDraft.autoCompactTriggerTokens)
      : field === "autoCompactEnabled"
        ? state.baselineDraft.autoCompactEnabled
        : typeof baselineRaw === "string"
          ? baselineRaw || null
          : null;
  // 磁盘差异：存在原生账户时只看原生账户（副本账户的盘上差值不误报）；无原生才看任一账户。
  let diskValue: string | null = null;
  const hasNative = accounts.some((a) => a.isNative);
  const candidates = hasNative ? accounts.filter((a) => a.isNative) : accounts;
  for (const account of candidates) {
    if (!account.disk) continue;
    const diskRaw = (account.disk as unknown as Record<string, unknown>)[field];
    const diskNorm = normalizedAccountValue(field, diskRaw);
    if (diskNorm === "") continue;
    const panelRaw =
      account.panel != null
        ? (account.panel as unknown as Record<string, unknown>)[field]
        : baselineValue;
    const panelNorm = normalizedAccountValue(field, panelRaw ?? baselineValue);
    // panel 字段缺失（null 且无 [[panel]]）时与基线值比对在 panelNorm 已回退基线。
    if (diskNorm !== panelNorm) {
      diskValue = formatAccountValue(diskRaw);
      break;
    }
  }
  // 多账户不一致：有效值 = panel 非空值，否则 disk 值，否则 panel 空值。
  const effectiveValues = new Set<string>();
  let considered = 0;
  for (const account of accounts) {
    const panelRaw =
      account.panel != null
        ? (account.panel as unknown as Record<string, unknown>)[field]
        : undefined;
    const panelNorm = normalizedAccountValue(field, panelRaw);
    let effective = panelNorm;
    if (effective === "" && account.disk) {
      effective = normalizedAccountValue(
        field,
        (account.disk as unknown as Record<string, unknown>)[field],
      );
    }
    effectiveValues.add(effective);
    considered += 1;
  }
  return {
    diskValue,
    differCount: effectiveValues.size > 1 ? considered : null,
  };
}

function isRecordValue(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function errorTextOf(body: Record<string, unknown>, status: number): string {
  if (typeof body.error === "string" && body.error !== "") return body.error;
  if (typeof body.message === "string" && body.message !== "") return body.message;
  return `HTTP ${status}`;
}

/**
 * Ovis `SettingsRow` 内部调用 `useSettings()` / `useT()`，无 Provider 时抛错。
 * 真实应用中 SettingsDialog 外层已有 `SettingsProvider`（seams 测试亦然），此时直接透传；
 * 直接渲染本页的单元测试未包 Provider，则在此补一个，避免整页崩溃。
 */
function SettingsProviderFallback({ children }: { children: ReactNode }) {
  try {
    useSettings();
  } catch {
    return <SettingsProvider>{children}</SettingsProvider>;
  }
  return <>{children}</>;
}

export function CodingHubModelsPage(props: CodingHubModelsPageProps) {
  return (
    <SettingsProviderFallback>
      <CodingHubModelsPageInner {...props} />
    </SettingsProviderFallback>
  );
}

function stateFromResult(
  agent: string,
  result: AgentDefaultRuntimeSettingsResponse,
  prev?: AgentState,
): AgentState {
  const draft = draftFrom(result.runtimeSettings);
  // pi 首选值保留在输入框中（不被实际生效/降档值覆盖），并作为基线。
  if (agent === "pi" && result.piEffective) {
    const piEff = result.piEffective;
    if (piEff.preferredDefaultModel) draft.defaultModel = piEff.preferredDefaultModel;
    if (piEff.preferredThinkingLevel) draft.defaultThinkingLevel = piEff.preferredThinkingLevel;
    if (piEff.preferredSubagentModel) draft.subagentModel = piEff.preferredSubagentModel;
    if (piEff.preferredSubagentThinkingLevel) {
      draft.subagentThinkingLevel = piEff.preferredSubagentThinkingLevel;
    }
  }
  const enabled = normalizeEnabledModels(result.runtimeSettings.enabledModels ?? []);
  const thinking = normalizeThinkingLevels(result.runtimeSettings.modelThinkingLevels ?? {});
  return {
    draft: { ...draft },
    baselineDraft: { ...draft },
    capabilities: result.capabilities,
    availableModels: result.availableModels,
    availableModelOptions: result.availableModelOptions ?? normalizeModelOptions(result.availableModels),
    reasoningLevelsByModel: result.reasoningLevelsByModel ?? {},
    maxEnabledModels: result.maxEnabledModels ?? null,
    accounts: agent === "pi" ? null : (result.accounts ?? null),
    loaded: true,
    loadError: null,
    piEffective: result.piEffective ?? null,
    modelsUpdatedAt: result.modelsUpdatedAt ?? result.updatedAt ?? null,
    piEnabledModels: cloneEnabled(enabled),
    piBaselineEnabledModels: cloneEnabled(enabled),
    piModelThinkingLevels: cloneThinking(thinking),
    piBaselineModelThinkingLevels: cloneThinking(thinking),
    piAddSearch: prev?.piAddSearch ?? "",
    piAddSelection: prev?.piAddSelection ?? "",
  };
}

function CodingHubModelsPageInner({
  watching = false,
  fetchImpl = fetch,
}: CodingHubModelsPageProps) {
  const t = useT();
  const [states, setStates] = useState<Record<string, AgentState>>(() => {
    const out: Record<string, AgentState> = {};
    for (const agent of MODEL_AGENTS) {
      out[agent] = {
        draft: emptyDraft(),
        baselineDraft: emptyDraft(),
        capabilities: null,
        availableModels: [],
        availableModelOptions: [],
        reasoningLevelsByModel: {},
        maxEnabledModels: null,
        accounts: null,
        loaded: false,
        loadError: null,
        piEffective: null,
        modelsUpdatedAt: null,
        piEnabledModels: [],
        piBaselineEnabledModels: [],
        piModelThinkingLevels: {},
        piBaselineModelThinkingLevels: {},
        piAddSearch: "",
        piAddSelection: "",
      };
    }
    return out;
  });
  const [retryingAgent, setRetryingAgent] = useState<string | null>(null);
  const [busyAgent, setBusyAgent] = useState<string | null>(null);
  const [messages, setMessages] = useState<Record<string, string>>({});
  const [errors, setErrors] = useState<Record<string, string>>({});
  const [opencodeRefreshing, setOpencodeRefreshing] = useState(false);
  const [opencodeStale, setOpencodeStale] = useState(false);
  const [opencodeRefreshError, setOpencodeRefreshError] = useState<string | null>(null);
  const opencodeRefreshingRef = useRef(false);
  const opencodeAutoRefreshRef = useRef(false);
  const [installedMap, setInstalledMap] = useState<Record<string, boolean> | null>(null);

  /**
   * 实时刷新 opencode 模型列表（POST .../refresh-models）。
   * 成功：替换候选列表并更新时间、清除旧列表提示；
   * 失败：保留已渲染的缓存列表与缓存更新时间不动，仅标记旧列表并附简短失败原因。
   */
  const refreshOpencode = useCallback(async () => {
    if (opencodeRefreshingRef.current) return;
    opencodeRefreshingRef.current = true;
    setOpencodeRefreshing(true);
    try {
      const result = await refreshAgentModels("opencode", fetchImpl);
      if (result.ok) {
        const updatedAt = result.modelsUpdatedAt ?? result.updatedAt ?? new Date().toISOString();
        setStates((prev) => {
          const current = prev["opencode"]!;
          return {
            ...prev,
            opencode: {
              ...current,
              availableModels: result.availableModels.length > 0 ? result.availableModels : current.availableModels,
              modelsUpdatedAt: updatedAt,
            },
          };
        });
        setOpencodeStale(false);
        setOpencodeRefreshError(null);
      } else {
        if (result.availableModels.length > 0 || result.modelsUpdatedAt || result.updatedAt) {
          setStates((prev) => {
            const current = prev["opencode"];
            if (!current) return prev;
            return {
              ...prev,
              opencode: {
                ...current,
                availableModels:
                  current.availableModels.length > 0
                    ? current.availableModels
                    : result.availableModels,
                modelsUpdatedAt:
                  current.modelsUpdatedAt ?? result.modelsUpdatedAt ?? result.updatedAt ?? null,
              },
            };
          });
        }
        setOpencodeStale(true);
        setOpencodeRefreshError(result.error ?? t("models.refreshFailed"));
      }
    } catch (err) {
      setOpencodeStale(true);
      setOpencodeRefreshError(err instanceof Error ? err.message : String(err));
    } finally {
      opencodeRefreshingRef.current = false;
      setOpencodeRefreshing(false);
    }
  }, [fetchImpl]);

  useEffect(() => {
    let cancelled = false;
    void (async () => {
      const editable = MODEL_AGENTS.filter((a) => a !== "omp");
      const settled = await Promise.all([
        fetchInstalledAgents(fetchImpl).catch(() => null),
        ...editable.map(async (agent) => {
          try {
            const result = await fetchAgentDefaultRuntimeSettings(agent, fetchImpl);
            return { agent, result, error: null as string | null };
          } catch (err) {
            return {
              agent,
              result: null as AgentDefaultRuntimeSettingsResponse | null,
              error: err instanceof Error ? err.message : String(err),
            };
          }
        }),
      ]);
      if (cancelled) return;
      const [installed, ...results] = settled;
      setInstalledMap(installed);
      setStates((prev) => {
        const next = { ...prev };
        results.forEach((entry) => {
          const agent = entry.agent;
          if (entry.result) {
            next[agent] = stateFromResult(agent, entry.result, prev[agent]);
          } else {
            next[agent] = {
              ...prev[agent]!,
              loaded: false,
              loadError: entry.error ?? t("models.loadFailed", { error: "" }),
              accounts: null,
            };
          }
        });
        return next;
      });
      const opencodeOk = results.some((e) => e.agent === "opencode" && e.result);
      // GET 缓存已先行渲染后，再自动实时刷新一次 opencode 模型（不阻塞缓存渲染）
      if (opencodeOk && !opencodeAutoRefreshRef.current) {
        opencodeAutoRefreshRef.current = true;
        void refreshOpencode();
      }
    })();
    return () => {
      cancelled = true;
    };
    // t 只在语言切换时变化，初次加载不因语言迟到而重跑（文案由渲染时 t 决定）。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [fetchImpl, refreshOpencode]);

  const retryLoad = useCallback(
    async (agent: string) => {
      if (watching || retryingAgent) return;
      setRetryingAgent(agent);
      try {
        const result = await fetchAgentDefaultRuntimeSettings(agent, fetchImpl);
        setStates((prev) => ({ ...prev, [agent]: stateFromResult(agent, result, prev[agent]) }));
        setMessages((prev) => ({ ...prev, [agent]: "" }));
        setErrors((prev) => ({ ...prev, [agent]: "" }));
      } catch (err) {
        const message = err instanceof Error ? err.message : String(err);
        setStates((prev) => ({
          ...prev,
          [agent]: { ...prev[agent]!, loaded: false, loadError: message },
        }));
      } finally {
        setRetryingAgent(null);
      }
    },
    [fetchImpl, retryingAgent, watching],
  );

  const candidatesFor = useCallback(
    (_agent: string, state: AgentState): string[] => {
      // 只用各 agent 自己报告的 availableModels（pi 的后端列表已含自定义
      // 供应商带 `<pid>/` 前缀的完整模型）；不再拼接 API 池模型，避免裸名与
      // 带前缀名重复出现在候选里（I-324）。
      const out: string[] = [];
      for (const model of state.availableModels) {
        if (model && !out.includes(model)) out.push(model);
      }
      return out;
    },
    [],
  );

  const updateDraft = useCallback((agent: string, patch: Partial<Draft>) => {
    setStates((prev) => ({
      ...prev,
      [agent]: { ...prev[agent]!, draft: { ...prev[agent]!.draft, ...patch } },
    }));
  }, []);

  const updatePiState = useCallback((agent: string, patch: Partial<AgentState>) => {
    setStates((prev) => ({ ...prev, [agent]: { ...prev[agent]!, ...patch } }));
  }, []);

  const updatePiStateWith = useCallback(
    (agent: string, fn: (state: AgentState) => Partial<AgentState>) => {
      setStates((prev) => {
        const current = prev[agent]!;
        return { ...prev, [agent]: { ...current, ...fn(current) } };
      });
    },
    [],
  );

  const onSave = async (agent: string) => {
    if (watching || busyAgent) return;
    const state = states[agent];
    if (!state || !state.loaded || state.loadError) return;
    const settings = buildPatch(agent, state) as AgentDefaultRuntimeSettings;
    if (Object.keys(settings).length === 0) return;
    setBusyAgent(agent);
    setMessages((prev) => ({ ...prev, [agent]: "" }));
    setErrors((prev) => ({ ...prev, [agent]: "" }));
    try {
      const result = await saveAgentDefaultRuntimeSettings(agent, settings, fetchImpl);
      if (result.ok) {
        // PUT 响应本身就是最新 GET 形态：优先直接用它重建该卡状态（含刷新后的
        // accounts panel/disk，避免只改本地 panel 而误报「终端里直接启动用的是旧值」）。
        // 缺 runtimeSettings 或（非 pi 时）accounts 等关键字段时，再重新 GET 一次刷新。
        const body = result.body;
        const hasRuntimeSettings = isRecordValue(body.runtimeSettings);
        const hasAccounts = agent === "pi" || Array.isArray(body.accounts);
        let rebuilt = false;
        if (hasRuntimeSettings && hasAccounts) {
          const normalized = normalizeAgentDefaultRuntimeSettingsResponse(body);
          setStates((prev) => ({
            ...prev,
            [agent]: stateFromResult(agent, normalized, prev[agent]),
          }));
          rebuilt = true;
        } else {
          try {
            const fresh = await fetchAgentDefaultRuntimeSettings(agent, fetchImpl);
            setStates((prev) => ({
              ...prev,
              [agent]: stateFromResult(agent, fresh, prev[agent]),
            }));
            rebuilt = true;
          } catch {
            rebuilt = false;
          }
        }
        if (!rebuilt) {
          // 刷新失败时兜底：新基线 = 当前草稿（保存按钮回到不可点），账户 panel 同步已提交字段。
          setStates((prev) => {
            const current = prev[agent]!;
            const accounts = current.accounts
              ? current.accounts.map((account) => ({
                  ...account,
                  panel: account.panel
                    ? {
                        ...account.panel,
                        ...Object.fromEntries(
                          Object.entries(settings as Record<string, unknown>).filter(([k]) =>
                            (ACCOUNT_FIELDS as readonly string[]).includes(k),
                          ),
                        ),
                      }
                    : account.panel,
                }))
              : current.accounts;
            return {
              ...prev,
              [agent]: {
                ...current,
                baselineDraft: { ...current.draft },
                piBaselineEnabledModels: cloneEnabled(buildPiEnabledList(current)),
                piBaselineModelThinkingLevels: cloneThinking(buildPiThinkingMap(current)),
                accounts,
              },
            };
          });
        }
        setMessages((prev) => ({ ...prev, [agent]: t("models.saved") }));
      } else {
        setErrors((prev) => ({
          ...prev,
          [agent]: t("models.saveFailed", { error: errorTextOf(result.body, result.status) }),
        }));
      }
    } catch (err) {
      setErrors((prev) => ({
        ...prev,
        [agent]: t("models.saveFailed", {
          error: err instanceof Error ? err.message : String(err),
        }),
      }));
    } finally {
      setBusyAgent(null);
    }
  };

  const thinkingOptions = (levels: string[], current: string): string[] => {
    const out = [...levels];
    if (current && !out.includes(current)) out.unshift(current);
    return out;
  };

  return (
      <section data-ch-models-page="1" aria-label={t("models.title")}>
        <h3>{t("models.title")}</h3>
        <p>{t("models.intro")}</p>
        {visibleAgentIds(MODEL_AGENTS, installedMap).map((agent) => {
          const state = states[agent]!;
          const isOmp = agent === "omp";
          const caps = resolveCapabilities(state.capabilities);
          const candidates = candidatesFor(agent, state);
          const draft = state.draft;
          const patch = isOmp ? {} : buildPatch(agent, state);
          const isDirty = Object.keys(patch).length > 0;
          const cardDisabled =
            watching || busyAgent === agent || !state.loaded || !!state.loadError || isOmp;
          // 差异小字并入该项 SettingsRow 的 description（标签下灰色小字），
          // 与原有说明（如「不支持…」）及两条差异提示用 ` · ` 合成一行，不再独立占行。
          const fieldDescription = (field: AccountField, extra?: string): ReactNode => {
            const hints =
              agent === "pi" ? { diskValue: null, differCount: null } : accountHints(state, field);
            const hasHints = Boolean(hints.diskValue || hints.differCount);
            if (!hasHints) return extra;
            return (
              <>
                {extra ? <span>{extra}</span> : null}
                {extra && hasHints ? " · " : null}
                {hints.diskValue ? (
                  <span data-model-disk-diff={field} data-models-disk-differs={field}>
                    {t("models.diskDiffers", { value: hints.diskValue })}
                  </span>
                ) : null}
                {hints.diskValue && hints.differCount ? " · " : null}
                {hints.differCount ? (
                  <span
                    data-model-accounts-differ={field}
                    data-model-accounts-diff={field}
                    data-models-accounts-differ={field}
                  >
                    {t("models.accountsDiffer", { count: hints.differCount })}
                  </span>
                ) : null}
              </>
            );
          };
          const piEntryIdList =
            agent === "pi"
              ? piEntryIds(state.piEnabledModels, state.piModelThinkingLevels)
              : [];
          const piMax = maxEnabledFor(state);
          const piTitleMax = rawMaxEnabledFor(state);
          const piAtMax = agent === "pi" && piEntryIdList.length >= piMax;
          const piAddCandidates =
            agent === "pi" ? candidates.filter((id) => !piEntryIdList.includes(id)) : [];
          // pi「添加」合并为单个 ModelCombobox（allowCustom=false）：打字只搜索，
          // 必须从候选里选中模型才回传 piAddSelection；手填文本不入选。
          const piEffectiveAddId =
            state.piAddSelection && piAddCandidates.includes(state.piAddSelection)
              ? state.piAddSelection
              : "";
          const piLevelsFor = (modelId: string): { levels: string[]; generic: boolean } => {
            const direct =
              state.reasoningLevelsByModel[modelId] ??
              state.availableModelOptions.find((o) => o.id === modelId)?.reasoningLevels ??
              null;
            if (direct && direct.length > 0) return { levels: direct, generic: false };
            const genericLevels =
              caps.perModelThinkingLevels.length > 0
                ? caps.perModelThinkingLevels
                : caps.thinkingLevels;
            return { levels: genericLevels, generic: true };
          };
          const opencodeUpdatedLocal =
            agent === "opencode" ? formatModelsUpdatedAt(state.modelsUpdatedAt) : null;
          if (isOmp) {
            return (
              <SettingsSection
                key={agent}
                title={AGENT_CAPABILITIES[agent]?.label ?? agent}
                icon={<AgentMark agent={agentMarkId(agent)} size={18} />}
                data-model-agent={agent}
                data-model-card={agent}
                disabled={true}
                disabledReason={<span data-model-omp-note="1">{t("models.ompNote")}</span>}
              />
            );
          }
          return (
            <SettingsSection
              key={agent}
              title={AGENT_CAPABILITIES[agent]?.label ?? agent}
              icon={<AgentMark agent={agentMarkId(agent)} size={18} />}
              data-model-agent={agent}
              data-model-card={agent}
              actions={
                agent === "opencode" ? (
                  <ActionButton
                    data-model-refresh="opencode"
                    disabled={watching || opencodeRefreshing}
                    onClick={() => void refreshOpencode()}
                  >
                    {opencodeRefreshing ? t("models.refreshing") : t("models.refresh")}
                  </ActionButton>
                ) : undefined
              }
              footer={
                <div className="ch-models-footer">
                  <span className="ch-models-backup-note" data-model-backup-note={agent}>
                    {backupNoteFor(agent, t)}
                  </span>
                  <ActionButton
                    variant="primary"
                    data-model-action="save"
                    data-model-save={agent}
                    disabled={cardDisabled || !isDirty}
                    onClick={() => void onSave(agent)}
                  >
                    {busyAgent === agent ? t("models.saving") : t("models.save")}
                  </ActionButton>
                </div>
              }
            >
                  {agent === "opencode" ? (
                    opencodeStale ? (
                      <div data-opencode-stale-models="1" role="status" className="ch-models-message">
                        {`${t("models.staleList")}${opencodeUpdatedLocal ? ` · ${t("models.updatedAt", { time: opencodeUpdatedLocal })}` : ""}${
                          opencodeRefreshError ? ` · ${opencodeRefreshError}` : ""
                        }`}
                      </div>
                    ) : opencodeUpdatedLocal ? (
                      <p data-opencode-models-updated-at="1" className="ch-models-message">
                        {t("models.updatedAt", { time: opencodeUpdatedLocal })}
                      </p>
                    ) : null
                  ) : null}
                  {state.loadError ? (
                    <div data-model-load-error={agent} role="alert" className="ch-models-message">
                      <span>{t("models.loadFailed", { error: state.loadError })}</span>{" "}
                      <ActionButton
                        data-model-retry={agent}
                        data-model-load-retry={agent}
                        disabled={watching || retryingAgent === agent}
                        onClick={() => void retryLoad(agent)}
                      >
                        {t("models.retry")}
                      </ActionButton>
                    </div>
                  ) : null}
                  {agent === "pi" && state.piEffective ? (
                    <>
                      {state.piEffective.defaultModelFallback ? (
                        <div
                          data-pi-effective-notice="default-model"
                          role="status"
                          className="ch-pi-effective-notice"
                        >
                          <span>{t("models.piDefaultFallback", { preferred: state.piEffective.preferredDefaultModel ?? "", effective: state.piEffective.effectiveDefaultModel ?? "" })}</span>
                          {state.piEffective.defaultModelNotice ? (
                            <span> {state.piEffective.defaultModelNotice}</span>
                          ) : null}
                        </div>
                      ) : state.piEffective.effectiveDefaultModel ? (
                        <p data-pi-effective-summary="default-model">
                          {t("models.piEffectiveDefault", { effective: state.piEffective.effectiveDefaultModel })}
                        </p>
                      ) : null}
                      {state.piEffective.thinkingLevelDowngraded ? (
                        <div
                          data-pi-effective-notice="thinking-level"
                          role="status"
                          className="ch-pi-effective-notice"
                        >
                          <span>{t("models.piThinkingDowngraded", { preferred: state.piEffective.preferredThinkingLevel ?? "", effective: state.piEffective.effectiveThinkingLevel ?? "" })}</span>
                          {state.piEffective.thinkingLevelNotice ? (
                            <span> {state.piEffective.thinkingLevelNotice}</span>
                          ) : null}
                        </div>
                      ) : null}
                      {state.piEffective.subagentModelFallback ? (
                        <div
                          data-pi-effective-notice="subagent-model"
                          role="status"
                          className="ch-pi-effective-notice"
                        >
                          <span>{t("models.piSubagentModelFallback", { preferred: state.piEffective.preferredSubagentModel ?? "", effective: state.piEffective.effectiveSubagentModel ?? "" })}</span>
                          {state.piEffective.subagentModelNotice ? (
                            <span> {state.piEffective.subagentModelNotice}</span>
                          ) : null}
                        </div>
                      ) : null}
                      {state.piEffective.subagentThinkingLevelDowngraded ? (
                        <div
                          data-pi-effective-notice="subagent-thinking"
                          role="status"
                          className="ch-pi-effective-notice"
                        >
                          <span>{t("models.piSubagentThinkingDowngraded", { preferred: state.piEffective.preferredSubagentThinkingLevel ?? "", effective: state.piEffective.effectiveSubagentThinkingLevel ?? "" })}</span>
                          {state.piEffective.subagentThinkingLevelNotice ? (
                            <span> {state.piEffective.subagentThinkingLevelNotice}</span>
                          ) : null}
                        </div>
                      ) : null}
                    </>
                  ) : null}
                  <SettingsRow
                    label={t("models.defaultModel")}
                    htmlFor={`ch-model-default-${agent}`}
                    description={fieldDescription("defaultModel")}
                  >
                    <ModelCombobox
                      id={`ch-model-default-${agent}`}
                      className="ch-settings-text-input"
                      inputProps={{
                        "data-model-default-model": agent,
                        "data-model-field": "defaultModel",
                      }}
                      value={draft.defaultModel}
                      options={candidates}
                      commitPolicy="strict"
                      disabled={cardDisabled || !caps.supportsDefaultModel}
                      onChange={(next) => updateDraft(agent, { defaultModel: next })}
                    />
                  </SettingsRow>

                  <SettingsRow
                    label={t("models.defaultThinking")}
                    htmlFor={`ch-model-default-thinking-${agent}`}
                    description={fieldDescription(
                      "defaultThinkingLevel",
                      !caps.supportsThinking ? t("models.thinkingUnsupported") : undefined,
                    )}
                  >
                    <select
                      id={`ch-model-default-thinking-${agent}`}
                      className="ch-settings-select"
                      data-model-default-thinking={agent}
                      data-model-field="defaultThinkingLevel"
                      value={draft.defaultThinkingLevel}
                      disabled={cardDisabled || !caps.supportsThinking}
                      onChange={(event) => updateDraft(agent, { defaultThinkingLevel: event.target.value })}
                    >
                      <option value="">{t("models.defaultOption")}</option>
                      {thinkingOptions(caps.thinkingLevels, draft.defaultThinkingLevel).map((level) => (
                        <option key={level} value={level}>{level}</option>
                      ))}
                    </select>
                  </SettingsRow>

                  <SettingsRow
                    label={t("models.subagentModel")}
                    htmlFor={`ch-model-subagent-model-${agent}`}
                    description={fieldDescription("subagentModel")}
                  >
                    <ModelCombobox
                      id={`ch-model-subagent-model-${agent}`}
                      className="ch-settings-text-input"
                      inputProps={{
                        "data-model-subagent-model": agent,
                        "data-model-field": "subagentModel",
                      }}
                      value={draft.subagentModel}
                      options={candidates}
                      commitPolicy="strict"
                      disabled={cardDisabled || !caps.supportsSubagentModel}
                      onChange={(next) => updateDraft(agent, { subagentModel: next })}
                    />
                  </SettingsRow>
                  <SettingsRow
                    label={t("models.subagentThinking")}
                    htmlFor={`ch-model-subagent-thinking-${agent}`}
                    description={fieldDescription(
                      "subagentThinkingLevel",
                      !caps.supportsSubagentModel || !caps.supportsSubagentThinking
                        ? t("models.subagentUnsupported")
                        : undefined,
                    )}
                  >
                    <select
                      id={`ch-model-subagent-thinking-${agent}`}
                      className="ch-settings-select"
                      data-model-subagent-thinking={agent}
                      data-model-field="subagentThinkingLevel"
                      value={draft.subagentThinkingLevel}
                      disabled={cardDisabled || !caps.supportsSubagentModel || !caps.supportsSubagentThinking}
                      onChange={(event) => updateDraft(agent, { subagentThinkingLevel: event.target.value })}
                    >
                      <option value="">{t("models.defaultOption")}</option>
                      {thinkingOptions(caps.subagentThinkingLevels, draft.subagentThinkingLevel).map((level) => (
                        <option key={level} value={level}>{level}</option>
                      ))}
                    </select>
                  </SettingsRow>

                  <SettingsRow
                    label={t("models.compactEnabled")}
                    htmlFor={`ch-model-compact-enabled-${agent}`}
                    description={fieldDescription("autoCompactEnabled")}
                  >
                    <select
                      id={`ch-model-compact-enabled-${agent}`}
                      className="ch-settings-select"
                      data-model-compact-enabled={agent}
                      data-model-field="autoCompactEnabled"
                      value={draft.autoCompactEnabled}
                      disabled={cardDisabled || !caps.supportsCompactToggle}
                      onChange={(event) => updateDraft(agent, { autoCompactEnabled: event.target.value })}
                    >
                      <option value="">{t("models.defaultOption")}</option>
                      <option value="true">{t("models.compactOn")}</option>
                      <option value="false">{t("models.compactOff")}</option>
                    </select>
                  </SettingsRow>
                  <SettingsRow
                    label={t("models.compactTriggerTokens")}
                    htmlFor={`ch-model-compact-trigger-tokens-${agent}`}
                    description={fieldDescription(
                      "autoCompactTriggerTokens",
                      !caps.supportsCompactToggle || !caps.supportsCompactTrigger
                        ? t("models.compactUnsupported")
                        : undefined,
                    )}
                  >
                    <input
                      id={`ch-model-compact-trigger-tokens-${agent}`}
                      type="number"
                      className="ch-settings-text-input"
                      data-model-compact-trigger-tokens={agent}
                      data-model-field="autoCompactTriggerTokens"
                      value={draft.autoCompactTriggerTokens}
                      disabled={cardDisabled || !caps.supportsCompactTrigger}
                      onChange={(event) => updateDraft(agent, { autoCompactTriggerTokens: event.target.value })}
                    />
                  </SettingsRow>

                  {agent === "pi" ? (
                    <>
                      <div
                        className="ch-pi-per-model-head"
                        data-model-pi-per-model="pi"
                        data-pi-per-model-thinking="pi"
                      >
                        <h4 data-pi-enabled-count="pi">
                          {piTitleMax != null
                            ? t("models.piPerModelTitle", { count: piEntryIdList.length, max: piTitleMax })
                            : t("models.piPerModelTitleNoMax", { count: piEntryIdList.length })}
                        </h4>
                        <p className="ch-pi-per-model-hint">{t("models.piPerModelHint")}</p>
                        {piAtMax ? (
                          <p data-pi-max-reached="pi" data-model-pi-max-reached="pi">
                            {t("models.piMaxReached", { count: piEntryIdList.length, max: piMax })}
                          </p>
                        ) : null}
                      </div>
                      {piEntryIdList.map((modelId, entryIndex) => {
                        const levelInfo = piLevelsFor(modelId);
                        const currentLevel = state.piModelThinkingLevels[modelId] ?? "";
                        const unavailable = !candidates.includes(modelId);
                        const entryNotes =
                          unavailable || levelInfo.generic ? (
                            <>
                              {unavailable ? (
                                <span data-pi-model-unavailable={modelId}>
                                  {t("models.unavailable")}
                                </span>
                              ) : null}
                              {unavailable && levelInfo.generic ? " " : null}
                              {levelInfo.generic ? (
                                <span data-pi-generic-levels={modelId}>
                                  {t("models.genericLevelsNote")}
                                </span>
                              ) : null}
                            </>
                          ) : undefined;
                        return (
                          <div
                            key={modelId}
                            className="ch-pi-model-entry-row"
                            data-pi-model-entry={modelId}
                            data-model-pi-model-entry={modelId}
                          >
                            <SettingsRow
                              wide
                              label={modelId}
                              htmlFor={`ch-pi-model-thinking-${agent}-${entryIndex}`}
                              description={entryNotes}
                            >
                              <span className="ch-pi-model-controls">
                            <select
                              id={`ch-pi-model-thinking-${agent}-${entryIndex}`}
                              className="ch-settings-select"
                              aria-label={t("models.piModelLevelLabel", { model: modelId })}
                              data-pi-model-thinking={modelId}
                              data-model-pi-model-thinking={modelId}
                              data-model-per-model-thinking={modelId}
                              value={currentLevel}
                              disabled={cardDisabled}
                              onChange={(event) =>
                                updatePiStateWith(agent, (current) => {
                                  const next = { ...current.piModelThinkingLevels };
                                  if (event.target.value === "") delete next[modelId];
                                  else next[modelId] = event.target.value;
                                  return { piModelThinkingLevels: next };
                                })
                              }
                            >
                              <option value="">
                                {t("models.followGlobalCurrent", {
                                  level:
                                    draft.defaultThinkingLevel.trim() ||
                                    t("models.defaultOption"),
                                })}
                              </option>
                              {thinkingOptions(levelInfo.levels, currentLevel).map((level) => (
                                <option key={level} value={level}>
                                  {level}
                                </option>
                              ))}
                            </select>
                            <ActionButton
                              aria-label={t("models.piRemoveModelLabel", { model: modelId })}
                              data-pi-model-remove={modelId}
                              data-model-pi-model-remove={modelId}
                              disabled={cardDisabled}
                              onClick={() =>
                                updatePiStateWith(agent, (current) => {
                                  const nextThinking = { ...current.piModelThinkingLevels };
                                  delete nextThinking[modelId];
                                  return {
                                    piEnabledModels: current.piEnabledModels.filter(
                                      (e) => e.id !== modelId,
                                    ),
                                    piModelThinkingLevels: nextThinking,
                                  };
                                })
                              }
                            >
                              {t("models.remove")}
                            </ActionButton>
                              </span>
                            </SettingsRow>
                          </div>
                        );
                      })}
                      <SettingsRow
                        wide
                        label={t("models.piAddModel")}
                        htmlFor={`ch-pi-model-search-${agent}`}
                      >
                        <span className="ch-pi-model-add-controls">
                        <ModelCombobox
                          id={`ch-pi-model-search-${agent}`}
                          className="ch-settings-text-input"
                          placeholder={t("models.piSearchPlaceholder")}
                          ariaLabel={t("models.piSearchPlaceholder")}
                          inputProps={{
                            "data-pi-model-search": "pi",
                            "data-model-pi-model-search": "pi",
                            "data-model-pi-search": "pi",
                            "data-pi-model-add-select": "pi",
                            "data-model-pi-model-add-select": "pi",
                            "data-pi-add-select": "pi",
                          }}
                          value={piEffectiveAddId}
                          options={piAddCandidates}
                          allowCustom={false}
                          disabled={cardDisabled || piAtMax}
                          onChange={(next) =>
                            updatePiState(agent, { piAddSelection: next, piAddSearch: "" })
                          }
                        />
                        <ActionButton
                          data-pi-model-add="pi"
                          data-model-pi-model-add="pi"
                          data-model-pi-add="pi"
                          disabled={cardDisabled || piAtMax || !piEffectiveAddId}
                          onClick={() =>
                            updatePiStateWith(agent, (current) => {
                              if (!piEffectiveAddId) return {};
                              if (piEntryIds(current.piEnabledModels, current.piModelThinkingLevels).includes(piEffectiveAddId)) {
                                return {};
                              }
                              return {
                                piEnabledModels: [...current.piEnabledModels, { id: piEffectiveAddId }],
                                piAddSearch: "",
                                piAddSelection: "",
                              };
                            })
                          }
                        >
                          {t("models.piAddModel")}
                        </ActionButton>
                        </span>
                      </SettingsRow>
                    </>
                  ) : null}

                  {messages[agent] ? (
                    <p role="status" className="ch-models-message">
                      {messages[agent]}
                    </p>
                  ) : null}
                  {errors[agent] ? (
                    <p role="alert" className="ch-models-message">
                      {errors[agent]}
                    </p>
                  ) : null}
            </SettingsSection>
          );
        })}
      </section>
  );
}
