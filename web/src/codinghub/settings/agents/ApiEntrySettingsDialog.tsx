/**
 * API 条目设置弹窗（Stage 135 S1b）。
 *
 * 对齐封箱参照（agent-panel）：
 * - ProfileFormModal.tsx:223-260  Claude [1M] 迁移与角色行（模型键/菜单显示名键）
 * - ProfileFormModal.tsx:580, 670  Codex codexModelConfigs 目录联动
 * - ProfileFormModal.tsx:1192      保存时同时写主模型 model
 * - ProfileFormModal.tsx:1841-1861 Claude claudeAuthMode（auth_token / api_key）
 * - ProfileFormModal.tsx:1989-2088 Codex model_provider / wire_api / 目录编辑器
 * - ProfileFormModal.tsx:2177-2225 Kimi Provider ID / 类型
 * - RuntimeSettingsModal.tsx:967-990 Claude enabledModels 恒 null、同步类卡回写并补主模型
 *
 * 两步保存：第 1 步 PUT /profiles/{id} 写 providerOptions 与 model（合并原 options，
 * 只覆盖本弹窗管理的键）；第 2 步 PUT /profiles/{id}/runtime-settings 写运行设置。
 * 第 1 步成功、第 2 步失败时保持弹窗打开并记住 step1Completed，重试只重发第 2 步；
 * 用户修改第 1 步字段会重置该状态。
 */
import { useEffect, useState, type JSX } from "react";

import { useT } from "../../../lib/i18n.ts";
import { collectSupportedEndpoints, filterModelsWithDefaultFallback, findCommandCodeClaudeViolation, formatEntryTimestamp as formatLocalTimestamp } from "./apiEntryModelFilter.ts";
import { ActionButton, SettingsSection, VendorBadge } from "../ui/index.ts";
import { CodingHubModal } from "../../ui/index.ts";
import {
  extractProfilePoolId,
  fetchApiPool,
  fetchProfileById,
  fetchProfileRuntimeSettings,
  poolEntryModels,
  updateProfile,
  updateProfileRuntimeSettings,
  type AgentProfile,
  type ApiPoolEntry,
} from "./api.ts";
import "./ApiEntrySettingsDialog.css";

export interface ApiEntrySettingsDialogProps {
  profileId: string;
  agent: string;
  poolEntryId?: string | null;
  onClose: () => void;
  onSaved?: () => void;
  /** 可选，便于测试注入 fetch，默认 globalThis.fetch */
  fetchImpl?: typeof fetch;
}

const ONE_M_MARKER = "[1M]";
/** Claude 第三方 API 卡可发送的思考等级（含 max）。 */
const CLAUDE_THINKING_LEVELS = ["low", "medium", "high", "xhigh", "max"];
const CODEX_GENERIC_THINKING_LEVELS = ["low", "medium", "high"];
const MANUAL_MODEL_OPTION_VALUE = "__manual__";

type ModelDetailsMap = Record<string, string[] | null>;

interface ClaudeTier {
  modelKey: string;
  nameKey: string | null;
  bare: string;
  name: string;
  oneM: boolean;
  manual: boolean;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return !!value && typeof value === "object" && !Array.isArray(value);
}

function stringValue(value: unknown): string {
  return typeof value === "string" ? value : "";
}

function dedup(values: string[]): string[] {
  const out: string[] = [];
  for (const value of values) {
    const trimmed = value.trim();
    if (trimmed !== "" && !out.includes(trimmed)) out.push(trimmed);
  }
  return out;
}

function stripOneM(value: string): string {
  return value.split(ONE_M_MARKER).join("").trim();
}

function parseTier(
  providerOptions: Record<string, string>,
  modelKey: string,
  nameKey: string | null,
  legacyOneM: boolean,
): ClaudeTier {
  const raw = providerOptions[modelKey] ?? "";
  const hasMarker = raw.includes(ONE_M_MARKER);
  return {
    modelKey,
    nameKey,
    bare: stripOneM(raw),
    name: nameKey ? (providerOptions[nameKey] ?? "") : "",
    oneM: hasMarker || (legacyOneM && raw.trim() !== ""),
    manual: false,
  };
}

function stringList(value: unknown): string[] {
  if (!Array.isArray(value)) return [];
  const out: string[] = [];
  for (const item of value) {
    if (typeof item === "string" && item !== "" && !out.includes(item)) out.push(item);
    else if (isRecord(item)) {
      const id = stringValue(item.id) || stringValue(item.name);
      if (id !== "" && !out.includes(id)) out.push(id);
    }
  }
  return out;
}

function enabledFromRuntime(raw: unknown): { ids: string[]; labels: Record<string, string> } {
  const labels: Record<string, string> = {};
  if (!Array.isArray(raw)) return { ids: [], labels };
  const ids: string[] = [];
  for (const item of raw) {
    if (typeof item === "string" && item !== "" && !ids.includes(item)) {
      ids.push(item);
    } else if (isRecord(item)) {
      const id = stringValue(item.id) || stringValue(item.name);
      if (id !== "" && !ids.includes(id)) {
        ids.push(id);
        if (typeof item.label === "string" && item.label !== "") labels[id] = item.label;
      }
    }
  }
  return { ids, labels };
}

function codexConfigsFromOptions(raw: string | undefined): Record<string, Record<string, unknown>> {
  const out: Record<string, Record<string, unknown>> = {};
  if (!raw) return out;
  try {
    const parsed: unknown = JSON.parse(raw);
    if (!Array.isArray(parsed)) return out;
    for (const item of parsed) {
      if (isRecord(item) && typeof item.id === "string" && item.id !== "") out[item.id] = item;
    }
  } catch {
    // 损坏的 JSON 按空目录处理，不阻塞弹窗。
  }
  return out;
}

/**
 * 逐模型思考等级明细解析（阶段 137 S3）：
 * 来源形态 modelDetails / availableModels / models 数组，元素为
 * `{ id, reasoningLevels | reasoning_levels }`（null 表示供应商未提供该模型等级）。
 * 比较键先去掉 `[1M]` 后缀。
 */
function modelDetailsFromArray(raw: unknown): ModelDetailsMap {
  const out: ModelDetailsMap = {};
  if (!Array.isArray(raw)) return out;
  for (const item of raw) {
    if (!isRecord(item)) continue;
    const id = stripOneM(stringValue(item.id) || stringValue(item.name) || stringValue(item.model));
    if (id === "") continue;
    if (!("reasoningLevels" in item) && !("reasoning_levels" in item)) continue;
    const levelsRaw = item.reasoningLevels ?? item.reasoning_levels;
    out[id] = Array.isArray(levelsRaw) ? dedup(levelList(levelsRaw)) : null;
  }
  return out;
}

