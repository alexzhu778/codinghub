import { useCallback, useEffect, useRef, useState } from "react";
import "./agents.css";

import { AgentMark } from "../../../components/AgentMark.tsx";
import { SettingsRow, Toggle } from "../../../components/SettingsControls.tsx";
import { useT, type Translate } from "../../../lib/i18n.ts";
import { useSettings } from "../../../lib/settings.ts";
import { copyText, selectContents } from "../../../lib/clipboard.ts";
import { startAccountLogin } from "../../login/loginPoller.ts";
import {
  AccountRow,
  ActionButton,
  ExpandableAgentRow,
  SettingsSection,
  VendorBadge,
  agentMarkId,
  type AccountBadge,
} from "../ui/index.ts";
import {
  bindApiPool,
  checkProfile,
  createAccount,
  createApiPoolAgentEntry,
  deleteProfile,
  extractProfilePoolId,
  fetchAgentEnvSummary,
  fetchApiEnvironment,
  fetchApiPool,
  fetchEngines,
  fetchGlobalRuntimeSettings,
  fetchOmpProviders, fetchPiProviders,
  fetchProfiles,
  formatEnvProviderLabel,
  mountApiEnvironment,
  pollPiAuthCheck,
  renameProfile,
  startAgentLoginTerminal,
  refreshAgentEnv,
  startOpencodeLoginTerminal,
  startPiLoginTerminal,
  PI_OAUTH_PROVIDERS,
  isBuiltinHostProfile,
  isHostDefaultProfile,
  poolEntryModels,
  profileAuthKind,
  profileDefaultModel,
  profileHintText,
  profilePath,
  profileStatusText,
  type AgentEnvSummary,
  type AgentProfile,
  type ApiEnvironment,
  type ApiPoolEntry,
  type EngineInfo,
  type EnvSummaryItem,
  type OmpProviderEntry,
} from "./api.ts";
import {
  accessGroupOf,
  hasThirdPartyApiSection,
  usesEnvSummarySection,
} from "./accessGroup.ts";
import {
  isUserVendorId,
  sortByAgentDisplayOrder,
} from "./displayOrder.ts";
import {
  fetchVendorPresets,
  presetProtocolUrls,
  type VendorPresetView,
} from "../apipool/api.ts";
import {
  PI_NATIVE_BUILTIN_IDS,
  VENDOR_PRESETS,
  type VendorPreset,
} from "../apipool/vendorRegistry.ts";
import { ApiEntrySettingsDialog } from "./ApiEntrySettingsDialog.tsx";
import { CodingHubModal } from "../../ui/index.ts";
import { sortAuthProfiles } from "../../usage/model.ts";
import { AGENT_CAPABILITY_LIST, type AgentCapability } from "./capabilities.ts";

export interface CodingHubAgentsPageProps {
  watching: boolean;
  onOpenPane: (paneId: string) => void;
  onCloseSettings: () => void;
}

const READONLY_EXISTING_AGENTS = new Set(["opencode", "gemini", "devin", "copilot", "muse"]);

function errorTextOf(error: string | null, status: number): string {
  return error ?? `HTTP ${status}`;
}

/** C568-reply：仅这三家在预设表中有接入地址，其余 agent 仅 custom 池条目可选。 */
const PRESET_ADDRESS_AGENTS = new Set(["claude", "codex"]);

export type ApiEntryBlockReason = "no-preset" | "missing-url" | null;

/**
 * 从 API 池添加条目时的可选性（C568-reply）：
 * kimi/grok/copilot/muse 无预设地址，非 custom 一律禁用；
 * custom 缺对应协议地址（claude 需 anthropic，其余需 openai）同样禁用。
 */
export function apiEntryBlockReason(
  agentId: string,
  entry: ApiPoolEntry,
  vendorPresets?: readonly VendorPresetView[],
): ApiEntryBlockReason {
  const vendorId = entry.vendorId ?? "";
  const isCustom = vendorId === "custom";
  // 用户自定义供应商（user-*）与 custom 同样按协议地址可用性判断，但走预设供应商路径。
  const isUser = isUserVendorId(vendorId);
  if (!PRESET_ADDRESS_AGENTS.has(agentId) && !isCustom && !isUser) return "no-preset";
  if (isCustom || isUser) {
    const preset = vendorPresets?.find((p) => p.id === vendorId);
    const presetUrls = preset ? presetProtocolUrls(preset) : { anthropic: "", openai: "" };
    const anthropic =
      entry.customUrls?.anthropic ?? entry.anthropicUrl ?? presetUrls.anthropic ?? "";
    const openai = entry.customUrls?.openai ?? entry.openaiUrl ?? presetUrls.openai ?? "";
    const baseUrl = entry.baseUrl ?? "";
    // 无任何显式协议地址时，条目 baseUrl 作为兜底地址（旧 custom 条目形态）。
    const hasExplicit = anthropic.trim() !== "" || openai.trim() !== "";
    if (agentId === "claude") {
      const url = anthropic.trim() !== "" ? anthropic : !hasExplicit ? baseUrl : "";
      if (url.trim() === "") return "missing-url";
    } else {
      const url = openai.trim() !== "" ? openai : !hasExplicit ? baseUrl : "";
      if (url.trim() === "") return "missing-url";
    }
  }
  return null;
}

/** 池条目端点文案：baseUrl 优先，其次 custom 协议地址，最后 endpointId。 */
function poolEndpointText(entry: ApiPoolEntry | undefined): string {
  if (!entry) return "";
  const candidates = [
    entry.baseUrl,
    entry.customUrls?.openai,
    entry.openaiUrl,
    entry.customUrls?.anthropic,
    entry.anthropicUrl,
    entry.endpointId,
  ];
  for (const candidate of candidates) {
    if (typeof candidate === "string" && candidate.trim() !== "") return candidate.trim();
  }
  return "";
}

/** 池条目原始地址文案（不含 endpointId 兜底）：baseUrl 优先，其次 custom 协议地址。 */
function poolRawUrlText(entry: ApiPoolEntry | undefined): string {
  if (!entry) return "";
  const candidates = [
    entry.baseUrl,
    entry.customUrls?.openai,
    entry.openaiUrl,
    entry.customUrls?.anthropic,
    entry.anthropicUrl,
  ];
  for (const candidate of candidates) {
    if (typeof candidate === "string" && candidate.trim() !== "") return candidate.trim();
  }
  return "";
}

/**
 * C676 / I-331：pi 条目是否属于 Pi 自带供应商——条目自身 piNativeBuiltin 为真，
 * 或 providerId 命中 Pi 原生内置集合（zai-coding-cn / zai / deepseek / kimi-coding /
 * opencode-go / opencode / moonshotai / moonshotai-cn），或服务端预设 / 本地注册表
 * 中对应变体的 pi 绑定为自带（piNativeBuiltin 或 providerId 命中）。
 */
function isPiBuiltInPoolEntry(
  entry: ApiPoolEntry,
  vendorPresets?: readonly VendorPresetView[],
): boolean {
  const flag = entry.piNativeBuiltin ?? entry.pi_native_builtin;
  if (flag === true || flag === "true") return true;
  const providerCandidates: unknown[] = [
    entry.providerId,
    entry.provider_id,
    entry.provider,
    entry.vendorId,
  ];
  for (const candidate of providerCandidates) {
    if (typeof candidate === "string" && PI_NATIVE_BUILTIN_IDS.has(candidate)) return true;
  }
  const presetLists: readonly (readonly VendorPreset[])[] = [
    (vendorPresets ?? []) as readonly VendorPreset[],
    VENDOR_PRESETS,
  ];
  for (const presets of presetLists) {
    const preset = presets.find((p) => p.id === entry.vendorId);
    const variant = preset?.variants.find((v) => v.id === entry.endpointId);
    const binding = variant?.pi;
    if (!binding) continue;
    if (binding.piNativeBuiltin === true) return true;
    if (binding.providerId && PI_NATIVE_BUILTIN_IDS.has(binding.providerId)) return true;
  }
  return false;
}

/**
 * Agent 页端点文案：pi 卡片有自定义地址照常显示该地址；无地址且为 Pi 自带供应商时
 * 显示「使用 pi 自带地址」（不显示空白或报错）；其余沿用 poolEndpointText 口径。
 */
function poolEndpointTextForAgent(
  entry: ApiPoolEntry,
  agentId: string,
  vendorPresets: readonly VendorPresetView[],
  t: Translate,
): string {
  const rawUrl = poolRawUrlText(entry);
  if (rawUrl !== "") return rawUrl;
  if (agentId === "pi" && isPiBuiltInPoolEntry(entry, vendorPresets)) {
    return t("agents.piBuiltInEndpoint");
  }
  return poolEndpointText(entry);
}

/** 检测状态 → AccountRow 徽标（只按规范化状态枚举判色，详情文字不参与分类）。 */
export function statusBadgeFor(
  rawStatus: string,
  profileId: string,
  t: Translate,
  explicitDetail?: string,
): AccountBadge | null {
  const raw = rawStatus.trim();
  if (raw === "") return null;
  const spaceIdx = raw.search(/\s/);
  const statusToken = (spaceIdx === -1 ? raw : raw.slice(0, spaceIdx)).toLowerCase();
  const inlineDetail = spaceIdx === -1 ? "" : raw.slice(spaceIdx).trim();
  const detail = (explicitDetail ?? inlineDetail).trim();
  const dataAttr = { "data-profile-status": profileId };
  if (
    statusToken === "valid" ||
    statusToken === "success" ||
    statusToken === "passed" ||
    statusToken === "ok"
  ) {
    return {
      label: detail !== "" ? t("agents.statusValidWithDetail", { detail }) : t("agents.statusValid"),
      tone: "success",
      dataAttr,
    };
  }
  if (
    statusToken === "invalid" ||
    statusToken === "expired" ||
    statusToken === "failed" ||
    statusToken === "error"
  ) {
    return {
      label: detail !== "" ? t("agents.statusInvalidWithDetail", { detail }) : t("agents.statusInvalid"),
      tone: "danger",
      dataAttr,
    };
  }
  if (statusToken === "warning" || statusToken === "warn") {
    return { label: detail !== "" ? `${statusToken} ${detail}` : raw, tone: "warning", dataAttr };
  }
  return { label: detail !== "" ? `${raw} ${detail}`.trim() : raw, tone: "neutral", dataAttr };
}