function collectModelDetails(value: unknown, depth = 0): ModelDetailsMap {
  if (depth > 4) return {};
  if (Array.isArray(value)) return modelDetailsFromArray(value);
  if (!isRecord(value)) return {};
  let out: ModelDetailsMap = {};
  for (const key of ["modelDetails", "model_details", "availableModels", "available_models", "models"]) {
    if (Array.isArray(value[key])) out = { ...out, ...modelDetailsFromArray(value[key]) };
  }
  for (const key of ["runtimeSettings", "entry", "poolEntry", "pool", "data", "result"]) {
    if (isRecord(value[key])) out = { ...out, ...collectModelDetails(value[key], depth + 1) };
  }
  return out;
}

/** 容错提取刷新响应中的池条目字段（顶层 / entry / poolEntry / pool / data）。 */
function poolFieldsFromBody(body: unknown): {
  models: string[] | null;
  modelsUpdatedAt: string;
  modelsStale: boolean | null;
  name: string;
  vendorId: string;
  modelDetails: ModelDetailsMap;
} {
  const candidates: Record<string, unknown>[] = [];
  if (isRecord(body)) {
    candidates.push(body);
    for (const key of ["entry", "poolEntry", "pool", "data"]) {
      if (isRecord(body[key])) candidates.push(body[key] as Record<string, unknown>);
    }
  }
  let models: string[] | null = null;
  let modelsUpdatedAt = "";
  let modelsStale: boolean | null = null;
  let name = "";
  let vendorId = "";
  for (const record of candidates) {
    if (models === null && Array.isArray(record.models)) models = stringList(record.models);
    if (modelsUpdatedAt === "" && (typeof record.modelsUpdatedAt === "string" || typeof record.modelsUpdatedAt === "number")) {
      modelsUpdatedAt = String(record.modelsUpdatedAt);
    }
    if (modelsStale === null && typeof record.modelsStale === "boolean") modelsStale = record.modelsStale;
    if (name === "" && typeof record.name === "string") name = record.name;
    if (vendorId === "" && typeof record.vendorId === "string") vendorId = record.vendorId;
  }
  return { models, modelsUpdatedAt, modelsStale, name, vendorId, modelDetails: collectModelDetails(body) };
}

/** 阶段 136 R1 #2：统一检测已选/已映射模型是否已从可用列表消失（初次载入、重开与弹窗内刷新共用）。 */
function computeVanishedIds(
  selected: readonly string[],
  available: readonly string[],
  hasKnownCatalog: boolean,
): string[] {
  if (!hasKnownCatalog) return [];
  const availSet = new Set(available.map((id) => stripOneM(id)));
  return dedup(
    selected
      .map((id) => stripOneM(id))
      .filter((bare) => bare !== "" && !availSet.has(bare)),
  );
}

function capabilityBool(capabilities: Record<string, unknown>, key: string): boolean | undefined {
  const value = capabilities[key];
  return typeof value === "boolean" ? value : undefined;
}

function levelList(value: unknown): string[] {
  if (!Array.isArray(value)) return [];
  return value.filter((item): item is string => typeof item === "string" && item !== "");
}

const CLAUDE_TIERS: Array<{ labelKey: string; modelKey: string; nameKey: string | null }> = [
  { labelKey: "agents.tierOpus", modelKey: "claudeOpusModel", nameKey: "claudeOpusModelName" },
  { labelKey: "agents.tierSonnet", modelKey: "claudeSonnetModel", nameKey: "claudeSonnetModelName" },
  { labelKey: "agents.tierHaiku", modelKey: "claudeHaikuModel", nameKey: "claudeHaikuModelName" },
  { labelKey: "agents.tierFable", modelKey: "claudeFableModel", nameKey: "claudeFableModelName" },
  { labelKey: "apiEntryDialog.tierSmallFast", modelKey: "claudeSmallFastModel", nameKey: null },
];

export function ApiEntrySettingsDialog(props: ApiEntrySettingsDialogProps): JSX.Element {
  const { profileId, agent, poolEntryId, onClose, onSaved, fetchImpl } = props;
  const t = useT();
  const isClaude = agent === "claude";
  const isCodex = agent === "codex";
  const isKimi = agent === "kimi";

  const [loading, setLoading] = useState(true);
  const [saving, setSaving] = useState(false);
  const [refreshing, setRefreshing] = useState(false);
  const [originalProviderOptions, setOriginalProviderOptions] = useState<Record<string, string>>({});
  const [capabilities, setCapabilities] = useState<Record<string, unknown>>({});
  const [effectivePoolId, setEffectivePoolId] = useState("");
  const [poolName, setPoolName] = useState("");
  const [poolVendorId, setPoolVendorId] = useState("");
  const [availableModels, setAvailableModels] = useState<string[]>([]);
  const [modelsUpdatedAt, setModelsUpdatedAt] = useState("");
  const [modelsStale, setModelsStale] = useState(false);
  const [vanishedIds, setVanishedIds] = useState<string[]>([]);
  const [tiers, setTiers] = useState<ClaudeTier[]>([]);
  const [claudeAuthMode, setClaudeAuthMode] = useState("auth_token");
  const [codexModelProvider, setCodexModelProvider] = useState("");
  const [codexWireApi, setCodexWireApi] = useState("");
  const [codexConfigs, setCodexConfigs] = useState<Record<string, Record<string, unknown>>>({});
  const [kimiProviderId, setKimiProviderId] = useState("moonshot");
  const [kimiProviderType, setKimiProviderType] = useState("kimi");
  const [enabledIds, setEnabledIds] = useState<string[]>([]);
  const [enabledLabels, setEnabledLabels] = useState<Record<string, string>>({});
  const [customIds, setCustomIds] = useState<string[]>([]);
  const [customModelInput, setCustomModelInput] = useState("");
  const [defaultModel, setDefaultModel] = useState("");
  const [defaultThinkingLevel, setDefaultThinkingLevel] = useState("");
  const [subagentModel, setSubagentModel] = useState("");
  const [subagentThinkingLevel, setSubagentThinkingLevel] = useState("");
  const [autoCompactEnabled, setAutoCompactEnabled] = useState(false);
  const [autoCompactTriggerTokens, setAutoCompactTriggerTokens] = useState("");
  const [step1Completed, setStep1Completed] = useState(false);
  const [partialError, setPartialError] = useState(false);
  const [validationError, setValidationError] = useState<string | null>(null);
  const [saveError, setSaveError] = useState<string | null>(null);
  const [refreshError, setRefreshError] = useState<string | null>(null);
  const [modelDetails, setModelDetails] = useState<ModelDetailsMap>({});
  const [endpointsByModel, setEndpointsByModel] = useState<Record<string, string[]>>({});
  const [refreshFetchedCount, setRefreshFetchedCount] = useState<number | null>(null);

  useEffect(() => {
    let cancelled = false;
    void (async () => {
      const [profileRes, runtimeRes] = await Promise.all([
        fetchProfileById(profileId, fetchImpl),
        fetchProfileRuntimeSettings(profileId, fetchImpl),
      ]);
      if (cancelled) return;
      const profile: AgentProfile | null = profileRes.profile;
      const providerOptions: Record<string, string> = profile?.providerOptions ?? {};
      const poolId = poolEntryId ?? (profile ? extractProfilePoolId(profile) : "");
      setEffectivePoolId(poolId ?? "");
      setOriginalProviderOptions(providerOptions);
      setCapabilities(runtimeRes.ok ? runtimeRes.capabilities : {});

      const runtime = runtimeRes.ok
        ? runtimeRes.runtimeSettings
        : ((profile?.runtimeSettings ?? {}) as Record<string, unknown>);
      const runtimeRecord = runtime as Record<string, unknown>;
      // 逐模型等级明细：运行设置体（含 runtimeSettings.availableModels 逐模型字段）+ 档案运行设置兜底。
      let initialModelDetails: ModelDetailsMap = { ...collectModelDetails(runtimeRecord), ...collectModelDetails(runtimeRes.body as unknown), ...collectModelDetails(profileRes.body as unknown), ...collectModelDetails((profile?.runtimeSettings ?? {}) as Record<string, unknown>) };
      let initialEndpoints: Record<string, string[]> = { ...collectSupportedEndpoints(runtimeRecord), ...collectSupportedEndpoints(runtimeRes.body), ...collectSupportedEndpoints(profileRes.body), ...collectSupportedEndpoints(profile?.runtimeSettings) };
      const defaultModelInit =
        stringValue(runtimeRecord.defaultModel) || stringValue(profile?.model) || "";
      setDefaultModel(defaultModelInit);
      setDefaultThinkingLevel(stringValue(runtimeRecord.defaultThinkingLevel));
      setSubagentModel(stringValue(runtimeRecord.subagentModel));
      setSubagentThinkingLevel(stringValue(runtimeRecord.subagentThinkingLevel));
      setAutoCompactEnabled(runtimeRecord.autoCompactEnabled === true);
      setAutoCompactTriggerTokens(
        typeof runtimeRecord.autoCompactTriggerTokens === "number" &&
          Number.isFinite(runtimeRecord.autoCompactTriggerTokens)
          ? String(runtimeRecord.autoCompactTriggerTokens)
          : "",
      );

      const legacyOneM = providerOptions.claudeEnable1mSuffix === "true";
      const initTiers = CLAUDE_TIERS.map((row) => parseTier(providerOptions, row.modelKey, row.nameKey, legacyOneM));
      setTiers(initTiers);
      setClaudeAuthMode(providerOptions.claudeAuthMode || "auth_token");
      setCodexModelProvider(providerOptions.codexModelProvider ?? "");
      setCodexWireApi(providerOptions.codexWireApi ?? "");
      const parsedCodexConfigs = codexConfigsFromOptions(providerOptions.codexModelConfigs);
      setCodexConfigs(parsedCodexConfigs);
      setKimiProviderId(providerOptions.kimiProviderId?.trim() ? providerOptions.kimiProviderId : "moonshot");
      setKimiProviderType(providerOptions.kimiProviderType || "kimi");

      // 阶段 136 R1 #3：初始启用状态顺序 runtimeSettings.enabledModels → codexModelConfigs 全部目录项 → 默认模型。
      const parsedEnabled = enabledFromRuntime(runtimeRecord.enabledModels);
      let initEnabledIds: string[] = [];
      if (Array.isArray(runtimeRecord.enabledModels)) {
        initEnabledIds = parsedEnabled.ids;
        setEnabledLabels(parsedEnabled.labels);
      } else if (isCodex && Object.keys(parsedCodexConfigs).length > 0) {
        initEnabledIds = Object.keys(parsedCodexConfigs);
      } else if (!isClaude && defaultModelInit !== "") {
        initEnabledIds = [defaultModelInit];
      }
      setEnabledIds(initEnabledIds);

      let models = runtimeRes.availableModels ?? [];
      let loadedVendorId = "";
      let loadedUpdatedAt = "";
      let loadedStale = false;
      if (poolId) {
        try {
          const poolRes = await fetchApiPool(fetchImpl);
          if (!cancelled) {
            const entry: ApiPoolEntry | undefined = poolRes.entries.find((item) => item.id === poolId);
            if (entry) {
              const entryRecord = entry as Record<string, unknown>;
              const poolModels = poolEntryModels(entry);
              setPoolName(stringValue(entryRecord.name) || entry.label || "");
              loadedVendorId = stringValue(entryRecord.vendorId);
              setPoolVendorId(loadedVendorId);
              if (typeof entryRecord.modelsUpdatedAt === "string" || typeof entryRecord.modelsUpdatedAt === "number") {
                loadedUpdatedAt = String(entryRecord.modelsUpdatedAt);
                setModelsUpdatedAt(loadedUpdatedAt);
              }
              loadedStale = entryRecord.modelsStale === true;
              setModelsStale(loadedStale);
              initialModelDetails = { ...initialModelDetails, ...collectModelDetails(entryRecord) };
              initialEndpoints = { ...initialEndpoints, ...collectSupportedEndpoints(entryRecord) };
              // 阶段 136 R2（C593）：池条目已刷新过（modelsUpdatedAt 非空）时一律以池列表为准（空列表也算），仅从未刷新过才回落。
              if (loadedUpdatedAt !== "" || poolModels.length > 0) {
                models = poolModels;
              }
            }
          }
        } catch {
          // 池拉取失败不阻塞弹窗：可用模型回退运行设置下发列表。
        }
      }
      if (!cancelled) {
        setModelDetails(initialModelDetails);
        setEndpointsByModel(initialEndpoints);
        setAvailableModels(filterModelsWithDefaultFallback(models, loadedVendorId, agent, initialEndpoints, defaultModelInit));
        const subagentModelInit = stringValue(runtimeRecord.subagentModel);
        const initSelected = dedup([
          ...initTiers.map((tier) => tier.bare),
          ...initEnabledIds,
          defaultModelInit,
          subagentModelInit,
        ]);
        const hasKnownCatalog = models.length > 0 || (loadedUpdatedAt !== "" && !loadedStale);
        setVanishedIds(computeVanishedIds(initSelected, models, hasKnownCatalog));
        if (!profileRes.ok) {
          setSaveError(
            t("apiEntryDialog.saveFailed", {
              err: profileRes.error ?? `HTTP ${profileRes.status}`,
            }),
          );
        }
        setLoading(false);
      }
    })();
    return () => {
      cancelled = true;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [profileId, poolEntryId, fetchImpl, agent]);

  const touchStep1 = () => {
    if (step1Completed) {
      setStep1Completed(false);
      setPartialError(false);
    }
  };

  const toggleEnabled = (id: string, checked: boolean) => {
    if (isCodex) touchStep1();
    setEnabledIds((prev) =>
      checked ? (prev.includes(id) ? prev : [...prev, id]) : prev.filter((item) => item !== id),
    );
  };

  const addCustomModel = () => {
    const id = customModelInput.trim();
    if (id === "") return;
    if (isCodex) touchStep1();
    setCustomIds((prev) => (prev.includes(id) ? prev : [...prev, id]));
    setEnabledIds((prev) => (prev.includes(id) ? prev : [...prev, id]));
    setCustomModelInput("");
  };

  const onRefreshModels = async () => {
    if (!effectivePoolId || refreshing) return;
    setRefreshing(true);
    setRefreshError(null);
    setRefreshFetchedCount(null);
    try {
      const impl = fetchImpl ?? globalThis.fetch;
      const res = await impl(
        `/_panel/api/v1/api-pool/${encodeURIComponent(effectivePoolId)}/refresh-models`,
        { method: "POST", credentials: "same-origin" },
      );
      let body: unknown = null;
      try {
        body = await res.json();
      } catch {
        body = null;
      }
      const ok = typeof res.ok === "boolean" ? res.ok : res.status >= 200 && res.status < 300;
      if (!ok) {
        const err =
          isRecord(body) && typeof body.error === "string" && body.error !== ""
            ? body.error
            : `HTTP ${res.status}`;
        setRefreshError(t("apiEntryDialog.refreshFailed", { err }));
        return;
      }
      const fields = poolFieldsFromBody(body);
      const nextModels = fields.models ?? availableModels;
      // 只替换可用模型列表：已选映射 / 已启用 / 默认 / 子代理一律保留原样。
      const selected = dedup([...tiers.map((tier) => tier.bare), ...enabledIds, defaultModel, subagentModel]);
      const nextEndpoints = { ...endpointsByModel, ...collectSupportedEndpoints(body) };
      setEndpointsByModel(nextEndpoints);
      setAvailableModels(filterModelsWithDefaultFallback(nextModels, fields.vendorId || poolVendorId, agent, nextEndpoints, defaultModel));
      if (Object.keys(fields.modelDetails).length > 0) {
        setModelDetails((prev) => ({ ...prev, ...fields.modelDetails }));
      }
      setRefreshFetchedCount(nextModels.length);
      if (fields.modelsUpdatedAt !== "") setModelsUpdatedAt(fields.modelsUpdatedAt);
      setModelsStale(fields.modelsStale ?? false);
      if (fields.name !== "") setPoolName(fields.name);
      if (fields.vendorId !== "") setPoolVendorId(fields.vendorId);
      setVanishedIds(computeVanishedIds(selected, nextModels, true));
    } catch (err) {
      setRefreshError(
        t("apiEntryDialog.refreshFailed", {
          err: err instanceof Error ? err.message : String(err),
        }),
      );
    } finally {
      setRefreshing(false);
    }
  };

  const buildStep1Payload = (): Record<string, unknown> => {
    const merged: Record<string, string> = { ...originalProviderOptions };
    if (isClaude) {
      // 全局 1M 开关已被逐档开关取代（对齐 7318 迁移逻辑）。
      delete merged.claudeEnable1mSuffix;
      for (const tier of tiers) {
        const bare = tier.bare.trim();
        const stored = bare === "" ? "" : tier.oneM ? `${bare}${ONE_M_MARKER}` : bare;
        if (stored === "") delete merged[tier.modelKey];
        else merged[tier.modelKey] = stored;
        if (tier.nameKey) {
          const name = tier.name.trim();
          if (name === "") delete merged[tier.nameKey];
          else merged[tier.nameKey] = tier.name;
        }
      }
      merged.claudeAuthMode = claudeAuthMode;
    }
    if (isCodex) {
      const provider = codexModelProvider.trim();
      if (provider === "") delete merged.codexModelProvider;
      else merged.codexModelProvider = provider;
      if (codexWireApi === "") delete merged.codexWireApi;
      else merged.codexWireApi = codexWireApi;
      const configs = enabledIds.map((id) => ({ ...(codexConfigs[id] ?? {}), id }));
      if (configs.length > 0) merged.codexModelConfigs = JSON.stringify(configs);
      else delete merged.codexModelConfigs;
    }
    if (isKimi) {
      const providerId = kimiProviderId.trim();
      if (providerId === "") delete merged.kimiProviderId;
      else merged.kimiProviderId = providerId;
      merged.kimiProviderType = kimiProviderType;
    }
    const payload: Record<string, unknown> = { providerOptions: merged };
    const trimmedDefault = defaultModel.trim();
    if (isClaude) payload.model = trimmedDefault;
    else if (trimmedDefault !== "") payload.model = trimmedDefault;
    return payload;
  };

  const buildStep2Payload = (): Record<string, unknown> => {
    let enabledModels: Array<{ id: string; label?: string }> | null;
    if (isClaude) {
      // 对齐 RuntimeSettingsModal.tsx:967：Claude 恒为 null。
      enabledModels = null;
    } else {
      const effectiveIds = [...enabledIds];
      if (isCodex) {
        const trimmedDefault = defaultModel.trim();
        if (trimmedDefault !== "" && !effectiveIds.includes(trimmedDefault)) {
          effectiveIds.push(trimmedDefault);
        }
      }
      enabledModels = effectiveIds.map((id) =>
        enabledLabels[id] ? { id, label: enabledLabels[id] } : { id },
      );
    }
    const triggerRaw = autoCompactTriggerTokens.trim();
    const triggerNumber = triggerRaw === "" ? null : Number(triggerRaw);
    return {
      defaultModel: defaultModel.trim() === "" ? null : defaultModel.trim(),
      defaultThinkingLevel: defaultThinkingLevel === "" ? null : defaultThinkingLevel,
      subagentModel: subagentModel.trim() === "" ? null : subagentModel.trim(),
      subagentThinkingLevel: subagentThinkingLevel === "" ? null : subagentThinkingLevel,
      enabledModels,
      autoCompactEnabled,
      autoCompactTriggerTokens:
        triggerNumber !== null && Number.isFinite(triggerNumber) ? triggerNumber : null,
    };
  };

  const onSave = async () => {
    if (saving || loading) return;
    setValidationError(null);
    setSaveError(null);
    const ccViolation = findCommandCodeClaudeViolation(poolVendorId, [defaultModel, subagentModel, ...enabledIds, ...tiers.map((tier) => tier.bare)]);
    if (ccViolation) { setValidationError(ccViolation); return; }
    if (isCodex && enabledIds.length === 0 && defaultModel.trim() === "") {
      setValidationError(t("apiEntryDialog.validationCodexEmpty"));
      return;
    }
    setSaving(true);
    let step1Done = step1Completed;
    try {
      if (!step1Done) {
        const step1Res = await updateProfile(profileId, buildStep1Payload(), fetchImpl);
        if (!step1Res.ok) {
          setSaveError(
            t("apiEntryDialog.saveFailed", {
              err: step1Res.error ?? `HTTP ${step1Res.status}`,
            }),
          );
          return;
        }
        step1Done = true;
        setStep1Completed(true);
      }
      const step2Res = await updateProfileRuntimeSettings(
        profileId,
        buildStep2Payload() as Parameters<typeof updateProfileRuntimeSettings>[1],
        fetchImpl,
      );
      if (!step2Res.ok) {
        setStep1Completed(true);
        setPartialError(true);
        return;
      }
      setPartialError(false);
      onSaved?.();
      onClose();
    } catch (err) {
      if (step1Done) {
        setStep1Completed(true);
        setPartialError(true);
      } else {
        setSaveError(
          t("apiEntryDialog.saveFailed", {
            err: err instanceof Error ? err.message : String(err),
          }),
        );
      }
    } finally {
      setSaving(false);
    }
  };

  const showThinking =
    capabilityBool(capabilities, "supportsThinking") !== false &&
    capabilityBool(capabilities, "supportsGlobalThinking") !== false;
  const showSubagentSection = capabilityBool(capabilities, "supportsSubagentModel") !== false;
  const showSubagentThinking = capabilityBool(capabilities, "supportsSubagentThinking") !== false;
  const showAutoCompact =
    capabilityBool(capabilities, "supportsAutoCompact") !== false &&
    capabilityBool(capabilities, "supportsAutoCompactToggle") !== false;
  const genericThinkingLevelsFor = (kind: "default" | "subagent"): string[] => {
    if (isClaude) return [...CLAUDE_THINKING_LEVELS];
    if (isCodex) return [...CODEX_GENERIC_THINKING_LEVELS];
    const capsLevels =
      kind === "subagent"
        ? levelList(capabilities.subagentThinkingLevels).length > 0
          ? levelList(capabilities.subagentThinkingLevels)
          : levelList(capabilities.thinkingLevels)
        : levelList(capabilities.thinkingLevels);
    return capsLevels.length > 0 ? capsLevels : ["low", "medium", "high"];
  };

  /**
   * 阶段 137 S3：选项 = 模型支持等级 ∩ agent 可发送等级。
   * Claude 与第三方可发送集取交集；Codex 仅在模型明确支持时才列出其等级
   * （none/minimal/ultra/persistent 等未经模型明细声明的等级不列）；
   * 无模型级数据（null / 缺失）时回落该 agent 通用档并标记 generic。
   */
  const resolveThinkingLevels = (
    modelId: string,
    kind: "default" | "subagent",
  ): { levels: string[]; generic: boolean } => {
    const bare = stripOneM(modelId.trim());
    const detail =
      bare !== "" && Object.prototype.hasOwnProperty.call(modelDetails, bare)
        ? modelDetails[bare]
        : undefined;
    if (Array.isArray(detail) && detail.length > 0) {
      if (isClaude) {
        const filtered = CLAUDE_THINKING_LEVELS.filter((level) => detail.includes(level));
        if (filtered.length > 0) return { levels: filtered, generic: false };
      } else {
        return { levels: dedup(detail), generic: false };
      }
    }
    return { levels: genericThinkingLevelsFor(kind), generic: true };
  };

  const defaultThinkingInfo = resolveThinkingLevels(defaultModel, "default");
  const subagentThinkingInfo = resolveThinkingLevels(subagentModel, "subagent");
  const thinkingLevels = defaultThinkingInfo.levels;
  const subagentThinkingLevels = subagentThinkingInfo.levels;
  const defaultThinkingUnsupported =
    defaultThinkingLevel !== "" && !thinkingLevels.includes(defaultThinkingLevel);
  const subagentThinkingUnsupported =
    subagentThinkingLevel !== "" && !subagentThinkingLevels.includes(subagentThinkingLevel);

  // Claude 五档全空（都跟随默认）时无已映射模型：默认/subagent 候选回落全部可用模型，
  // 否则 enabledModels 等价为空会误标黄；只要有一档填了映射仍以已映射模型为准。
  const hasAnyTierMapping = tiers.some((tier) => tier.bare.trim() !== "");
  const downstreamCandidates = isClaude
    ? hasAnyTierMapping
      ? dedup(
          tiers.flatMap((tier) => {
            const bare = tier.bare.trim();
            if (!bare) return [];
            return tier.oneM ? [`${bare}[1M]`, bare] : [bare];
          }),
        )
      : dedup(availableModels)
    : dedup(enabledIds);
  const isDownstreamCandidate = (value: string): boolean => {
    const bare = stripOneM(value);
    return downstreamCandidates.some((candidate) => stripOneM(candidate) === bare);
  };
  const emptyRefreshed = !loading && !modelsStale && modelsUpdatedAt !== "" && availableModels.length === 0;
  const stale = !loading && (modelsStale || (availableModels.length === 0 && modelsUpdatedAt === ""));
  const controlsDisabled = loading || saving;
  const renderLevelOptions = (levels: string[], current: string) => {
    const options = levels.includes(current) || current === "" ? levels : [current, ...levels];
    return options.map((level) => (
      <option key={level} value={level}>
        {level}
      </option>
    ));
  };

  const renderModelSelectOptions = (candidates: string[], current: string, allowEmpty: boolean) => {
    const options =
      current !== "" && !candidates.includes(current) ? [current, ...candidates] : candidates;
    return (
      <>
        {allowEmpty && <option value="">{t("apiEntryDialog.followDefault")}</option>}
        {options.map((model) => (
          <option key={model} value={model}>
            {model}
          </option>
        ))}
      </>
    );
  };

  const renderVanished = (id: string) =>
    id !== "" && vanishedIds.includes(stripOneM(id)) ? (
      <span data-model-vanished="1" className="ch-api-entry-dialog-vanished-badge">
        {t("apiEntryDialog.modelVanished")}
      </span>
    ) : null;

  const renderEnabledChecklist = () => {
    const candidates = dedup([...availableModels, ...enabledIds, ...customIds]);
    return (
      <>
        <div className="ch-api-entry-dialog-model-list">
          {candidates.length === 0 && (
            <span className="ch-api-entry-dialog-muted">{t("apiEntryDialog.noAvailableModels")}</span>
          )}
          {candidates.map((id) => (
            <label key={id} className="ch-api-entry-dialog-model-row" data-enabled-model={id}>
              <input
                type="checkbox"
                data-field="enabledModels"
                data-model-id={id}
                checked={enabledIds.includes(id)}
                disabled={controlsDisabled}
                onChange={(event) => toggleEnabled(id, event.target.checked)}
              />
              <span>{id}</span>
              {renderVanished(id)}
            </label>
          ))}
        </div>
        <div className="ch-api-entry-dialog-row">
          <input
            type="text"
            className="ch-api-entry-dialog-input"
            data-field="customModelId"
            aria-label={t("apiEntryDialog.customModelPlaceholder")}
            placeholder={t("apiEntryDialog.customModelPlaceholder")}
            value={customModelInput}
            disabled={controlsDisabled}
            onChange={(event) => setCustomModelInput(event.target.value)}
            onKeyDown={(event) => {
              if (event.key === "Enter") {
                event.preventDefault();
                addCustomModel();
              }
            }}
          />
          <ActionButton
            data-api-dialog-action="add-custom-model"
            disabled={controlsDisabled || customModelInput.trim() === ""}
            onClick={addCustomModel}
          >
            {t("apiEntryDialog.addCustomModel")}
          </ActionButton>
        </div>
      </>
    );
  };

  const title = t("agents.settingsTitle");

  return (
    <CodingHubModal
      ariaLabel={title}
      onClose={onClose}
      busy={saving}
      className="ch-api-entry-dialog-panel"
      desktopMaxWidth="760px"
      backdropClassName="ch-api-entry-dialog-backdrop"
      dialogProps={{ "data-api-entry-settings-dialog": "1" }}
    >
        <div className="ch-api-entry-dialog-header">
          <h2 className="ch-api-entry-dialog-title">{title}</h2>
          <ActionButton data-api-dialog-action="close" onClick={onClose}>
            {t("apiEntryDialog.close")}
          </ActionButton>
        </div>

        {loading && <p className="ch-api-entry-dialog-muted">{t("agents.loading")}</p>}
        {saveError !== null && (
          <p role="alert" data-api-dialog-error="1" className="ch-api-entry-dialog-error">
            {saveError}
          </p>
        )}
        {partialError && (
          <p role="alert" data-api-dialog-partial-error="1" className="ch-api-entry-dialog-partial">
            {t("apiEntryDialog.partialError")}
          </p>
        )}
        {validationError !== null && (
          <p role="alert" data-api-dialog-validation-error="1" className="ch-api-entry-dialog-error">
            {validationError}
          </p>
        )}

        <div className="ch-api-entry-dialog-body">
          <SettingsSection
            title={t("apiEntryDialog.availableModels")}
            nested
            sectionId="available-models"
            dataSection="available-models"
            actions={
              <ActionButton
                data-api-dialog-action="refresh-models"
                disabled={controlsDisabled || refreshing || effectivePoolId === ""}
                onClick={() => void onRefreshModels()}
              >
                {t("apiEntryDialog.refreshModels")}
              </ActionButton>
            }
          >
            <div className="ch-api-entry-dialog-row">
              <VendorBadge vendorId={poolVendorId || agent} label={poolName || undefined} />
              <span className="ch-api-entry-dialog-muted">
                {t("apiPool.modelsCount", { count: availableModels.length })}
              </span>
              <span className="ch-api-entry-dialog-muted">
                {t("agents.apiEntrySourcePool")}:{" "}
                {poolName !== "" ? poolName : effectivePoolId !== "" ? effectivePoolId : t("apiEntryDialog.noSourcePool")}
              </span>
              {modelsUpdatedAt !== "" && (
                <span className="ch-api-entry-dialog-muted" title={modelsUpdatedAt}>
                  {t("apiEntryDialog.modelsUpdatedAt", { time: formatLocalTimestamp(modelsUpdatedAt) })}
                </span>
              )}
            </div>
            {refreshError !== null && (
              <p role="alert" data-api-dialog-refresh-error="1" className="ch-api-entry-dialog-error">
                {refreshError}
              </p>
            )}
            {refreshFetchedCount !== null && (
              <p role="status" data-api-dialog-refresh-success="1" className="ch-api-entry-dialog-refresh-success">
                {t("apiEntryDialog.fetchedModelsCount", { count: refreshFetchedCount })}
              </p>
            )}
            {stale && (
              <div data-api-dialog-stale="1" className="ch-api-entry-dialog-stale">
                {t("apiEntryDialog.staleHint")}
              </div>
            )}
            {emptyRefreshed && (
              <div data-api-dialog-empty-upstream="1" className="ch-api-entry-dialog-stale">
                {t("apiEntryDialog.upstreamEmptyModels")}
              </div>
            )}
          </SettingsSection>

          <SettingsSection
            title={t("apiEntryDialog.enabledModels")}
            nested
            sectionId="enabled-models"
            dataSection="enabled-models"
          >
            {isClaude && (
              <>
                {tiers.map((tier, index) => {
                  const row = CLAUDE_TIERS[index]!;
                  const availableBare = dedup(availableModels.map((model) => stripOneM(model)));
                  const currentMissing =
                    tier.bare !== "" && !availableBare.includes(stripOneM(tier.bare));
                  return (
                    <div key={tier.modelKey} className="ch-api-entry-dialog-tier-row" data-tier={tier.modelKey}>
                      <span className="ch-api-entry-dialog-tier-label">{t(row.labelKey)}</span>
                      {tier.nameKey && (
                        <input
                          type="text"
                          className="ch-api-entry-dialog-input"
                          data-field={tier.nameKey}
                          aria-label={t("apiEntryDialog.displayName")}
                          placeholder={t("apiEntryDialog.menuNamePlaceholder")}
                          value={tier.name}
                          disabled={controlsDisabled}
                          onChange={(event) => {
                            touchStep1();
                            setTiers((prev) =>
                              prev.map((item, i) => (i === index ? { ...item, name: event.target.value } : item)),
                            );
                          }}
                        />
                      )}
                      {tier.manual ? (
                        <>
                          <input
                            type="text"
                            className="ch-api-entry-dialog-input"
                            data-field={tier.modelKey}
                            data-tier-manual-input={tier.modelKey}
                            placeholder={t("apiEntryDialog.tierModelPlaceholder")}
                            value={tier.bare}
                            disabled={controlsDisabled}
                            onChange={(event) => {
                              touchStep1();
                              const next = stripOneM(event.target.value);
                              setTiers((prev) =>
                                prev.map((item, i) => (i === index ? { ...item, bare: next } : item)),
                              );
                            }}
                          />
                          <ActionButton
                            data-tier-select-mode={tier.modelKey}
                            disabled={controlsDisabled}
                            onClick={() => {
                              touchStep1();
                              setTiers((prev) =>
                                prev.map((item, i) => (i === index ? { ...item, manual: false } : item)),
                              );
                            }}
                          >
                            {t("apiEntryDialog.selectFromList")}
                          </ActionButton>
                        </>
                      ) : (
                        <select
                          className="ch-api-entry-dialog-select"
                          data-field={tier.modelKey}
                          data-tier-model-select={tier.modelKey}
                          value={tier.bare}
                          disabled={controlsDisabled}
                          onChange={(event) => {
                            touchStep1();
                            if (event.target.value === MANUAL_MODEL_OPTION_VALUE) {
                              setTiers((prev) =>
                                prev.map((item, i) => (i === index ? { ...item, manual: true } : item)),
                              );
                            } else {
                              const next = stripOneM(event.target.value);
                              setTiers((prev) =>
                                prev.map((item, i) =>
                                  i === index ? { ...item, bare: next, manual: false } : item,
                                ),
                              );
                            }
                          }}
                        >
                          <option value="">{t("apiEntryDialog.followDefault")}</option>
                          {currentMissing && (
                            <option value={tier.bare}>
                              {`${tier.bare} · ${t("apiEntryDialog.modelNotInAvailableList")}`}
                            </option>
                          )}
                          {availableModels.map((model) => {
                            const bare = stripOneM(model);
                            if (bare === "") return null;
                            return (
                              <option key={model} value={bare}>
                                {model}
                              </option>
                            );
                          })}
                          <option value={MANUAL_MODEL_OPTION_VALUE}>
                            {t("apiEntryDialog.manualInput")}
                          </option>
                        </select>
                      )}
                      <label className="ch-api-entry-dialog-onem">
                        <input
                          type="checkbox"
                          data-field={`${tier.modelKey}1m`}
                          data-tier-one-m={tier.modelKey}
                          checked={tier.oneM}
                          disabled={controlsDisabled}
                          onChange={(event) => {
                            touchStep1();
                            setTiers((prev) =>
                              prev.map((item, i) => (i === index ? { ...item, oneM: event.target.checked } : item)),
                            );
                          }}
                        />
                        <span>[1M]</span>
                      </label>
                      {renderVanished(tier.bare)}
                    </div>
                  );
                })}
                <div className="ch-api-entry-dialog-row">
                  <label className="ch-api-entry-dialog-field">
                    <span className="ch-api-entry-dialog-field-label">{t("agents.claudeAuthMode")}</span>
                    <select
                      className="ch-api-entry-dialog-select"
                      data-field="claudeAuthMode"
                      value={claudeAuthMode}
                      disabled={controlsDisabled}
                      onChange={(event) => {
                        touchStep1();
                        setClaudeAuthMode(event.target.value);
                      }}
                    >
                      <option value="auth_token">auth_token</option>
                      <option value="api_key">api_key</option>
                    </select>
                  </label>
                </div>
              </>
            )}
            {isCodex && (
              <div className="ch-api-entry-dialog-row">
                <label className="ch-api-entry-dialog-field">
                  <span className="ch-api-entry-dialog-field-label">{t("apiEntryDialog.codexModelProvider")}</span>
                  <input
                    type="text"
                    className="ch-api-entry-dialog-input"
                    data-field="codexModelProvider"
                    value={codexModelProvider}
                    disabled={controlsDisabled}
                    onChange={(event) => {
                      touchStep1();
                      setCodexModelProvider(event.target.value);
                    }}
                  />
                </label>
                <label className="ch-api-entry-dialog-field">
                  <span className="ch-api-entry-dialog-field-label">{t("apiEntryDialog.codexWireApi")}</span>
                  <select
                    className="ch-api-entry-dialog-select"
                    data-field="codexWireApi"
                    value={codexWireApi}
                    disabled={controlsDisabled}
                    onChange={(event) => {
                      touchStep1();
                      setCodexWireApi(event.target.value);
                    }}
                  >
                    <option value="">{t("apiEntryDialog.thinkingDefault")}</option>
                    <option value="responses">responses</option>
                    <option value="chat">chat</option>
                  </select>
                </label>
              </div>
            )}
            {isKimi && (
              <div className="ch-api-entry-dialog-row">
                <label className="ch-api-entry-dialog-field">
                  <span className="ch-api-entry-dialog-field-label">{t("apiEntryDialog.kimiProviderId")}</span>
                  <input
                    type="text"
                    className="ch-api-entry-dialog-input"
                    data-field="kimiProviderId"
                    value={kimiProviderId}
                    disabled={controlsDisabled}
                    onChange={(event) => {
                      touchStep1();
                      setKimiProviderId(event.target.value);
                    }}
                  />
                </label>
                <label className="ch-api-entry-dialog-field">
                  <span className="ch-api-entry-dialog-field-label">{t("apiEntryDialog.kimiProviderType")}</span>
                  <select
                    className="ch-api-entry-dialog-select"
                    data-field="kimiProviderType"
                    value={kimiProviderType}
                    disabled={controlsDisabled}
                    onChange={(event) => {
                      touchStep1();
                      setKimiProviderType(event.target.value);
                    }}
                  >
                    <option value="kimi">kimi</option>
                    <option value="openai_legacy">openai_legacy</option>
                    <option value="anthropic">anthropic</option>
                  </select>
                </label>
              </div>
            )}
            {!isClaude && renderEnabledChecklist()}
          </SettingsSection>

          <SettingsSection
            title={t("agents.defaultModel")}
            nested
            sectionId="default-model"
            dataSection="default-model"
          >
            <div className="ch-api-entry-dialog-row">
              <label className="ch-api-entry-dialog-field">
                <span className="ch-api-entry-dialog-field-label">{t("agents.defaultModel")}</span>
                <select
                  className="ch-api-entry-dialog-select"
                  data-field="defaultModel"
                  value={defaultModel}
                  disabled={controlsDisabled}
                  onChange={(event) => {
                    touchStep1();
                    setDefaultModel(event.target.value);
                  }}
                >
                  <option value="">{t("apiEntryDialog.thinkingDefault")}</option>
                  {renderModelSelectOptions(downstreamCandidates, defaultModel, false)}
                </select>
              </label>
              {defaultModel !== "" && !isDownstreamCandidate(defaultModel) && (
                <span data-model-not-enabled="1" className="ch-api-entry-dialog-warning-text">
                  {t("apiEntryDialog.modelNotEnabled")}
                </span>
              )}
              {showThinking && (
                <label className="ch-api-entry-dialog-field">
                  <span className="ch-api-entry-dialog-field-label">{t("agents.defaultThinking")}</span>
                  <select
                    className="ch-api-entry-dialog-select"
                    data-field="defaultThinkingLevel"
                    value={defaultThinkingLevel}
                    disabled={controlsDisabled}
                    onChange={(event) => setDefaultThinkingLevel(event.target.value)}
                  >
                    <option value="">{t("apiEntryDialog.thinkingDefault")}</option>
                    {renderLevelOptions(thinkingLevels, defaultThinkingLevel)}
                  </select>
                </label>
              )}
            </div>
            {showThinking && defaultThinkingInfo.generic && (
              <p data-thinking-generic="1" className="ch-api-entry-dialog-thinking-note">
                {t("apiEntryDialog.thinkingGenericFallback")}
              </p>
            )}
            {showThinking && defaultThinkingUnsupported && (
              <p
                role="alert"
                data-thinking-unsupported="1"
                className="ch-api-entry-dialog-thinking-unsupported"
              >
                {t("apiEntryDialog.thinkingUnsupported")}
              </p>
            )}
            {isClaude && defaultThinkingLevel === "max" && (
              <p data-claude-max-note="1" className="ch-api-entry-dialog-thinking-note">
                {t("apiEntryDialog.claudeMaxFixed")}
              </p>
            )}
          </SettingsSection>

          {showSubagentSection && (
            <SettingsSection
              title={t("agents.subagentModel")}
              nested
              sectionId="subagent-model"
              dataSection="subagent-model"
            >
              <div className="ch-api-entry-dialog-row">
                <label className="ch-api-entry-dialog-field">
                  <span className="ch-api-entry-dialog-field-label">{t("agents.subagentModel")}</span>
                  <select
                    className="ch-api-entry-dialog-select"
                    data-field="subagentModel"
                    value={subagentModel}
                    disabled={controlsDisabled}
                    onChange={(event) => setSubagentModel(event.target.value)}
                  >
                    {renderModelSelectOptions(downstreamCandidates, subagentModel, true)}
                  </select>
                </label>
                {subagentModel !== "" && !isDownstreamCandidate(subagentModel) && (
                  <span data-subagent-not-enabled="1" className="ch-api-entry-dialog-warning-text">
                    {t("apiEntryDialog.modelNotEnabled")}
                  </span>
                )}
                {showSubagentThinking && (
                  <label className="ch-api-entry-dialog-field">
                    <span className="ch-api-entry-dialog-field-label">{t("agents.subagentThinking")}</span>
                    <select
                      className="ch-api-entry-dialog-select"
                      data-field="subagentThinkingLevel"
                      value={subagentThinkingLevel}
                      disabled={controlsDisabled}
                      onChange={(event) => setSubagentThinkingLevel(event.target.value)}
                    >
                      <option value="">{t("apiEntryDialog.thinkingDefault")}</option>
                      {renderLevelOptions(subagentThinkingLevels, subagentThinkingLevel)}
                    </select>
                  </label>
                )}
              </div>
              {showSubagentThinking && subagentThinkingInfo.generic && (
                <p data-subagent-thinking-generic="1" className="ch-api-entry-dialog-thinking-note">
                  {t("apiEntryDialog.thinkingGenericFallback")}
                </p>
              )}
              {showSubagentThinking && subagentThinkingUnsupported && (
                <p
                  role="alert"
                  data-subagent-thinking-unsupported="1"
                  className="ch-api-entry-dialog-thinking-unsupported"
                >
                  {t("apiEntryDialog.thinkingUnsupported")}
                </p>
              )}
              {isClaude && subagentThinkingLevel === "max" && (
                <p data-claude-max-note="subagent" className="ch-api-entry-dialog-thinking-note">
                  {t("apiEntryDialog.claudeMaxFixed")}
                </p>
              )}
            </SettingsSection>
          )}

          {showAutoCompact && (
            <SettingsSection
              title={t("agents.autoCompact")}
              nested
              sectionId="auto-compact"
              dataSection="auto-compact"
            >
              <div className="ch-api-entry-dialog-row">
                <label className="ch-api-entry-dialog-field">
                  <input
                    type="checkbox"
                    data-field="autoCompactEnabled"
                    checked={autoCompactEnabled}
                    disabled={controlsDisabled}
                    onChange={(event) => setAutoCompactEnabled(event.target.checked)}
                  />
                  <span className="ch-api-entry-dialog-field-label">{t("agents.autoCompact")}</span>
                </label>
                <label className="ch-api-entry-dialog-field">
                  <span className="ch-api-entry-dialog-field-label">{t("agents.autoCompactTrigger")}</span>
                  <input
                    type="text"
                    inputMode="numeric"
                    className="ch-api-entry-dialog-input"
                    data-field="autoCompactTriggerTokens"
                    value={autoCompactTriggerTokens}
                    disabled={controlsDisabled}
                    onChange={(event) => setAutoCompactTriggerTokens(event.target.value)}
                  />
                </label>
              </div>
            </SettingsSection>
          )}
        </div>

        <div className="ch-api-entry-dialog-footer">
          <ActionButton data-api-dialog-action="cancel" disabled={saving} onClick={onClose}>
            {t("agents.cancel")}
          </ActionButton>
          <ActionButton
            variant="primary"
            data-api-dialog-action="save"
            disabled={controlsDisabled}
            onClick={() => void onSave()}
          >
            {t("agents.save")}
          </ActionButton>
        </div>
    </CodingHubModal>
  );
}