interface PiUnbindPending {
  cap: AgentCapability;
  entry: ApiPoolEntry;
  nextPoolIds: string[];
  defaultModel: string;
  subagentModel: string;
}

export function CodingHubAgentsPage(props: {
  watching: boolean;
  onOpenPane: (paneId: string) => void;
  onCloseSettings: () => void;
}) {
  const { onOpenPane, onCloseSettings } = props;
  const watching = props.watching === true;
  const t = useT(); const { settings, update } = useSettings();

  const [profiles, setProfiles] = useState<AgentProfile[]>([]);
  const [engines, setEngines] = useState<Record<string, EngineInfo>>({});
  const [poolEntries, setPoolEntries] = useState<ApiPoolEntry[]>([]);
  const [bindings, setBindings] = useState<Record<string, string[]>>({});
  const [ompProviders, setOmpProviders] = useState<OmpProviderEntry[]>([]); const [piProviders, setPiProviders] = useState<OmpProviderEntry[]>([]);
  const [loading, setLoading] = useState(true);
  const [errorMessage, setErrorMessage] = useState<string | null>(null);
  const [busyKey, setBusyKey] = useState<string | null>(null);
  const [checkingId, setCheckingId] = useState<string | null>(null);
  const [checkResults, setCheckResults] = useState<Record<string, string>>({});
  const [replicaNames, setReplicaNames] = useState<Record<string, string>>({});
  const [removeCandidate, setRemoveCandidate] = useState<AgentProfile | null>(null);
  const [copiedPath, setCopiedPath] = useState(false);
  const [copyPathFailed, setCopyPathFailed] = useState(false);
  const [vendorPresets, setVendorPresets] = useState<VendorPresetView[]>([]);
  const [renamingId, setRenamingId] = useState<string | null>(null);
  const [renameDraft, setRenameDraft] = useState("");
  const [renameSaving, setRenameSaving] = useState(false);
  const candidatePathRef = useRef<HTMLParagraphElement | null>(null);
  const [addApiFor, setAddApiFor] = useState<AgentCapability | null>(null);
  const [addApiPoolId, setAddApiPoolId] = useState("");
  const [apiSettingsTarget, setApiSettingsTarget] = useState<{
    profileId: string;
    agent: string;
    poolEntryId: string | null;
  } | null>(null);
  const [piUnbindPending, setPiUnbindPending] = useState<PiUnbindPending | null>(null);
  const [apiEnvironments, setApiEnvironments] = useState<Record<string, ApiEnvironment>>({});
  const [apiEnvErrors, setApiEnvErrors] = useState<Record<string, string>>({});
  const [envSummaries, setEnvSummaries] = useState<Record<string, AgentEnvSummary>>({});
  const [apiPoolError, setApiPoolError] = useState<string | null>(null);
  const [ompProvidersError, setOmpProvidersError] = useState<string | null>(null); const [piProvidersError, setPiProvidersError] = useState<string | null>(null);
  const [mountNotices, setMountNotices] = useState<Record<string, string>>({});
  const [piProvider, setPiProvider] = useState(PI_OAUTH_PROVIDERS[0] ?? "anthropic");
  const [piReplacePending, setPiReplacePending] = useState<{ provider: string } | null>(null);
  const [piLoginStatus, setPiLoginStatus] = useState<{
    provider: string;
    state: "polling" | "ready" | "timeout";
    reused?: boolean;
  } | null>(null);
  const [opencodeLoginReused, setOpencodeLoginReused] = useState(false);
  const piPollGenerationRef = useRef(0);

  useEffect(() => {
    return () => {
      piPollGenerationRef.current += 1;
    };
  }, []);

  const loadAll = useCallback(async () => {
    const singleApiAgents = AGENT_CAPABILITY_LIST.filter(
      (cap) => accessGroupOf(cap.id) === "single_api",
    );
    const envSummaryAgents = AGENT_CAPABILITY_LIST.filter((cap) =>
      usesEnvSummarySection(cap.id),
    );
    const [enginesRes, profilesRes, poolRes, ompRes, piRes, presetsRes, singleEnvResults, summaryResults] =
      await Promise.all([
        fetchEngines(),
        fetchProfiles(),
        fetchApiPool(),
        fetchOmpProviders(), fetchPiProviders().catch(() => null),
        fetchVendorPresets().catch(() => null),
        Promise.all(singleApiAgents.map((cap) => fetchApiEnvironment(cap.id))),
        Promise.all(
          envSummaryAgents.map((cap) =>
            fetchAgentEnvSummary(cap.id).catch(() => null),
          ),
        ),
      ]);
    if (presetsRes?.ok && presetsRes.presets) setVendorPresets(presetsRes.presets);
    const envs: Record<string, ApiEnvironment> = {};
    const nextEnvErrors: Record<string, string> = {};
    singleApiAgents.forEach((cap, idx) => {
      const res = singleEnvResults[idx];
      if (!res) return;
      if (res.ok) {
        envs[cap.id] = res.environment;
      } else {
        nextEnvErrors[cap.id] = errorTextOf(res.error, res.status);
      }
    });
    setApiEnvironments(envs);
    setApiEnvErrors(nextEnvErrors);
    const nextSummaries: Record<string, AgentEnvSummary> = {};
    envSummaryAgents.forEach((cap, idx) => {
      const res = summaryResults[idx];
      if (res?.ok && res.hasEnvs) {
        nextSummaries[cap.id] = res.summary;
      }
    });
    setEnvSummaries(nextSummaries);
    setEngines(enginesRes.engines);
    if (profilesRes.ok) {
      setProfiles(profilesRes.profiles);
    } else {
      setProfiles([]);
      setErrorMessage(
        t("agents.loadFailed", { err: errorTextOf(profilesRes.error, profilesRes.status) }),
      );
    }
    if (poolRes.ok) {
      setPoolEntries(poolRes.entries);
      setBindings(poolRes.bindings);
      setApiPoolError(null);
    } else if (poolRes.status === 404) {
      setPoolEntries([]);
      setBindings({});
      setApiPoolError(null);
    } else {
      setPoolEntries([]);
      setBindings({});
      setApiPoolError(errorTextOf(poolRes.error, poolRes.status));
    }
    if (ompRes.ok) {
      setOmpProviders(ompRes.providers);
      setOmpProvidersError(null);
    } else {
      setOmpProviders([]);
      setOmpProvidersError(errorTextOf(ompRes.error, ompRes.status));
    }
    setPiProviders(piRes?.ok ? piRes.providers : []); setPiProvidersError(piRes && !piRes.ok ? errorTextOf(piRes.error, piRes.status) : null);
    setLoading(false);
  }, [t]);

  useEffect(() => {
    void loadAll();
  }, [loadAll]);

  const applyEnvSummaryUpdate = (
    agentId: string,
    summary: AgentEnvSummary,
    profileId?: string,
  ) => {
    setEnvSummaries((prev) => {
      const existing = prev[agentId];
      if (profileId && existing && existing.envs.length > 0 && summary.envs.length === 1) {
        const updated = summary.envs[0]!;
        const exists = existing.envs.some((item) => item.profileId === updated.profileId);
        return {
          ...prev,
          [agentId]: {
            agent: summary.agent || agentId,
            envs: exists
              ? existing.envs.map((item) => (item.profileId === updated.profileId ? updated : item))
              : [...existing.envs, updated],
          },
        };
      }
      return { ...prev, [agentId]: summary };
    });
  };

  const refreshOmpProviders = async () => {
    const envRes = await refreshAgentEnv("omp").catch(() => null);
    if (envRes?.ok && envRes.hasEnvs) {
      applyEnvSummaryUpdate("omp", envRes.summary);
      setOmpProvidersError(null);
      setErrorMessage(null);
      return;
    }
    const res = await fetchOmpProviders();
    if (res.ok) {
      setOmpProviders(res.providers);
      setOmpProvidersError(null);
      setErrorMessage(null);
    } else {
      const errText = errorTextOf(res.error, res.status);
      setOmpProvidersError(errText);
      setErrorMessage(t("agents.actionFailed", { err: errText }));
    }
  };

  const retryApiPool = async () => {
    const res = await fetchApiPool();
    if (res.ok) {
      setPoolEntries(res.entries);
      setBindings(res.bindings);
      setApiPoolError(null);
    } else if (res.status === 404) {
      setPoolEntries([]);
      setBindings({});
      setApiPoolError(null);
    } else {
      setApiPoolError(errorTextOf(res.error, res.status));
    }
  };

  const retryApiEnvironment = async (agentId: string) => {
    const res = await fetchApiEnvironment(agentId);
    if (res.ok) {
      setApiEnvironments((prev) => ({ ...prev, [agentId]: res.environment }));
      setApiEnvErrors((prev) => {
        const next = { ...prev };
        delete next[agentId];
        return next;
      });
    } else {
      setApiEnvErrors((prev) => ({ ...prev, [agentId]: errorTextOf(res.error, res.status) }));
    }
  };

  const launchLogin = async (profileId: string, label: string) => {
    if (watching) return;
    const target = profiles.find((p) => p.id === profileId);
    const previousStatus = checkResults[profileId] ?? target?.lastCheckStatus ?? "";
    await startAccountLogin({
      profileId,
      label,
      previousStatus,
      onCloseSettings,
      onOpenPane,
    });
  };

  const onCheck = async (profile: AgentProfile) => {
    setCheckingId(profile.id);
    try {
      const res = await checkProfile(profile.id);
      const statusText = res.checkMessage !== "" ? `${res.checkStatus} ${res.checkMessage}`.trim() : res.checkStatus;
      if (statusText !== "") {
        setCheckResults((prev) => ({ ...prev, [profile.id]: statusText }));
      }
      if (res.checkStatus !== "") {
        setProfiles((prev) =>
          prev.map((p) => (p.id === profile.id ? { ...p, lastCheckStatus: res.checkStatus } : p)),
        );
      }
      if (!res.ok) {
        setErrorMessage(
          t("agents.actionFailed", { err: errorTextOf(res.error, res.status) }),
        );
      }
    } finally {
      setCheckingId(null);
    }
  };

  const upsertProfile = (profile: AgentProfile) => {
    setProfiles((prev) => {
      if (prev.some((p) => p.id === profile.id)) {
        return prev.map((p) => (p.id === profile.id ? profile : p));
      }
      return [...prev, profile];
    });
  };

  const findCreatedProfile = async (
    cap: AgentCapability,
    mode: "host_default" | "isolated",
    name?: string,
  ): Promise<AgentProfile | null> => {
    const res = await fetchProfiles();
    if (!res.ok) return null;
    setProfiles(res.profiles);
    return (
      res.profiles.find((p) => {
        if (p.agent !== cap.id) return false;
        if (mode === "host_default") return isHostDefaultProfile(p);
        return name !== undefined && p.name === name;
      }) ?? null
    );
  };

  const onLoginNative = async (cap: AgentCapability) => {
    if (watching || busyKey !== null) return;
    setBusyKey(`native:${cap.id}`);
    setErrorMessage(null);
    try {
      const created = await createAccount({ agent: cap.id, mode: "host_default" });
      if (!created.ok) {
        setErrorMessage(
          t("agents.actionFailed", { err: errorTextOf(created.error, created.status) }),
        );
        return;
      }
      let profileId = created.profileId;
      if (profileId === "") {
        const found = await findCreatedProfile(cap, "host_default");
        profileId = found?.id ?? "";
        if (found) upsertProfile(found);
      } else {
        upsertProfile({
          id: profileId,
          agent: cap.id,
          name: cap.label,
          authKind: "oauth",
          isHostDefault: true,
          ...(created.path !== "" ? { accountDir: created.path } : {}),
        });
      }
      if (profileId === "") {
        setErrorMessage(t("agents.actionFailed", { err: "missing profile id" }));
        return;
      }
      await launchLogin(profileId, cap.label);
    } catch (err) {
      setErrorMessage(
        t("agents.actionFailed", { err: err instanceof Error ? err.message : String(err) }),
      );
    } finally {
      setBusyKey(null);
    }
  };

  const onAddReplica = async (cap: AgentCapability, domName?: string) => {
    if (watching || busyKey !== null) return;
    // 输入值以受控状态为准，DOM 值仅作兜底（测试直接设值未触发 onChange 时仍可读到名字）。
    const name = (domName && domName.trim() !== "" ? domName : (replicaNames[cap.id] ?? "")).trim();
    if (name === "") return;
    setBusyKey(`replica:${cap.id}`);
    setErrorMessage(null);
    try {
      const created = await createAccount({ agent: cap.id, name, mode: "isolated" });
      if (!created.ok) {
        setErrorMessage(
          t("agents.actionFailed", { err: errorTextOf(created.error, created.status) }),
        );
        return;
      }
      let profileId = created.profileId;
      if (profileId === "") {
        const found = await findCreatedProfile(cap, "isolated", name);
        profileId = found?.id ?? "";
        if (found) upsertProfile(found);
      } else {
        upsertProfile({
          id: profileId,
          agent: cap.id,
          name,
          authKind: "oauth",
          ...(created.path !== "" ? { accountDir: created.path } : {}),
        });
      }
      setReplicaNames((prev) => ({ ...prev, [cap.id]: "" }));
      if (profileId === "") {
        setErrorMessage(t("agents.actionFailed", { err: "missing profile id" }));
        return;
      }
      await launchLogin(profileId, name);
    } catch (err) {
      setErrorMessage(
        t("agents.actionFailed", { err: err instanceof Error ? err.message : String(err) }),
      );
    } finally {
      setBusyKey(null);
    }
  };

  const onConfirmRemove = async () => {
    if (!removeCandidate || watching || busyKey !== null) return;
    const candidate = removeCandidate;
    setBusyKey(`remove:${candidate.id}`);
    setErrorMessage(null);
    try {
      const res = await deleteProfile(candidate.id);
      if (!res.ok) {
        setErrorMessage(
          t("agents.actionFailed", { err: errorTextOf(res.error, res.status) }),
        );
        return;
      }
      setProfiles((prev) => prev.filter((p) => p.id !== candidate.id));
      if (accessGroupOf(candidate.agent) === "single_api") {
        const envRes = await fetchApiEnvironment(candidate.agent);
        if (envRes.ok) {
          setApiEnvironments((prev) => ({ ...prev, [candidate.agent]: envRes.environment }));
        }
      }
      setRemoveCandidate(null);
      setCopiedPath(false); setCopyPathFailed(false);
    } catch (err) {
      setErrorMessage(
        t("agents.actionFailed", { err: err instanceof Error ? err.message : String(err) }),
      );
    } finally {
      setBusyKey(null);
    }
  };

  const startRename = (profile: AgentProfile) => {
    if (watching) return;
    setRenamingId(profile.id);
    setRenameDraft(profile.name);
  };

  const cancelRename = () => {
    setRenamingId(null);
    setRenameDraft("");
  };

  const saveRename = async (profile: AgentProfile, rawName?: string) => {
    if (watching || renameSaving) return;
    const name = (rawName ?? renameDraft).trim();
    if (name === "") return;
    setRenameSaving(true);
    setErrorMessage(null);
    try {
      const res = await renameProfile(profile.id, name);
      if (!res.ok) {
        setErrorMessage(
          t("agents.actionFailed", { err: errorTextOf(res.error, res.status) }),
        );
        return;
      }
      setProfiles((prev) => prev.map((p) => (p.id === profile.id ? { ...p, name } : p)));
      setRenamingId(null);
      setRenameDraft("");
    } catch (err) {
      setErrorMessage(
        t("agents.actionFailed", { err: err instanceof Error ? err.message : String(err) }),
      );
    } finally {
      setRenameSaving(false);
    }
  };

  const onCopyCandidatePath = async () => {
    if (!removeCandidate) return;
    const path = profilePath(removeCandidate);
    let ok = false;
    try {
      ok = await copyText(path, candidatePathRef.current);
    } catch {
      ok = false;
    }
    if (ok) {
      setCopiedPath(true);
      setCopyPathFailed(false);
    } else {
      // 复制失败：copyText 已尝试选中，仍显式选中路径文字并提示手动复制（不阻塞移除确认流）。
      if (candidatePathRef.current) {
        try {
          selectContents(candidatePathRef.current);
        } catch {
          // 无 DOM 选择环境时仅保留手动提示。
        }
      }
      setCopiedPath(false); setCopyPathFailed(false);
      setCopyPathFailed(true);
    }
  };

  const onBind = async (cap: AgentCapability, nextPoolIds: string[]) => {
    if (watching) return;
    const previous = bindings[cap.id] ?? [];
    setBindings((prev) => ({ ...prev, [cap.id]: nextPoolIds }));
    const res = await bindApiPool(cap.id, nextPoolIds);
    if (!res.ok) {
      setBindings((prev) => ({ ...prev, [cap.id]: previous }));
      setErrorMessage(
        t("agents.actionFailed", { err: errorTextOf(res.error, res.status) }),
      );
    }
  };

  const reloadProfiles = async () => {
    const res = await fetchProfiles();
    if (res.ok) setProfiles(res.profiles);
  };

  const refreshApiEnvironment = async (agent: string): Promise<ApiEnvironment | null> => {
    const res = await fetchApiEnvironment(agent);
    if (res.ok) {
      setApiEnvironments((prev) => ({ ...prev, [agent]: res.environment }));
      return res.environment;
    }
    return null;
  };

  const onActivateApiEntry = async (profile: AgentProfile) => {
    if (watching || busyKey !== null) return;
    setBusyKey(`activate:${profile.id}`);
    setErrorMessage(null);
    try {
      const res = await mountApiEnvironment(profile.agent, profile.id);
      if (!res.ok) {
        setErrorMessage(
          t("agents.actionFailed", { err: errorTextOf(res.error, res.status) }),
        );
        return;
      }
      let env = await refreshApiEnvironment(profile.agent);
      if (!env) {
        env = {
          agent: profile.agent,
          mountedProfileId: profile.id,
          mountedName: profile.name,
          sessions: apiEnvironments[profile.agent]?.sessions ?? [],
        };
        setApiEnvironments((prev) => ({ ...prev, [profile.agent]: env as ApiEnvironment }));
      }
      const sessions = env?.sessions ?? [];
      const notice =
        sessions.length > 0
          ? t("agents.apiMountNoticeWithRunningSessions", { count: sessions.length })
          : t("agents.apiMountEffectiveNext");
      setMountNotices((prev) => ({ ...prev, [profile.agent]: notice }));
      await reloadProfiles();
      // reloadProfiles 不改挂载态；再次同步一次环境（删除/切换后以后端为准）。
      await refreshApiEnvironment(profile.agent);
    } catch (err) {
      setErrorMessage(
        t("agents.actionFailed", { err: err instanceof Error ? err.message : String(err) }),
      );
    } finally {
      setBusyKey(null);
    }
  };

  const startPiPolling = (provider: string, reused = false) => {
    const generation = piPollGenerationRef.current + 1;
    piPollGenerationRef.current = generation;
    setPiLoginStatus({ provider, state: "polling", reused });
    void (async () => {
      const result = await pollPiAuthCheck(provider, {
        isCancelled: () => piPollGenerationRef.current !== generation,
      });
      if (piPollGenerationRef.current !== generation) return;
      if (result.completed) {
        setPiLoginStatus({ provider, state: "ready" });
      } else {
        setPiLoginStatus({ provider, state: "timeout" });
      }
    })();
  };

  const onPiLoginSuccess = (paneId: string) => {
    onCloseSettings();
    if (paneId !== "") onOpenPane(paneId);
  };

  const onPiLogin = async (provider: string, confirmReplace = false) => {
    if (watching || busyKey !== null) return;
    setBusyKey("pi-login");
    setErrorMessage(null);
    try {
      const res = await startPiLoginTerminal(
        provider,
        confirmReplace ? { confirmReplace: true } : undefined,
      );
      if (res.status === 409 && res.authType === "api_key") {
        setPiReplacePending({ provider });
        return;
      }
      if (!res.ok) {
        setErrorMessage(
          t("agents.actionFailed", { err: errorTextOf(res.error, res.status) }),
        );
        return;
      }
      onPiLoginSuccess(res.paneId);
      startPiPolling(provider, res.reused);
    } catch (err) {
      setErrorMessage(
        t("agents.actionFailed", { err: err instanceof Error ? err.message : String(err) }),
      );
    } finally {
      setBusyKey(null);
    }
  };

  const onOpencodeLogin = async () => {
    if (watching || busyKey !== null) return;
    setBusyKey("opencode-login");
    setErrorMessage(null);
    try {
      const res = await startOpencodeLoginTerminal();
      if (!res.ok) {
        setErrorMessage(
          t("agents.actionFailed", { err: errorTextOf(res.error, res.status) }),
        );
        return;
      }
      setOpencodeLoginReused(res.reused);
      onCloseSettings();
      if (res.paneId !== "") onOpenPane(res.paneId);
    } catch (err) {
      setErrorMessage(
        t("agents.actionFailed", { err: err instanceof Error ? err.message : String(err) }),
      );
    } finally {
      setBusyKey(null);
    }
  };

  const onAgentTuiLogin = async (agentId: string) => {
    if (watching || busyKey !== null) return;
    setBusyKey(`agent-login:${agentId}`);
    setErrorMessage(null);
    try {
      const res = await startAgentLoginTerminal(agentId);
      if (!res.ok) {
        setErrorMessage(
          t("agents.actionFailed", { err: errorTextOf(res.error, res.status) }),
        );
        return;
      }
      onCloseSettings();
      if (res.paneId !== "") onOpenPane(res.paneId);
    } catch (err) {
      setErrorMessage(
        t("agents.actionFailed", { err: err instanceof Error ? err.message : String(err) }),
      );
    } finally {
      setBusyKey(null);
    }
  };

  const onRefreshAgentEnv = async (agentId: string, profileId?: string) => {
    if (watching || busyKey !== null) return;
    setBusyKey(`refresh-env:${agentId}${profileId ? `:${profileId}` : ""}`);
    setErrorMessage(null);
    try {
      const res = await refreshAgentEnv(agentId, profileId);
      if (!res.ok) {
        setErrorMessage(
          t("agents.actionFailed", { err: errorTextOf(res.error, res.status) }),
        );
        return;
      }
      if (res.hasEnvs) {
        applyEnvSummaryUpdate(agentId, res.summary, profileId);
      }
      await reloadProfiles();
    } catch (err) {
      setErrorMessage(
        t("agents.actionFailed", { err: err instanceof Error ? err.message : String(err) }),
      );
    } finally {
      setBusyKey(null);
    }
  };

  const onConfirmAddApiEntry = async () => {
    if (watching || busyKey !== null || !addApiFor || addApiPoolId === "") return;
    const cap = addApiFor;
    setBusyKey(`add-api-entry:${cap.id}`);
    setErrorMessage(null);
    try {
      const res = await createApiPoolAgentEntry(cap.id, addApiPoolId);
      if (!res.ok) {
        setErrorMessage(
          t("agents.actionFailed", { err: errorTextOf(res.error, res.status) }),
        );
        return;
      }
      setAddApiFor(null);
      setAddApiPoolId("");
      await reloadProfiles();
      if (accessGroupOf(cap.id) === "single_api") {
        await refreshApiEnvironment(cap.id);
      }
    } catch (err) {
      setErrorMessage(
        t("agents.actionFailed", { err: err instanceof Error ? err.message : String(err) }),
      );
    } finally {
      setBusyKey(null);
    }
  };

  const onPiPoolToggle = async (
    cap: AgentCapability,
    entry: ApiPoolEntry,
    checked: boolean,
    selectedPoolIds: string[],
  ) => {
    if (watching) return;
    const next = checked
      ? [...selectedPoolIds.filter((id) => id !== entry.id), entry.id]
      : selectedPoolIds.filter((id) => id !== entry.id);
    if (checked) {
      void onBind(cap, next);
      return;
    }
    // 取消勾选先读 Pi 全局默认模型并弹确认框，用户确认后才提交 bind。
    let defaultModel = "";
    let subagentModel = "";
    try {
      const globalRes = await fetchGlobalRuntimeSettings("pi");
      if (globalRes.ok) {
        const settings = globalRes.runtimeSettings;
        defaultModel = typeof settings.defaultModel === "string" ? settings.defaultModel : "";
        subagentModel =
          typeof settings.subagentModel === "string" ? settings.subagentModel : "";
      }
    } catch {
      // 读取失败仍走确认框（提示中模型为空）。
    }
    setPiUnbindPending({ cap, entry, nextPoolIds: next, defaultModel, subagentModel });
  };

  const writeDisabled = watching || loading;
  const candidatePath = removeCandidate ? profilePath(removeCandidate) : "";
  const candidatePathLabel = candidatePath !== "" ? candidatePath : "—";
  const enginesProbeKnown = Object.values(engines).some((e) => typeof e.installed === "boolean");
  const isNotInstalledAgent = (agentId: string): boolean =>
    enginesProbeKnown && engines[agentId]?.installed === false;

  /** 就地改名输入框：回车保存、Esc 取消、空名（trim 后）不可保存。 */
  const renameInputFor = (profile: AgentProfile) => (
    <input
      type="text"
      data-profile-rename-input={profile.id}
      data-action="rename-input"
      data-profile-action="rename-input"
      aria-label={t("agents.renamePlaceholder")}
      placeholder={t("agents.renamePlaceholder")}
      value={renameDraft}
      disabled={watching || renameSaving}
      autoFocus
      onChange={(event) => setRenameDraft(event.target.value)}
      onKeyDown={(event) => {
        if (event.nativeEvent.isComposing || (event as unknown as { isComposing?: boolean }).isComposing || event.keyCode === 229) return;
        if (event.key === "Enter") {
          event.preventDefault();
          void saveRename(profile, event.currentTarget.value);
        } else if (event.key === "Escape") {
          event.preventDefault();
          event.stopPropagation();
          cancelRename();
        }
      }}
    />
  );

  const renameActionsFor = (profile: AgentProfile) => (
    <>
      <ActionButton
        data-action="rename-save"
        data-profile-action="rename-save"
        disabled={watching || renameSaving || renameDraft.trim() === ""}
        onClick={(event) => {
          const scope = event.currentTarget.closest("[data-profile-row]");
          const input = scope?.querySelector<HTMLInputElement>(`input[data-profile-rename-input="${profile.id}"]`);
          void saveRename(profile, input?.value);
        }}
      >
        {t("agents.save")}
      </ActionButton>
      <ActionButton
        data-action="rename-cancel"
        data-profile-action="rename-cancel"
        disabled={renameSaving}
        onClick={cancelRename}
      >
        {t("agents.cancel")}
      </ActionButton>
    </>
  );

  const renameButtonFor = (profile: AgentProfile) => (
    <ActionButton
      data-action="rename"
      data-profile-action="rename"
      disabled={watching || busyKey !== null}
      onClick={() => startRename(profile)}
    >
      {t("agents.rename")}
    </ActionButton>
  );

  const isActiveProfile = (profile: AgentProfile): boolean =>
    profile.isActiveDefault === true || profile.is_active_default === true;

  /** 官方鉴权行徽标：状态（有效 success / 失效 danger）+ 生效中 accent + 内置原生 neutral。 */
  const officialBadgesFor = (profile: AgentProfile, builtin: boolean): AccountBadge[] => {
    const badges: AccountBadge[] = [];
    const statusBadge = statusBadgeFor(
      checkResults[profile.id] ?? profileStatusText(profile),
      profile.id,
      t,
    );
    if (statusBadge) badges.push(statusBadge);
    if (isActiveProfile(profile)) badges.push({ label: t("agents.activeBadge"), tone: "accent" });
    if (builtin) {
      badges.push({
        label: t("agents.builtinNativeHint"),
        tone: "neutral",
        dataAttr: { "data-builtin-host-hint": profile.id },
      });
    }
    return badges;
  };

  /** 官方鉴权行副标题：路径在前、邮箱/提示在后，单行省略由 AccountRow 样式保证。 */
  const officialSubtitleFor = (profile: AgentProfile): string => {
    return [profilePath(profile), profileHintText(profile)].filter((part) => part !== "").join(" · ");
  };

  const pathTraceFor = (profile: AgentProfile) => {
    const path = profilePath(profile);
    if (path === "") return undefined;
    return (
      <span className="ch-agents-sr-only" data-profile-path={profile.id}>
        {path}
      </span>
    );
  };

  const renderProfileRow = (
    cap: AgentCapability,
    profile: AgentProfile,
    options: { removable: boolean; builtinHint: boolean },
  ) => {
    const subtitle = officialSubtitleFor(profile);
    const editing = renamingId === profile.id;
    const notInstalled = isNotInstalledAgent(cap.id);
    return (
      <AccountRow
        key={profile.id}
        data-profile-row={profile.id}
        data-profile-id={profile.id}
        leading={<AgentMark agent={agentMarkId(cap.id)} size={18} />}
        title={editing ? renameInputFor(profile) : profile.name}
        subtitle={subtitle !== "" ? subtitle : undefined}
        badges={officialBadgesFor(profile, options.builtinHint)}
        active={isActiveProfile(profile)}
        actions={
          editing ? (
            renameActionsFor(profile)
          ) : (
            <>
              {renameButtonFor(profile)}
              <ActionButton
                data-action="check"
                data-profile-action="check"
                disabled={checkingId === profile.id}
                onClick={() => void onCheck(profile)}
              >
                {t("agents.check")}
              </ActionButton>
              {!notInstalled && (
                <ActionButton
                  data-action="relogin"
                  data-profile-action="relogin"
                  disabled={writeDisabled || busyKey !== null}
                  onClick={() => void launchLogin(profile.id, profile.name)}
                >
                  {t("agents.relogin")}
                </ActionButton>
              )}
              {options.removable && (
                <ActionButton
                  variant="danger"
                  data-action="remove"
                  data-profile-action="remove"
                  disabled={writeDisabled || busyKey !== null}
                  onClick={() => {
                    setCopiedPath(false); setCopyPathFailed(false);
                    setCopyPathFailed(false);
                    setRemoveCandidate(profile);
                  }}
                >
                  {t("agents.remove")}
                </ActionButton>
              )}
            </>
          )
        }
      >
        {pathTraceFor(profile)}
      </AccountRow>
    );
  };

  const renderReadonlyApiEntryRow = (cap: AgentCapability, profile: AgentProfile) => {
    return (
      <AccountRow
        key={profile.id}
        data-api-entry={profile.id}
        data-profile-row={profile.id}
        data-profile-id={profile.id}
        leading={<AgentMark agent={agentMarkId(cap.id)} size={18} />}
        title={profile.name}
        subtitle={profileHintText(profile) !== "" ? profileHintText(profile) : undefined}
        actions={
          <ActionButton
            variant="danger"
            data-action="delete-api-entry"
            data-profile-action="remove"
            disabled={watching || busyKey !== null}
            onClick={() => {
              setCopiedPath(false); setCopyPathFailed(false);
              setRemoveCandidate(profile);
            }}
          >
            {t("agents.deleteApiEntry")}
          </ActionButton>
        }
      >
        {pathTraceFor(profile)}
      </AccountRow>
    );
  };

  const renderReadonlyProfileRow = (cap: AgentCapability, profile: AgentProfile) => {
    const subtitle = officialSubtitleFor(profile);
    const editing = renamingId === profile.id;
    return (
      <AccountRow
        key={profile.id}
        data-profile-row={profile.id}
        data-profile-id={profile.id}
        leading={<AgentMark agent={agentMarkId(cap.id)} size={18} />}
        title={editing ? renameInputFor(profile) : profile.name}
        subtitle={subtitle !== "" ? subtitle : undefined}
        badges={officialBadgesFor(profile, isBuiltinHostProfile(profile))}
        active={isActiveProfile(profile)}
        actions={editing ? renameActionsFor(profile) : renameButtonFor(profile)}
      >
        {pathTraceFor(profile)}
      </AccountRow>
    );
  };

  const envItemForProfile = (agentId: string, profile: AgentProfile): EnvSummaryItem | undefined => {
    const summary = envSummaries[agentId];
    if (!summary) return undefined;
    const direct = summary.envs.find((item) => item.profileId === profile.id);
    if (direct) return direct;
    if (isHostDefaultProfile(profile)) {
      return summary.envs.find((item) => item.isNative);
    }
    return undefined;
  };

  const renderEnvMeta = (envItem: EnvSummaryItem, keyId: string) => {
    const providerLabels = envItem.providers
      .map((provider) => formatEnvProviderLabel(provider, t("agents.tuiCustomSuffix")))
      .filter((label) => label !== "");
    return (
      <div className="ch-agents-env-meta" data-env-meta={keyId}>
        <span data-env-providers={keyId}>
          {t("agents.envProvidersLabel", {
            providers:
              providerLabels.length > 0 ? providerLabels.join(" · ") : t("agents.envNoProviders"),
          })}
        </span>
        <span data-env-model-count={keyId}>
          {t("agents.modelCount", { count: envItem.modelCount })}
        </span>
      </div>
    );
  };

  const renderMultiEnvRow = (
    cap: AgentCapability,
    profile: AgentProfile,
    options: { removable: boolean; builtinHint: boolean },
  ) => {
    const subtitle = officialSubtitleFor(profile);
    const editing = renamingId === profile.id;
    const notInstalled = isNotInstalledAgent(cap.id);
    const envItem = envItemForProfile(cap.id, profile);
    const badges: AccountBadge[] = [];
    if (envItem) {
      badges.push({
        label: envItem.configured ? t("agents.envConfigured") : t("agents.envUnconfigured"),
        tone: envItem.configured ? "success" : "neutral",
        dataAttr: { "data-env-status": profile.id },
      });
    }
    badges.push(...officialBadgesFor(profile, options.builtinHint));
    return (
      <AccountRow
        key={profile.id}
        data-profile-row={profile.id}
        data-profile-id={profile.id}
        data-env-row={profile.id}
        leading={<AgentMark agent={agentMarkId(cap.id)} size={18} />}
        title={editing ? renameInputFor(profile) : profile.name}
        subtitle={subtitle !== "" ? subtitle : undefined}
        badges={badges}
        extraMeta={envItem ? renderEnvMeta(envItem, profile.id) : undefined}
        active={isActiveProfile(profile)}
        actions={
          editing ? (
            renameActionsFor(profile)
          ) : (
            <>
              {renameButtonFor(profile)}
              {!notInstalled && (
                <>
                  <ActionButton
                    data-action="launch-tui"
                    data-profile-action="relogin"
                    disabled={writeDisabled || busyKey !== null}
                    onClick={() => void launchLogin(profile.id, profile.name)}
                  >
                    {t("agents.launchTui")}
                  </ActionButton>
                  <ActionButton
                    data-action="refresh-agent-env"
                    data-refresh-agent={cap.id}
                    data-refresh-profile={profile.id}
                    disabled={watching || busyKey !== null}
                    onClick={() => void onRefreshAgentEnv(cap.id, profile.id)}
                  >
                    {t("agents.refresh")}
                  </ActionButton>
                </>
              )}
              {options.removable && (
                <ActionButton
                  variant="danger"
                  data-action="remove"
                  data-profile-action="remove"
                  disabled={writeDisabled || busyKey !== null}
                  onClick={() => {
                    setCopiedPath(false); setCopyPathFailed(false);
                    setRemoveCandidate(profile);
                  }}
                >
                  {t("agents.remove")}
                </ActionButton>
              )}
            </>
          )
        }
      >
        {pathTraceFor(profile)}
      </AccountRow>
    );
  };

  const orderedCaps = sortByAgentDisplayOrder(AGENT_CAPABILITY_LIST, (cap) => cap.id);
  const displayCaps = enginesProbeKnown
    ? [
        ...orderedCaps.filter((cap) => engines[cap.id]?.installed !== false),
        ...orderedCaps.filter((cap) => engines[cap.id]?.installed === false),
      ]
    : orderedCaps;

  return (
    <section data-ch-agents="1" aria-label={t("agents.title")}>
      <h2>{t("agents.title")}</h2>
      {loading && <p className="ch-agents-muted">{t("agents.loading")}</p>}
      {errorMessage !== null && (
        <p role="alert" className="ch-agents-error">
          {errorMessage}
        </p>
      )}

      <div className="ch-agents-list">
        {displayCaps.map((cap) => {
          const agentProfiles = profiles.filter((p) => p.agent === cap.id);
          const capInstalled = engines[cap.id]?.installed;
          const capNotInstalled = enginesProbeKnown && capInstalled === false;
          const hostProfileRaw = agentProfiles.find((p) => isHostDefaultProfile(p));
          // 未安装时隐藏名下预置空卡（builtin-host-*），不删数据；真实账户照常显示。
          const hostProfile =
            capNotInstalled && hostProfileRaw && isBuiltinHostProfile(hostProfileRaw)
              ? undefined
              : hostProfileRaw;
          const replicas = sortAuthProfiles(
            agentProfiles.filter((p) => {
              if (isHostDefaultProfile(p)) return false;
              const kind = profileAuthKind(p);
              return kind === "oauth" || kind === "";
            }),
          );
          const apiProfiles = agentProfiles.filter((p) => profileAuthKind(p) === "api_key");
          const readonlyProfiles = READONLY_EXISTING_AGENTS.has(cap.id)
            ? agentProfiles.filter(
                (p) =>
                  profileAuthKind(p) !== "api_key" &&
                  !(capNotInstalled && isBuiltinHostProfile(p)),
              )
            : [];
          const selectedPoolIds = bindings[cap.id] ?? [];
          const installed = engines[cap.id]?.installed;
          const showZeroCopy = cap.supportsZeroCopyAccountDir && !cap.ompReadOnly;
          const replicaName = replicaNames[cap.id] ?? "";
          const accessGroup = accessGroupOf(cap.id);
          const isSingleApi = accessGroup === "single_api";
          const isMultiApi = accessGroup === "multi_api";
          const isMultiEnvTui = accessGroup === "multi_env_tui";
          const isNativeTui = accessGroup === "native_tui";
          const showThirdPartySection = hasThirdPartyApiSection(cap.id);
          const apiEnvironment = apiEnvironments[cap.id];
          const agentEnvSummary = envSummaries[cap.id];
          const nativeEnvSummary =
            agentEnvSummary?.envs.find((item) => item.isNative) ?? agentEnvSummary?.envs[0];
          const officialCount = cap.ompReadOnly
            ? nativeEnvSummary
              ? nativeEnvSummary.providers.length
              : ompProviders.length
            : showZeroCopy
              ? (hostProfile ? 1 : 0) + replicas.length
              : READONLY_EXISTING_AGENTS.has(cap.id)
                ? readonlyProfiles.length
                : 0;
          const apiCount = isSingleApi ? apiProfiles.length : isMultiApi ? selectedPoolIds.length : 0;
          const activeProfile = agentProfiles.find((p) => isActiveProfile(p));
          // D-060：挂载 API 不改变默认账户，故 single_api 摘要分开显示默认鉴权与 API 挂载。
          const activeAuthProfile = agentProfiles.find(
            (p) => isActiveProfile(p) && profileAuthKind(p) !== "api_key",
          );
          const defaultAuthName =
            activeAuthProfile?.name ?? hostProfile?.name ?? t("agents.unspecified");
          const apiEnvErr = apiEnvErrors[cap.id];
          const mountedApiName = apiEnvErr
            ? t("agents.readFailed")
            : apiEnvironment?.mountedProfileId
              ? (apiEnvironment.mountedName ??
                apiProfiles.find((p) => p.id === apiEnvironment.mountedProfileId)?.name ??
                apiEnvironment.mountedProfileId)
              : t("agents.apiEnvironmentUnmounted");
          const effectiveName = activeProfile ? activeProfile.name : t("agents.unspecified");
          const ompSummary = (() => {
            if (nativeEnvSummary) {
              if (nativeEnvSummary.providers.length === 0) return t("agents.ompSummaryEmpty");
              let oauthCount = 0;
              let apiKeyCount = 0;
              let otherCount = 0;
              for (const p of nativeEnvSummary.providers) {
                const kind = (p.kind ?? "").toLowerCase();
                if (kind === "auth" || kind === "oauth") oauthCount += 1;
                else if (kind === "api" || kind === "api_key") apiKeyCount += 1;
                else otherCount += 1;
              }
              if (otherCount > 0) {
                return t("agents.ompSummaryWithOther", { oauthCount, apiKeyCount, otherCount });
              }
              return t("agents.ompSummary", { oauthCount, apiKeyCount });
            }
            if (ompProvidersError) return t("agents.ompSummaryReadFailed");
            if (ompProviders.length === 0) return t("agents.ompSummaryEmpty");
            let oauthCount = 0;
            let apiKeyCount = 0;
            let otherCount = 0;
            for (const p of ompProviders) {
              const kind = (p.authType ?? "").toLowerCase();
              if (kind === "oauth") oauthCount += 1;
              else if (kind === "api_key") apiKeyCount += 1;
              else otherCount += 1;
            }
            if (otherCount > 0) {
              return t("agents.ompSummaryWithOther", { oauthCount, apiKeyCount, otherCount });
            }
            return t("agents.ompSummary", { oauthCount, apiKeyCount });
          })();
          const summary = cap.ompReadOnly
            ? ompSummary
            : isSingleApi
              ? t("agents.summarySingleApi", {
                  authCount: officialCount,
                  apiCount,
                  defaultAuthName,
                  mountedApiName,
                })
              : isMultiEnvTui
                ? (() => {
                    const summaryEnvs = agentEnvSummary?.envs ?? [];
                    const envCount = summaryEnvs.length > 0 ? summaryEnvs.length : officialCount;
                    const configuredCount = summaryEnvs.filter((item) => item.configured).length;
                    const modelCount = summaryEnvs.reduce((acc, item) => acc + item.modelCount, 0);
                    return t("agents.summaryEnvDirs", {
                      envCount,
                      configuredCount,
                      modelCount,
                    });
                  })()
                : isNativeTui
                  ? t("agents.summaryNativeEnv", {
                      status: nativeEnvSummary
                        ? nativeEnvSummary.configured
                          ? t("agents.envConfigured")
                          : t("agents.envUnconfigured")
                        : readonlyProfiles.length > 0
                          ? t("agents.envConfigured")
                          : t("agents.envUnconfigured"),
                      modelCount: nativeEnvSummary?.modelCount ?? 0,
                    })
                  : t("agents.summaryActive", {
                      authCount: officialCount,
                      apiCount,
                      effectiveName,
                    });

          const officialFooter = showZeroCopy && !capNotInstalled ? (
            <div className="ch-agents-add-replica">
              <input
                type="text"
                data-replica-name={cap.id}
                aria-label={t("agents.replicaNamePlaceholder")}
                placeholder={t("agents.replicaNamePlaceholder")}
                value={replicaName}
                disabled={writeDisabled}
                onChange={(event) =>
                  setReplicaNames((prev) => ({
                    ...prev,
                    [cap.id]: event.target.value,
                  }))
                }
              />
              <ActionButton
                data-action="add-replica"
                disabled={writeDisabled || busyKey !== null}
                onClick={(event) => {
                  const input = event.currentTarget.parentElement?.querySelector<HTMLInputElement>(
                    `input[data-replica-name="${cap.id}"]`,
                  );
                  void onAddReplica(cap, input?.value);
                }}
              >
                {t("agents.addReplica")}
              </ActionButton>
            </div>
          ) : undefined;

          const thirdPartyFooter = isSingleApi && !capNotInstalled ? (
            <ActionButton
              data-action="add-api-entry"
              disabled={watching || busyKey !== null}
              onClick={() => {
                setAddApiPoolId("");
                setAddApiFor(cap);
              }}
            >
              {t("agents.addFromApiPool")}
            </ActionButton>
          ) : undefined;

          return (
            <ExpandableAgentRow
              key={cap.id}
              agentId={cap.id}
              data-agent-card={cap.id}
              data-installed={enginesProbeKnown ? String(capInstalled !== false) : undefined}
              data-not-installed={capNotInstalled || undefined}
              name={cap.label}
              summary={summary}
              storageKey={`ch-agents-expanded:${cap.id}`}
              className="ch-agents-card"
              badge={
                <>
                  <span className="ch-agents-binary">{cap.binary}</span>
                  {installed === true && (
                    <span className="ch-agents-badge">{t("agents.installed")}</span>
                  )}
                  {capNotInstalled && (
                    <span
                      className="ch-agents-badge ch-agents-badge-not-installed is-not-installed"
                      data-not-installed-badge={cap.id}
                      data-agent-installed="false"
                    >
                      {t("agents.notInstalled")}
                    </span>
                  )}
                </>
              }
            >
              <div className="ch-agents-expand-body">
                <SettingsSection
                  nested
                  title={
                    cap.id === "pi"
                      ? t("agents.piThirdPartyLoginTitle")
                      : cap.ompReadOnly
                        ? t("agents.ompProvidersTitle")
                        : isMultiEnvTui
                          ? t("agents.envDirsTitle")
                          : isNativeTui
                            ? t("agents.nativeEnvTitle")
                            : t("agents.officialAuthTitle")
                  }
                  data-agent-section="official-auth"
                  footer={cap.id === "pi" ? undefined : officialFooter}
                >
                  {cap.id === "pi" && capNotInstalled ? (
                    <p className="ch-agents-note">—</p>
                  ) : cap.id === "pi" ? (
                    <>
                      <div className="ch-agents-pi-login-row">
                        <select
                          data-pi-provider-select="pi"
                          aria-label={t("agents.piProviderLabel")}
                          value={piProvider}
                          disabled={watching || busyKey !== null}
                          onChange={(event) => setPiProvider(event.target.value)}
                        >
                          {PI_OAUTH_PROVIDERS.map((provider) => (
                            <option key={provider} value={provider}>
                              {provider}
                            </option>
                          ))}
                        </select>
                        <ActionButton
                          data-action="pi-login"
                          disabled={watching || busyKey !== null}
                          onClick={() => void onPiLogin(piProvider)}
                        >
                          {t("agents.login")}
                        </ActionButton>
                      </div>
                      {piLoginStatus && (
                        <p
                          className="ch-agents-note"
                          role={piLoginStatus.state === "timeout" ? "alert" : "status"}
                          data-pi-login-status={piLoginStatus.provider}
                          data-pi-login-state={piLoginStatus.state}
                        >
                          {piLoginStatus.state === "ready"
                            ? t("agents.piLoginReady")
                            : piLoginStatus.state === "timeout"
                              ? t("agents.piLoginTimeout")
                              : piLoginStatus.reused
                                ? t("agents.piLoginReused")
                                : t("agents.piLoginPolling")}
                          {piLoginStatus.state === "timeout" && (
                            <>
                              {" "}
                              <ActionButton
                                data-action="pi-login-retry"
                                disabled={watching || busyKey !== null}
                                onClick={() => void onPiLogin(piLoginStatus.provider)}
                              >
                                {t("agents.piLoginRetry")}
                              </ActionButton>
                            </>
                          )}
                        </p>
                      )}
                    </>
                  ) : cap.ompReadOnly ? (
                    <>
                      <p className="ch-agents-note">{t("agents.ompRefreshHint")}</p>
                      <div className="ch-agents-pad-row">
                        <ActionButton
                          data-action="omp-refresh"
                          data-refresh-agent="omp"
                          onClick={() => void refreshOmpProviders()}
                        >
                          {t("agents.ompRefresh")}
                        </ActionButton>
                        {nativeEnvSummary && (
                          <span className="ch-agents-muted" data-env-model-count={nativeEnvSummary.profileId}>
                            {t("agents.modelCount", { count: nativeEnvSummary.modelCount })}
                          </span>
                        )}
                      </div>
                      {nativeEnvSummary ? (
                        nativeEnvSummary.providers.length === 0 ? (
                          <p className="ch-agents-note">{t("agents.ompEmpty")}</p>
                        ) : (
                          <ul className="ch-agents-provider-list" data-env-providers={nativeEnvSummary.profileId}>
                            {nativeEnvSummary.providers.map((provider, idx) => {
                              const label = formatEnvProviderLabel(provider, t("agents.tuiCustomSuffix"));
                              return (
                                <li
                                  key={`${provider.rawProvider}-${idx}`}
                                  data-omp-provider={provider.rawProvider}
                                  data-env-provider={provider.rawProvider}
                                >
                                  <span>{label}</span>
                                  {provider.kind ? (
                                    <span className="ch-agents-muted"> · {provider.kind}</span>
                                  ) : null}
                                </li>
                              );
                            })}
                          </ul>
                        )
                      ) : ompProvidersError ? (
                        <p className="ch-agents-warning" role="alert" data-omp-providers-error="1">
                          {t("agents.readFailed")}（{ompProvidersError}）{" "}
                          <ActionButton data-action="omp-retry" onClick={() => void refreshOmpProviders()}>
                            {t("agents.retry")}
                          </ActionButton>
                        </p>
                      ) : ompProviders.length === 0 ? (
                        <p className="ch-agents-note">{t("agents.ompEmpty")}</p>
                      ) : (
                        <ul className="ch-agents-provider-list">
                          {ompProviders.map((provider) => (
                            <li key={provider.providerId} data-omp-provider={provider.providerId}>
                              <span>{provider.displayName}</span>
                              {provider.authType ? (
                                <span className="ch-agents-muted"> · {provider.authType}</span>
                              ) : null}
                            </li>
                          ))}
                        </ul>
                      )}
                    </>
                  ) : isNativeTui ? (
                    <>
                      {readonlyProfiles.length > 0 ? (
                        readonlyProfiles.map((profile) => renderReadonlyProfileRow(cap, profile))
                      ) : !nativeEnvSummary ? (
                        <p className="ch-agents-note">—</p>
                      ) : null}
                      {nativeEnvSummary && (
                        <div className="ch-agents-env-summary" data-env-summary={cap.id}>
                          <span className="ch-agents-badge" data-env-status={nativeEnvSummary.profileId}>
                            {nativeEnvSummary.configured
                              ? t("agents.envConfigured")
                              : t("agents.envUnconfigured")}
                          </span>
                          {renderEnvMeta(nativeEnvSummary, nativeEnvSummary.profileId)}
                        </div>
                      )}
                      {!capNotInstalled && (
                        <>
                          <div className="ch-agents-pad-row">
                            <ActionButton
                              data-action={cap.id === "opencode" ? "opencode-login" : "agent-login"}
                              data-agent-login={cap.id}
                              disabled={watching || busyKey !== null}
                              onClick={() =>
                                void (cap.id === "opencode"
                                  ? onOpencodeLogin()
                                  : onAgentTuiLogin(cap.id))
                              }
                            >
                              {t("agents.launchNativeCli")}
                            </ActionButton>
                            <ActionButton
                              data-action="refresh-agent-env"
                              data-refresh-agent={cap.id}
                              disabled={watching || busyKey !== null}
                              onClick={() => void onRefreshAgentEnv(cap.id)}
                            >
                              {t("agents.refresh")}
                            </ActionButton>
                          </div>
                          {cap.id === "opencode" && (
                            <>
                              <p className="ch-agents-note">{t("agents.opencodeLoginHint")}</p>
                              {opencodeLoginReused && (
                                <p
                                  className="ch-agents-note"
                                  role="status"
                                  data-opencode-login-status="reused"
                                >
                                  {t("agents.opencodeLoginReused")}
                                </p>
                              )}
                            </>
                          )}
                        </>
                      )}
                    </>
                  ) : isMultiEnvTui ? (
                    <>
                      {hostProfile ? (
                        renderMultiEnvRow(cap, hostProfile, {
                          removable: !isBuiltinHostProfile(hostProfile),
                          builtinHint: isBuiltinHostProfile(hostProfile),
                        })
                      ) : capNotInstalled ? (
                        <p className="ch-agents-note">—</p>
                      ) : (
                        <div className="ch-agents-pad-row">
                          <ActionButton
                            data-action="login-native"
                            disabled={writeDisabled || busyKey !== null}
                            onClick={() => void onLoginNative(cap)}
                          >
                            {t("agents.loginNative")}
                          </ActionButton>
                          <ActionButton
                            data-action="refresh-agent-env"
                            data-refresh-agent={cap.id}
                            disabled={watching || busyKey !== null}
                            onClick={() => void onRefreshAgentEnv(cap.id)}
                          >
                            {t("agents.refresh")}
                          </ActionButton>
                        </div>
                      )}
                      {replicas.map((profile) =>
                        renderMultiEnvRow(cap, profile, { removable: true, builtinHint: false }),
                      )}
                    </>
                  ) : showZeroCopy ? (
                    <>
                      {hostProfile ? (
                        renderProfileRow(cap, hostProfile, {
                          removable: !isBuiltinHostProfile(hostProfile),
                          builtinHint: isBuiltinHostProfile(hostProfile),
                        })
                      ) : capNotInstalled ? (
                        <p className="ch-agents-note">—</p>
                      ) : (
                        <div className="ch-agents-pad-row">
                          <ActionButton
                            data-action="login-native"
                            disabled={writeDisabled || busyKey !== null}
                            onClick={() => void onLoginNative(cap)}
                          >
                            {t("agents.loginNative")}
                          </ActionButton>
                        </div>
                      )}
                      {replicas.map((profile) =>
                        renderProfileRow(cap, profile, { removable: true, builtinHint: false }),
                      )}
                    </>
                  ) : (
                    <p className="ch-agents-note">—</p>
                  )}
                </SettingsSection>

                {showThirdPartySection && (
                <SettingsSection
                  nested
                  title={cap.id === "pi" ? t("agents.piProvidersTitle") : t("agents.apiTitle")}
                  data-agent-section="third-party-api"
                  dataSection={isSingleApi ? "account-api" : isMultiApi ? "api" : undefined}
                  {...(isSingleApi
                    ? { "data-bind-mode": "single" }
                    : isMultiApi
                      ? { "data-bind-mode": "multi" }
                      : {})}
                  footer={thirdPartyFooter}
                >
                  {accessGroup === "auth_only" ? (
                    <>
                      <p className="ch-agents-note">{t("agents.noThirdPartyApi")}</p>
                      {apiProfiles.map((profile) => renderReadonlyApiEntryRow(cap, profile))}
                    </>
                  ) : cap.ompReadOnly || accessGroup === "readonly" ? (
                    <p className="ch-agents-note">{t("agents.ompRefreshHint")}</p>
                  ) : accessGroup === "simple" ? (
                    <>
                      <p className="ch-agents-note">
                        {t("agents.simpleThirdPartyHint", { label: cap.label })}
                      </p>
                      {apiProfiles.map((profile) => renderReadonlyApiEntryRow(cap, profile))}
                    </>
                  ) : isSingleApi ? (
                    <>
                      <div className="ch-agents-api-environment" data-api-environment={cap.id}>
                        <span>{t("agents.apiEnvironmentTitle")}</span>
                        {apiEnvErr ? (
                          <span role="alert" data-api-env-error={cap.id}>
                            {t("agents.readFailed")}（{apiEnvErr}）{" "}
                            <ActionButton
                              data-action="retry-api-env"
                              onClick={() => void retryApiEnvironment(cap.id)}
                            >
                              {t("agents.retry")}
                            </ActionButton>
                          </span>
                        ) : (
                          <span>
                            {apiEnvironment?.mountedProfileId
                              ? t("agents.apiEnvironmentMounted", {
                                  name:
                                    apiEnvironment.mountedName ??
                                    apiProfiles.find((p) => p.id === apiEnvironment.mountedProfileId)
                                      ?.name ??
                                    apiEnvironment.mountedProfileId,
                                })
                              : apiProfiles.length > 0 &&
                                  apiProfiles.every(
                                    (p) => Array.isArray(p.tags) && p.tags.includes("test-full-copy"),
                                  )
                                ? t("agents.apiEnvironmentUnmountedTestOnly")
                                : t("agents.apiEnvironmentUnmounted")}
                          </span>
                        )}
                        {!apiEnvErr && (apiEnvironment?.sessions.length ?? 0) > 0 && (
                          <span>
                            {t("agents.apiEnvironmentInUse", {
                              count: apiEnvironment?.sessions.length ?? 0,
                            })}
                          </span>
                        )}
                      </div>
                      {mountNotices[cap.id] && (
                        <p
                          className="ch-agents-note"
                          role="status"
                          data-api-mount-notice={cap.id}
                        >
                          {mountNotices[cap.id]}
                        </p>
                      )}
                      {apiProfiles.map((profile) => {
                      const poolId = extractProfilePoolId(profile);
                      const poolEntry = poolEntries.find((entry) => entry.id === poolId);
                      const poolLabel = poolEntry?.label ?? (poolId !== "" ? poolId : "—");
                      const endpoint = poolEndpointText(poolEntry);
                      const subtitleText = `${poolLabel}${endpoint !== "" ? ` · ${endpoint}` : ""}`;
                      const isActive = apiEnvironment?.mountedProfileId === profile.id;
                      const isTestOnly =
                        Array.isArray(profile.tags) && profile.tags.includes("test-full-copy");
                      const entryBadges: AccountBadge[] = [];
                      if (isActive) {
                        entryBadges.push({
                          label: t("agents.apiEntryMounted"),
                          tone: "success",
                          dataAttr: { "data-api-entry-active": profile.id },
                        });
                      }
                      if (isTestOnly) {
                        entryBadges.push({
                          label: t("agents.apiEntryTestOnly"),
                          tone: "neutral",
                          title: t("agents.apiEntryTestOnlyHint"),
                          dataAttr: { "data-api-entry-test-only": profile.id },
                        });
                      }
                      const defaultModel = profileDefaultModel(profile);
                      const bareDefaultModel = defaultModel.replace(/\[1M\]/g, "").trim();
                      const poolModels = poolEntryModels(poolEntry);
                      const modelUnavailable =
                        poolEntry !== undefined &&
                        poolModels.length > 0 &&
                        bareDefaultModel !== "" &&
                        !poolModels.includes(bareDefaultModel) &&
                        !poolModels.some(
                          (model) =>
                            bareDefaultModel.endsWith(`/${model}`) || model.endsWith(`/${bareDefaultModel}`),
                        );
                      return (
                        <AccountRow
                          key={profile.id}
                          data-api-entry={profile.id}
                          data-profile-row={profile.id}
                          leading={
                            <VendorBadge vendorId={poolEntry?.vendorId ?? "custom"} label={poolLabel} size="md" />
                          }
                          title={profile.name}
                          subtitle={subtitleText}
                          badges={entryBadges.length > 0 ? entryBadges : undefined}
                          extraMeta={
                            modelUnavailable ? (
                              <p role="alert" data-api-entry-warning={profile.id} className="ch-agents-warning">
                                {t("agents.apiEntryModelUnavailable")}
                              </p>
                            ) : undefined
                          }
                          active={isActive}
                          actions={
                            <>
                              {!isTestOnly && (
                                <ActionButton
                                  data-action="activate-api-entry"
                                  data-profile-action="activate"
                                  disabled={watching || busyKey !== null || isActive}
                                  onClick={() => void onActivateApiEntry(profile)}
                                >
                                  {t("agents.mountApiEntry")}
                                </ActionButton>
                              )}
                              <ActionButton
                                data-action="api-entry-settings"
                                data-profile-action="settings"
                                disabled={watching || busyKey !== null}
                                onClick={() =>
                                  setApiSettingsTarget({
                                    profileId: profile.id,
                                    agent: profile.agent,
                                    poolEntryId: poolId !== "" ? poolId : null,
                                  })
                                }
                              >
                                {t("agents.apiEntrySettings")}
                              </ActionButton>
                              <ActionButton
                                variant="danger"
                                data-action="delete-api-entry"
                                data-profile-action="remove"
                                disabled={watching || busyKey !== null}
                                onClick={() => {
                                  setCopiedPath(false); setCopyPathFailed(false);
                                  setRemoveCandidate(profile);
                                }}
                              >
                                {t("agents.deleteApiEntry")}
                              </ActionButton>
                            </>
                          }
                        >
                          <span className="ch-agents-sr-only" data-api-entry-pool={profile.id}>
                            {t("agents.apiEntrySourcePool")}: {poolLabel}
                          </span>
                        </AccountRow>
                      );
                    })}
                    </>
                  ) : cap.id === "pi" ? (
                    piProvidersError ? (<p className="ch-agents-warning" role="alert" data-pi-providers-error="1">{t("agents.piSummaryReadFailed")}（{piProvidersError}）</p>)
                    : piProviders.length === 0 ? (<p className="ch-agents-note">{t("agents.piSummaryEmpty")}</p>)
                    : (<ul className="ch-agents-provider-list" data-pi-providers-readonly="1">{piProviders.map((p) => (<li key={p.providerId} data-pi-provider={p.providerId}><span>{p.displayName}</span>{p.authType ? <span className="ch-agents-muted"> · {p.authType}</span> : null}</li>))}</ul>)
                  ) : isMultiApi ? (
                    apiPoolError ? (
                      <p className="ch-agents-warning" role="alert" data-api-pool-error={cap.id}>
                        {t("agents.readFailed")}（{apiPoolError}）{" "}
                        <ActionButton data-action="retry-api-pool" onClick={() => void retryApiPool()}>
                          {t("agents.retry")}
                        </ActionButton>
                      </p>
                    ) : poolEntries.map((entry) => {
                      const endpointText = poolEndpointTextForAgent(entry, cap.id, vendorPresets, t);
                      return (
                      <AccountRow
                        key={entry.id}
                        leading={
                          <VendorBadge vendorId={entry.vendorId ?? "custom"} label={entry.label} size="md" />
                        }
                        title={entry.label}
                        subtitle={endpointText !== "" ? endpointText : undefined}
                        actions={
                          <label className="ch-agents-pi-checkbox">
                            <input
                              type="checkbox"
                              data-api-pool={entry.id}
                              data-api-bind={cap.id}
                              aria-label={entry.label}
                              checked={selectedPoolIds.includes(entry.id)}
                              disabled={watching || loading}
                              onChange={(event) => {
                                void onPiPoolToggle(cap, entry, event.target.checked, selectedPoolIds);
                              }}
                            />
                          </label>
                        }
                      />
                      );
                    })
                  ) : (
                    <p className="ch-agents-note">{t("agents.officialAuthOnly")}</p>
                  )}
                </SettingsSection>
                )}
                {cap.id === "codex" && <SettingsRow label={t("agents.codexDragLabel")} description={t("agents.codexDragDesc")} reset={["codexDragDisabled"]}><Toggle label={t("agents.codexDragLabel")} checked={settings.codexDragDisabled !== true} onChange={(enabled) => update({ codexDragDisabled: !enabled })} /></SettingsRow>}
              </div>
            </ExpandableAgentRow>
          );
        })}
      </div>

      {addApiFor && (
        <CodingHubModal
          ariaLabel={t("agents.addApiEntry")}
          busy={busyKey !== null}
          onClose={() => {
            setAddApiFor(null);
            setAddApiPoolId("");
          }}
          className="ch-agents-dialog"
          dialogProps={{ "data-add-api-entry-dialog": addApiFor.id, "data-ch-agents": "1" }}
        >
          <h4>{t("agents.addApiEntry")}</h4>
          {apiPoolError ? (
            <p className="ch-agents-warning" role="alert" data-add-api-pool-error="1">
              {t("agents.readFailed")}（{apiPoolError}）{" "}
              <ActionButton data-action="retry-api-pool" onClick={() => void retryApiPool()}>
                {t("agents.retry")}
              </ActionButton>
            </p>
          ) : poolEntries.length === 0 ? (
            <p className="ch-agents-muted">{t("agents.addApiEntryEmpty")}</p>
          ) : (
            poolEntries.map((entry) => {
              const reason = apiEntryBlockReason(addApiFor.id, entry, vendorPresets);
              const disabled = reason !== null || watching;
              return (
                <label key={entry.id} className="ch-agents-checkbox">
                  <input
                    type="radio"
                    name={`add-api-entry-${addApiFor.id}`}
                    data-add-api-pool={entry.id}
                    checked={addApiPoolId === entry.id}
                    disabled={disabled}
                    onChange={() => setAddApiPoolId(entry.id)}
                  />
                  <span>{entry.label}</span>
                  {reason === "no-preset" && (
                    <span data-add-api-disabled-reason={entry.id} className="ch-agents-muted">
                      {t("agents.noPresetForAgent")}
                    </span>
                  )}
                  {reason === "missing-url" && (
                    <span data-add-api-disabled-reason={entry.id} className="ch-agents-muted">
                      {t("agents.missingProtocolUrl")}
                    </span>
                  )}
                </label>
              );
            })
          )}
          <div className="ch-agents-remove-actions">
            <ActionButton
              data-action="cancel-add-api-entry"
              disabled={busyKey !== null}
              onClick={() => {
                setAddApiFor(null);
                setAddApiPoolId("");
              }}
            >
              {t("agents.cancel")}
            </ActionButton>
            <ActionButton
              data-action="confirm-add-api-entry"
              disabled={watching || busyKey !== null || addApiPoolId === ""}
              onClick={() => void onConfirmAddApiEntry()}
            >
              {t("agents.addApiEntry")}
            </ActionButton>
          </div>
        </CodingHubModal>
      )}

      {apiSettingsTarget && (
        <ApiEntrySettingsDialog
          profileId={apiSettingsTarget.profileId}
          agent={apiSettingsTarget.agent}
          poolEntryId={apiSettingsTarget.poolEntryId}
          onClose={() => setApiSettingsTarget(null)}
          onSaved={() => {
            setApiSettingsTarget(null);
            void loadAll();
          }}
        />
      )}

      {piReplacePending && (
        <CodingHubModal
          busy={busyKey !== null}
          onClose={() => setPiReplacePending(null)}
          className="ch-agents-dialog"
          dialogProps={{ "data-pi-login-replace-confirm": "1", "data-ch-agents": "1" }}
        >
          <p>{t("agents.piLoginReplaceHint")}</p>
          <div className="ch-agents-remove-actions">
            <ActionButton
              data-action="cancel-pi-login-replace"
              disabled={busyKey !== null}
              onClick={() => setPiReplacePending(null)}
            >
              {t("agents.cancel")}
            </ActionButton>
            <ActionButton
              variant="danger"
              data-action="confirm-pi-login-replace"
              disabled={watching || busyKey !== null}
              onClick={() => {
                const pending = piReplacePending;
                setPiReplacePending(null);
                void onPiLogin(pending.provider, true);
              }}
            >
              {t("agents.piLoginConfirmReplace")}
            </ActionButton>
          </div>
        </CodingHubModal>
      )}

      {piUnbindPending && (
        <CodingHubModal
          onClose={() => setPiUnbindPending(null)}
          className="ch-agents-dialog"
          dialogProps={{ "data-pi-unbind-confirm": "1", "data-ch-agents": "1" }}
        >
          <p>{t("agents.piUnbindTitle")}</p>
          <p>
            {t("agents.piUnbindAffectedDefault", {
              model: piUnbindPending.defaultModel !== "" ? piUnbindPending.defaultModel : "—",
            })}
          </p>
          <p>
            {t("agents.piUnbindAffectedSubagent", {
              model:
                piUnbindPending.subagentModel !== "" ? piUnbindPending.subagentModel : "—",
            })}
          </p>
          <div className="ch-agents-remove-actions">
            <ActionButton data-action="cancel-pi-unbind" onClick={() => setPiUnbindPending(null)}>
              {t("agents.cancel")}
            </ActionButton>
            <ActionButton
              variant="danger"
              data-action="confirm-pi-unbind"
              disabled={watching}
              onClick={() => {
                const pending = piUnbindPending;
                setPiUnbindPending(null);
                void onBind(pending.cap, pending.nextPoolIds);
              }}
            >
              {t("agents.confirmUnbind")}
            </ActionButton>
          </div>
        </CodingHubModal>
      )}

      {removeCandidate && (
        <CodingHubModal
          busy={busyKey !== null}
          onClose={() => {
            setRemoveCandidate(null);
            setCopiedPath(false); setCopyPathFailed(false);
          }}
          className="ch-agents-remove-confirm"
          dialogProps={{ "data-remove-confirm": "1", "data-ch-agents": "1" }}
        >
          <p ref={candidatePathRef}>{t("agents.removeConfirmKeepDir", { path: candidatePathLabel })}</p>
          {copiedPath && <span className="ch-agents-muted">{t("agents.copied")}</span>}
          {copyPathFailed && (
            <span role="status" data-copy-path-manual="1" className="ch-agents-muted">
              {t("agents.copyFailedManual")}
            </span>
          )}
          <div className="ch-agents-remove-actions">
            <ActionButton data-action="copy-path" onClick={() => void onCopyCandidatePath()}>
              {t("agents.copyPath")}
            </ActionButton>
            <ActionButton
              data-action="cancel-remove"
              disabled={busyKey !== null}
              onClick={() => {
                setRemoveCandidate(null);
                setCopiedPath(false); setCopyPathFailed(false);
              }}
            >
              {t("agents.cancel")}
            </ActionButton>
            <ActionButton
              variant="danger"
              data-action="confirm-remove"
              disabled={watching || busyKey !== null}
              onClick={() => void onConfirmRemove()}
            >
              {t("agents.confirmRemove")}
            </ActionButton>
          </div>
        </CodingHubModal>
      )}
    </section>
  );
}

export default CodingHubAgentsPage;
