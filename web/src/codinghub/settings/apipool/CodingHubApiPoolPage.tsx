import { useCallback, useEffect, useState, type ReactNode } from "react";
import "./apipool.css";
import { buildEditablePoolModels, deselectAllPoolModels, mergeFetchedPoolModels, selectAllPoolModels, togglePoolModelSelection } from "./poolModelSelection.ts";

import { useLocale, useT } from "../../../lib/i18n.ts";
import {
  createApiPoolEntry,
  createUserVendor,
  deleteApiPoolEntry,
  deleteUserVendor,
  fetchApiPoolEntries,
  fetchApiPoolModels,
  fetchVendorPresets,
  importExistingApiPoolEntries,
  localizedVendorLabel,
  presetProtocolUrls,
  refreshApiPoolModels,
  testApiPoolEntry,
  updateApiPoolEntry,
  updateUserVendor,
  type ApiPoolEntry,
  type ApiPoolImportEntry,
  type ApiPoolUpsertInput,
  type UserVendorView,
  type VendorPresetView,
} from "./api.ts";
import { isUserVendorId } from "../agents/displayOrder.ts";
import {
  VENDOR_PRESETS,
  type VendorGroupBinding,
  type VendorPreset,
  type VendorProtocolGroup,
  type VendorVariant,
} from "./vendorRegistry.ts";
import {
  AccountRow,
  ActionButton,
  SettingsSection,
  VendorBadge,
  type AccountBadge,
} from "../ui/index.ts";
import { CodingHubModal } from "../../ui/index.ts";

const GROUP_KEYS: readonly VendorProtocolGroup[] = ["claude", "codex", "pi", "generic"];

interface FormDraft {
  editingId: string | null;
  name: string;
  vendorId: string;
  endpointId: string;
  apiKey: string;
  anthropicUrl: string;
  openaiUrl: string;
  /** pi 自定义地址（中转/代理）；留空且 pi 自带供应商时使用 Pi 自带地址（C676 / I-331） */
  piUrl: string;
  vendorName: string;
  availableModels: string[];
  selectedModels: string[];
  staleModels: string[];
}

function findVendor(presets: readonly VendorPreset[], vendorId: string): VendorPreset | undefined {
  return presets.find((preset) => preset.id === vendorId);
}

function findVariant(
  presets: readonly VendorPreset[],
  vendorId: string,
  endpointId: string,
): VendorVariant | undefined {
  return findVendor(presets, vendorId)?.variants.find((variant) => variant.id === endpointId);
}

function firstVisibleVariant(vendor: VendorPreset | undefined): VendorVariant | undefined {
  return vendor?.variants.find((variant) => !variant.hidden) ?? vendor?.variants[0];
}

/**
 * 端点下拉可见变体（C678 / D-068）：新增时过滤 hidden 变体；编辑时仅保留
 * 当前条目原 endpointId 或当前已选中的 hidden 变体（切走再切回不丢，其他 hidden 仍隐藏）。
 */
function visibleEndpointVariants(
  vendor: VendorPreset | undefined,
  editingEntry: Pick<ApiPoolEntry, "vendorId" | "provider" | "endpointId"> | null,
  currentVendorId: string,
  currentEndpointId: string,
  isEditing: boolean,
): VendorVariant[] {
  if (!vendor) return [];
  return vendor.variants.filter((variant) => {
    if (!variant.hidden) return true;
    if (!isEditing) return false;
    if (variant.id === currentEndpointId) return true;
    if (
      editingEntry &&
      (editingEntry.vendorId || editingEntry.provider) === currentVendorId &&
      editingEntry.endpointId === variant.id
    ) {
      return true;
    }
    return false;
  });
}

function vendorLabel(presets: readonly VendorPreset[], vendorId: string, locale: string): string {
  const vendor = findVendor(presets, vendorId);
  return vendor ? localizedVendorLabel(vendor, locale) : vendorId;
}

function endpointLabel(
  presets: readonly VendorPreset[],
  entry: Pick<ApiPoolEntry, "vendorId" | "endpointId">,
  locale: string,
): string {
  const variant = findVariant(presets, entry.vendorId, entry.endpointId);
  return variant ? localizedVendorLabel(variant, locale, entry.vendorId) : entry.endpointId;
}

function computeIncompatibleBoundAgents(
  boundAgents: readonly string[],
  vendorId: string,
  endpointId: string,
  anthropicUrl: string,
  openaiUrl: string,
  presets: readonly VendorPreset[],
): string[] {
  if (boundAgents.length === 0) return [];
  const variant = findVariant(presets, vendorId, endpointId);
  // C676 / I-331：pi 且绑定为 Pi 原生自带（piNativeBuiltin === true）时空 baseUrl 合法
  // （使用 Pi 自带地址），不得判为缺少接入地址而拦截勾选或报错。
  const bindingMissingUrl = (agent: string, binding: VendorGroupBinding | undefined): boolean =>
    !binding ||
    ((binding.baseUrl ?? "").trim() === "" && !(agent === "pi" && binding.piNativeBuiltin === true));
  const out: string[] = [];
  for (const agent of boundAgents) {
    if (vendorId === "custom") {
      const ok = agent === "claude" ? anthropicUrl.trim() !== "" : openaiUrl.trim() !== "";
      if (!ok) out.push(agent);
    } else if (isUserVendorId(vendorId)) {
      // 用户供应商走普通预设路径：claude/codex/pi 看对应绑定，其余 agent 看 generic（OpenAI）绑定。
      const binding =
        agent === "claude" ? variant?.claude : agent === "codex" ? variant?.codex : agent === "pi" ? variant?.pi : variant?.generic;
      if (bindingMissingUrl(agent, binding)) out.push(agent);
    } else if (agent === "claude" || agent === "codex" || agent === "pi") {
      const binding = variant?.[agent];
      if (bindingMissingUrl(agent, binding)) out.push(agent);
    } else {
      // kimi / grok / copilot / muse 等无预设地址，切换到非 custom 供应商均不兼容。
      out.push(agent);
    }
  }
  return out;
}

function formatLocalTimestamp(raw: string): string {
  const trimmed = raw.trim();
  if (trimmed === "") return "";
  const date = new Date(trimmed);
  if (Number.isNaN(date.getTime())) return trimmed;
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())} ${pad(date.getHours())}:${pad(date.getMinutes())}`;
}

function errorTextOf(body: Record<string, unknown>, status: number): string {
  if (typeof body.error === "string" && body.error !== "") return body.error;
  if (typeof body.message === "string" && body.message !== "") return body.message;
  return `HTTP ${status}`;
}

interface VendorGroup {
  vendorId: string;
  entries: ApiPoolEntry[];
}

/** 按供应商分组（组序跟随预设表，未知供应商按首现序殿后），组内 createdAt 升序。 */
export function groupApiPoolEntriesByVendor(
  entries: readonly ApiPoolEntry[],
  presets: readonly VendorPreset[] = VENDOR_PRESETS,
): VendorGroup[] {
  const byVendor = new Map<string, ApiPoolEntry[]>();
  for (const entry of entries) {
    const key = entry.vendorId || entry.provider || "custom";
    const list = byVendor.get(key);
    if (list) list.push(entry);
    else byVendor.set(key, [entry]);
  }
  const createdAtValue = (entry: ApiPoolEntry): number => {
    const parsed = Date.parse(entry.createdAt);
    return Number.isFinite(parsed) ? parsed : 0;
  };
  for (const list of byVendor.values()) {
    list.sort((a, b) => createdAtValue(a) - createdAtValue(b) || a.id.localeCompare(b.id));
  }
  const orderOf = (vendorId: string): number => {
    const index = presets.findIndex((preset) => preset.id === vendorId);
    return index === -1 ? presets.length : index;
  };
  return [...byVendor.entries()]
    .map(([vendorId, groupEntries], firstSeen) => ({ vendorId, entries: groupEntries, firstSeen }))
    .sort((a, b) => orderOf(a.vendorId) - orderOf(b.vendorId) || a.firstSeen - b.firstSeen)
    .map(({ vendorId, entries: groupEntries }) => ({ vendorId, entries: groupEntries }));
}

export function CodingHubApiPoolPage(props: {
  watching: boolean;
  onOpenPane: (paneId: string) => void;
  onCloseSettings: () => void;
}) {
  const t = useT();
  const locale = useLocale();
  const watching = props.watching;
  const [entries, setEntries] = useState<ApiPoolEntry[]>([]);
  // C568：优先服务端供应商预设表，拉取失败/404 时回落本地 vendorRegistry。
  const [presets, setPresets] = useState<readonly VendorPresetView[]>(VENDOR_PRESETS);
  const [savingVendor, setSavingVendor] = useState(false);
  const [editingVendor, setEditingVendor] = useState<{ id: string; mode: "rename" | "address" } | null>(null);
  const [vendorDraft, setVendorDraft] = useState({ label: "", anthropicUrl: "", openaiUrl: "" });
  const [vendorBusy, setVendorBusy] = useState(false);
  const [vendorError, setVendorError] = useState<string | null>(null);
  const [deletingVendorId, setDeletingVendorId] = useState<string | null>(null);
  /** 拉取服务端预设表；成功替换本地态并返回 true，失败静默回落本地预设表并返回 false（供 upsert 兜底判断）。 */
  const refreshPresets = useCallback(async (): Promise<boolean> => {
    try {
      const result = await fetchVendorPresets();
      if (result.ok && result.presets && result.presets.length > 0) {
        setPresets(result.presets);
        return true;
      }
      return false;
    } catch {
      // 拉取失败静默回落本地预设表。
      return false;
    }
  }, []);
  const [loading, setLoading] = useState(true);
  const [message, setMessage] = useState<string | null>(null);
  const [errorMessage, setErrorMessage] = useState<string | null>(null);
  const [form, setForm] = useState<FormDraft | null>(null);
  const [formError, setFormError] = useState<string | null>(null);
  const [duplicateHint, setDuplicateHint] = useState<{ existingId: string; existingName: string } | null>(null);
  const [highlightedId, setHighlightedId] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [fetchingModels, setFetchingModels] = useState(false);
  const [testingId, setTestingId] = useState<string | null>(null);
  const [testResults, setTestResults] = useState<Record<string, string>>({});
  const [refreshingId, setRefreshingId] = useState<string | null>(null);
  const [refreshResults, setRefreshResults] = useState<Record<string, string>>({});
  const [importPreview, setImportPreview] = useState<ApiPoolImportEntry[] | null>(null);
  const [importBusy, setImportBusy] = useState(false);

  const load = useCallback(async () => {
    try {
      const result = await fetchApiPoolEntries();
      if (!result.ok) {
        setErrorMessage(t("apiPool.loadFailed", { err: `HTTP ${result.status}` }));
        return;
      }
      setEntries(result.body);
    } catch (err) {
      setErrorMessage(
        t("apiPool.loadFailed", { err: err instanceof Error ? err.message : String(err) }),
      );
    } finally {
      setLoading(false);
    }
  }, [t]);

  useEffect(() => {
    void load();
  }, [load]);

  useEffect(() => {
    void refreshPresets();
  }, [refreshPresets]);

  // 409「查看该条目」后高亮定位：滚动到对应行并短暂高亮，随后自动清除。
  useEffect(() => {
    if (!highlightedId) return;
    try {
      const target = [...document.querySelectorAll("[data-pool-entry]")].find(
        (el) => el.getAttribute("data-pool-entry") === highlightedId,
      );
      if (target && typeof target.scrollIntoView === "function") {
        target.scrollIntoView({ block: "center" });
      }
    } catch {
      // happy-dom 等环境滚动未实现时忽略，列表高亮仍生效。
    }
    const timer = setTimeout(() => setHighlightedId(null), 3000);
    return () => clearTimeout(timer);
  }, [highlightedId]);

  const groups = groupApiPoolEntriesByVendor(entries, presets);

  const openCreate = () => {
    if (watching || busy) return;
    const vendor = presets[0] ?? VENDOR_PRESETS[0]!;
    const variant = firstVisibleVariant(vendor);
    setFormError(null);
    setDuplicateHint(null);
    setForm({
      editingId: null,
      name: "",
      vendorId: vendor.id,
      endpointId: variant?.id ?? "",
      apiKey: "",
      anthropicUrl: "",
      openaiUrl: "",
      piUrl: "",
      vendorName: "",
      availableModels: [],
      selectedModels: [],
      staleModels: [],
    });
  };

  const openEdit = (entry: ApiPoolEntry) => {
    if (watching || busy) return;
    setFormError(null);
    setDuplicateHint(null);
    setForm({
      editingId: entry.id,
      name: entry.name,
      vendorId: entry.vendorId || entry.provider,
      endpointId: entry.endpointId,
      apiKey: "",
      anthropicUrl: entry.customUrls?.anthropic ?? "",
      openaiUrl: entry.customUrls?.openai ?? "",
      piUrl: entry.customUrls?.openai ?? "",
      vendorName: "",
      availableModels: buildEditablePoolModels(entry.models, entry.modelDetails),
      selectedModels: [...entry.models],
      staleModels: [],
    });
  };

  const closeForm = () => {
    setForm(null);
    setFormError(null);
    setDuplicateHint(null);
  };

  const onViewExistingEntry = () => {
    if (!duplicateHint) return;
    const existingId = duplicateHint.existingId;
    closeForm();
    setHighlightedId(existingId);
  };

  const patchForm = (patch: Partial<FormDraft>) => {
    setForm((prev) => (prev ? { ...prev, ...patch } : prev));
  };

  const onVendorChange = (vendorId: string) => {
    const vendor = findVendor(presets, vendorId);
    const variant = firstVisibleVariant(vendor);
    patchForm({
      vendorId,
      endpointId: variant?.id ?? "",
      piUrl: "",
      availableModels: [],
      selectedModels: [],
      staleModels: [],
    });
  };

  const onEndpointChange = (endpointId: string) => {
    patchForm({
      endpointId,
      piUrl: "",
      availableModels: [],
      selectedModels: [],
      staleModels: [],
    });
  };

  const providerOf = (draft: FormDraft): string => {
    const variant = findVariant(presets, draft.vendorId, draft.endpointId);
    return (
      variant?.generic?.providerId ??
      variant?.codex?.providerId ??
      variant?.pi?.providerId ??
      draft.vendorId
    );
  };

  const baseUrlOf = (draft: FormDraft): string => {
    if (draft.vendorId === "custom") return draft.anthropicUrl.trim();
    const variant = findVariant(presets, draft.vendorId, draft.endpointId);
    return (
      variant?.claude?.baseUrl ||
      variant?.generic?.baseUrl ||
      variant?.codex?.baseUrl ||
      variant?.pi?.baseUrl ||
      ""
    );
  };

  const toggleModel = (model: string, checked: boolean) =>
    setForm((prev) => (prev ? { ...prev, selectedModels: togglePoolModelSelection(prev.selectedModels, model, checked) } : prev));

  const onFetchModels = async () => {
    if (watching || fetchingModels || !form) return;
    setFetchingModels(true);
    setFormError(null);
    try {
      const isCustom = form.vendorId === "custom";
      const result = await fetchApiPoolModels({
        ...(form.editingId ? { id: form.editingId } : {}),
        vendorId: form.vendorId,
        endpointId: form.endpointId,
        provider: providerOf(form),
        baseUrl: baseUrlOf(form),
        ...(isCustom
          ? { customUrls: { anthropic: form.anthropicUrl.trim(), openai: form.openaiUrl.trim() } }
          : form.piUrl.trim() !== ""
            ? { customUrls: { openai: form.piUrl.trim() } }
            : {}),
        ...(form.apiKey.trim() !== "" ? { apiKey: form.apiKey } : {}),
      });
      if (!result.ok) {
        setFormError(t("apiPool.fetchModelsFailed", { err: result.error ?? `HTTP ${result.status}` }));
        return;
      }
      setForm((prev) => (prev ? { ...prev, ...mergeFetchedPoolModels(result.models, prev.selectedModels) } : prev));
    } catch (err) {
      setFormError(
        t("apiPool.fetchModelsFailed", { err: err instanceof Error ? err.message : String(err) }),
      );
    } finally {
      setFetchingModels(false);
    }
  };

  const onSave = async () => {
    if (watching || busy || !form) return;
    if (form.name.trim() === "") {
      setFormError(t("apiPool.nameRequired"));
      return;
    }
    const isCustom = form.vendorId === "custom";
    const input: ApiPoolUpsertInput = {
      name: form.name.trim(),
      vendorId: form.vendorId,
      endpointId: form.endpointId,
      provider: providerOf(form),
      baseUrl: baseUrlOf(form),
      customUrls: isCustom
        ? { anthropic: form.anthropicUrl.trim(), openai: form.openaiUrl.trim() }
        : form.piUrl.trim() !== ""
          ? { openai: form.piUrl.trim() }
          : null,
      models: [...form.selectedModels],
      ...(form.apiKey !== "" ? { apiKey: form.apiKey } : {}),
    };
    setBusy(true);
    setFormError(null);
    setDuplicateHint(null);
    setMessage(null);
    setErrorMessage(null);
    try {
      const result = form.editingId
        ? await updateApiPoolEntry(form.editingId, input)
        : await createApiPoolEntry(input);
      if (result.ok) {
        closeForm();
        setMessage(`${t("apiPool.saved")} ${t("apiPool.effectiveNextSession")}`);
        await load();
      } else {
        const existingId =
          result.existingId ??
          (typeof result.body.existingId === "string" && result.body.existingId !== ""
            ? result.body.existingId
            : null);
        const existingName =
          result.existingName ??
          (typeof result.body.existingName === "string" && result.body.existingName !== ""
            ? result.body.existingName
            : null);
        if (result.status === 409 && existingId) {
          setDuplicateHint({ existingId, existingName: existingName || existingId });
          setFormError(null);
        } else {
          setFormError(t("apiPool.saveFailed", { err: errorTextOf(result.body, result.status) }));
        }
      }
    } catch (err) {
      setFormError(
        t("apiPool.saveFailed", { err: err instanceof Error ? err.message : String(err) }),
      );
    } finally {
      setBusy(false);
    }
  };

  /**
   * 刷新失败时的兜底插入：直接用解析结果自带的后端预设视图（`view.preset`，变体 id 为后端值），
   * 已在表内则就地替换；不在表内则插入到 `custom` 之前（后端合并序：内置 + 用户 + custom 最后），
   * 绝不追加到 `custom` 之后。刷新成功时调用方不再调用本函数（服务端列表已含该供应商）。
   */
  const upsertPresetView = (view: UserVendorView) => {
    const preset = view.preset;
    if (!preset) return;
    setPresets((prev) => {
      if (prev.some((p) => p.id === preset.id)) {
        return prev.map((p) => (p.id === preset.id ? preset : p));
      }
      const customIndex = prev.findIndex((p) => p.id === "custom");
      if (customIndex === -1) return [...prev, preset];
      const next = [...prev];
      next.splice(customIndex, 0, preset);
      return next;
    });
  };

  const vendorConflictText = (body: { status: number; existingLabel: string | null }): string | null =>
    body.status === 409 && body.existingLabel
      ? t("apiPool.vendorDuplicate", { label: body.existingLabel })
      : null;

  const onSaveAsVendor = async () => {
    if (watching || savingVendor || !form) return;
    const label = form.vendorName.trim();
    if (label === "") {
      setFormError(t("apiPool.vendorNameRequired"));
      return;
    }
    const anthropicUrl = form.anthropicUrl.trim();
    const openaiUrl = form.openaiUrl.trim();
    if (anthropicUrl === "" && openaiUrl === "") return;
    setSavingVendor(true);
    setFormError(null);
    try {
      const result = await createUserVendor({
        label,
        ...(anthropicUrl !== "" ? { anthropicUrl } : {}),
        ...(openaiUrl !== "" ? { openaiUrl } : {}),
      });
      if (result.ok && result.vendor) {
        const refreshed = await refreshPresets();
        if (!refreshed) upsertPresetView(result.vendor);
        // 端点一律取后端返回预设的 variants[0].id（如用户供应商 "default"），绝不写死。
        const endpointId =
          result.vendor.preset?.variants[0]?.id ?? result.vendor.variants?.[0]?.id ?? result.vendor.endpointId ?? "";
        patchForm({ vendorId: result.vendor.id, endpointId, vendorName: "" });
        setMessage(t("apiPool.vendorSaved"));
      } else {
        setFormError(
          vendorConflictText(result) ??
            t("apiPool.vendorSaveFailed", { err: result.error ?? `HTTP ${result.status}` }),
        );
      }
    } catch (err) {
      setFormError(
        t("apiPool.vendorSaveFailed", { err: err instanceof Error ? err.message : String(err) }),
      );
    } finally {
      setSavingVendor(false);
    }
  };

  const startVendorEdit = (vendor: VendorPresetView, mode: "rename" | "address") => {
    if (watching || vendorBusy) return;
    setDeletingVendorId(null);
    const urls = presetProtocolUrls(vendor);
    setEditingVendor({ id: vendor.id, mode });
    setVendorDraft({ label: vendor.label, anthropicUrl: urls.anthropic, openaiUrl: urls.openai });
    setVendorError(null);
  };

  const onSaveVendorEdit = async (vendor: VendorPresetView) => {
    if (watching || vendorBusy || !editingVendor) return;
    const isRename = editingVendor.mode === "rename";
    if (isRename && vendorDraft.label.trim() === "") {
      setVendorError(t("apiPool.vendorNameRequired"));
      return;
    }
    if (!isRename && vendorDraft.anthropicUrl.trim() === "" && vendorDraft.openaiUrl.trim() === "") {
      setVendorError(t("apiPool.vendorUrlRequired"));
      return;
    }
    setVendorBusy(true);
    setVendorError(null);
    try {
      const result = isRename
        ? await updateUserVendor(vendor.id, { label: vendorDraft.label.trim() })
        : await updateUserVendor(vendor.id, {
            anthropicUrl: vendorDraft.anthropicUrl.trim(),
            openaiUrl: vendorDraft.openaiUrl.trim(),
          });
      if (result.ok && result.vendor) {
        const refreshed = await refreshPresets();
        if (!refreshed) upsertPresetView(result.vendor);
        setEditingVendor(null);
        setMessage(t("apiPool.vendorSaved"));
      } else if (result.ok) {
        await refreshPresets();
        setEditingVendor(null);
      } else {
        setVendorError(
          vendorConflictText(result) ??
            t("apiPool.vendorSaveFailed", { err: result.error ?? `HTTP ${result.status}` }),
        );
      }
    } catch (err) {
      setVendorError(
        t("apiPool.vendorSaveFailed", { err: err instanceof Error ? err.message : String(err) }),
      );
    } finally {
      setVendorBusy(false);
    }
  };

  const onDeleteVendor = async (vendor: VendorPresetView) => {
    if (watching || vendorBusy) return;
    if ((vendor.inUse ?? 0) > 0) return;
    setVendorBusy(true);
    setVendorError(null);
    setMessage(null);
    try {
      const result = await deleteUserVendor(vendor.id);
      if (result.ok) {
        await refreshPresets();
        setPresets((prev) => prev.filter((p) => p.id !== vendor.id));
        if (editingVendor?.id === vendor.id) setEditingVendor(null);
      } else if (result.status === 409 && result.inUse !== null) {
        setVendorError(t("apiPool.vendorDeleteInUse", { count: result.inUse }));
      } else {
        setVendorError(
          t("apiPool.vendorDeleteFailed", { err: result.error ?? `HTTP ${result.status}` }),
        );
      }
    } catch (err) {
      setVendorError(
        t("apiPool.vendorDeleteFailed", { err: err instanceof Error ? err.message : String(err) }),
      );
    } finally {
      setDeletingVendorId(null);
      setVendorBusy(false);
    }
  };

  const onTest = async (entry: ApiPoolEntry) => {
    if (watching || testingId) return;
    setTestingId(entry.id);
    try {
      const result = await testApiPoolEntry(entry.id);
      const text = result.ok
        ? result.latencyMs != null
          ? t("apiPool.testOk", { ms: result.latencyMs })
          : result.message && !result.message.startsWith("HTTP ")
            ? result.message
            : t("apiPool.testOkPlain")
        : t("apiPool.testFailed", { err: result.message });
      setTestResults((prev) => ({ ...prev, [entry.id]: text }));
    } catch (err) {
      setTestResults((prev) => ({
        ...prev,
        [entry.id]: t("apiPool.testFailed", {
          err: err instanceof Error ? err.message : String(err),
        }),
      }));
    } finally {
      setTestingId(null);
    }
  };

  const onRefreshModels = async (entry: ApiPoolEntry) => {
    if (watching || refreshingId) return;
    setRefreshingId(entry.id);
    try {
      const result = await refreshApiPoolModels(entry.id);
      if (result.ok) {
        setEntries((prev) =>
          prev.map((item) =>
            item.id === entry.id
              ? {
                  ...item,
                  models: result.models,
                  ...(result.modelDetails ? { modelDetails: result.modelDetails } : {}),
                  modelsUpdatedAt: result.modelsUpdatedAt,
                  modelsStale: false,
                }
              : item,
          ),
        );
        setRefreshResults((prev) => ({
          ...prev,
          [entry.id]: t("apiPool.refreshModelsOk", { count: result.models.length }),
        }));
      } else {
        setRefreshResults((prev) => ({
          ...prev,
          [entry.id]: t("apiPool.refreshModelsFailed", {
            err: result.error ?? `HTTP ${result.status}`,
          }),
        }));
      }
    } catch (err) {
      setRefreshResults((prev) => ({
        ...prev,
        [entry.id]: t("apiPool.refreshModelsFailed", {
          err: err instanceof Error ? err.message : String(err),
        }),
      }));
    } finally {
      setRefreshingId(null);
    }
  };

  const onDelete = async (entry: ApiPoolEntry) => {
    if (watching || busy) return;
    setMessage(null);
    setErrorMessage(null);
    // 已绑定 agent 的条目直接拦截并列出引用方，不发起删除请求。
    if (entry.boundAgents.length > 0) {
      setErrorMessage(t("apiPool.deleteBlocked", { agents: entry.boundAgents.join(", ") }));
      return;
    }
    setBusy(true);
    try {
      const result = await deleteApiPoolEntry(entry.id);
      if (result.ok) {
        await load();
      } else if (result.references.length > 0) {
        const blocked = t("apiPool.deleteBlocked", { agents: result.references.join(", ") });
        setErrorMessage(result.error && !blocked.includes(result.error) ? `${blocked}（${result.error}）` : blocked);
      } else {
        setErrorMessage(t("apiPool.deleteFailed", { err: result.error ?? `HTTP ${result.status}` }));
      }
    } catch (err) {
      setErrorMessage(
        t("apiPool.deleteFailed", { err: err instanceof Error ? err.message : String(err) }),
      );
    } finally {
      setBusy(false);
    }
  };

  const onImportPreview = async () => {
    if (watching || importBusy) return;
    setImportBusy(true);
    setMessage(null);
    setErrorMessage(null);
    try {
      const result = await importExistingApiPoolEntries(true);
      if (!result.ok) {
        setErrorMessage(t("apiPool.importFailed", { err: result.error ?? `HTTP ${result.status}` }));
        return;
      }
      setImportPreview(result.entries);
    } catch (err) {
      setErrorMessage(
        t("apiPool.importFailed", { err: err instanceof Error ? err.message : String(err) }),
      );
    } finally {
      setImportBusy(false);
    }
  };

  const onImportConfirm = async () => {
    if (watching || importBusy) return;
    setImportBusy(true);
    try {
      const result = await importExistingApiPoolEntries(false);
      if (!result.ok) {
        setErrorMessage(t("apiPool.importFailed", { err: result.error ?? `HTTP ${result.status}` }));
        return;
      }
      setImportPreview(null);
      setMessage(t("apiPool.importDone", { count: result.count ?? 0 }));
      await load();
    } catch (err) {
      setErrorMessage(
        t("apiPool.importFailed", { err: err instanceof Error ? err.message : String(err) }),
      );
    } finally {
      setImportBusy(false);
    }
  };

  const myVendors = presets.filter((p) => p.userDefined === true);
  const currentVendor = form ? findVendor(presets, form.vendorId) : undefined;
  const currentVariant = form ? findVariant(presets, form.vendorId, form.endpointId) : undefined;
  const isCustomForm = form?.vendorId === "custom";
  const editingEntryForForm = form?.editingId
    ? entries.find((entry) => entry.id === form.editingId) ?? null
    : null;
  const visibleVariants = form
    ? visibleEndpointVariants(
        currentVendor,
        editingEntryForForm,
        form.vendorId,
        form.endpointId,
        form.editingId !== null,
      )
    : [];

  return (
    <section data-ch-api-pool-page="1" aria-label={t("apiPool.title")}>
      <div data-apipool-header="1">
        <h3>{t("apiPool.title")}</h3>
        <ActionButton
          variant="default"
          data-apipool-action="import-existing"
          disabled={watching || importBusy}
          onClick={() => void onImportPreview()}
        >
          {t("apiPool.importFromExisting")}
        </ActionButton>
        <ActionButton
          variant="primary"
          data-apipool-action="create"
          disabled={watching || busy}
          onClick={openCreate}
        >
          {t("apiPool.addApi")}
        </ActionButton>
        <ActionButton
          variant="default"
          data-apipool-action="close"
          onClick={() => props.onCloseSettings()}
        >
          {t("apiPool.close")}
        </ActionButton>
      </div>

      {watching && (
        <p role="status" data-apipool-readonly="1">
          {t("apiPool.readonlyHint")}
        </p>
      )}
      {message !== null && <p role="status">{message}</p>}
      {errorMessage !== null && (
        <p role="alert" data-apipool-error="1">
          {errorMessage}
        </p>
      )}

      {loading ? (
        <p>{t("apiPool.loading")}</p>
      ) : entries.length === 0 ? (
        <p>{t("apiPool.empty")}</p>
      ) : (
        groups.map((group) => (
          <SettingsSection
            key={group.vendorId}
            icon={
              <VendorBadge
                vendorId={group.vendorId}
                label={vendorLabel(presets, group.vendorId, locale)}
                size="md"
              />
            }
            title={vendorLabel(presets, group.vendorId, locale)}
            dataSection={`vendor-${group.vendorId}`}
            data-apipool-vendor-group={group.vendorId}
          >
            {group.entries.map((entry) => {
              const testText = testResults[entry.id];
              const refreshText = refreshResults[entry.id];
              const isRefreshing = refreshingId === entry.id;
              const badges: AccountBadge[] =
                entry.boundAgents.length > 0
                  ? [
                      {
                        label: t("apiPool.boundAgents", {
                          count: entry.boundAgents.length,
                          agents: entry.boundAgents.join(", "),
                        }),
                        tone: "accent",
                      },
                    ]
                  : [{ label: t("apiPool.unboundAgents"), tone: "neutral" }];
              badges.push({
                label: t("apiPool.modelsCount", { count: entry.models.length }),
                tone: "neutral",
                dataAttr: { "data-apipool-models-count": "1" },
              });
              if (entry.modelsStale === true) {
                badges.push({
                  label: t("apiPool.modelsStaleHint"),
                  tone: "warning",
                  dataAttr: { "data-apipool-stale": "1" },
                });
              }
              const extraItems: ReactNode[] = [];
              if (entry.modelsUpdatedAt) {
                extraItems.push(
                  <span key="models-updated-at" data-apipool-models-updated-at="1" title={entry.modelsUpdatedAt}>
                    {t("apiPool.modelsUpdatedAt", { time: formatLocalTimestamp(entry.modelsUpdatedAt) })}
                  </span>,
                );
              }
              if (refreshText) {
                extraItems.push(
                  <span key="refresh-result" role="status" data-apipool-refresh-result={entry.id}>
                    {refreshText}
                  </span>,
                );
              }
              if (testText) {
                extraItems.push(
                  <p key="test-result" role="status" data-apipool-test-result={entry.id}>
                    {testText}
                  </p>,
                );
              }
              // C676 / I-331：pi 自带供应商且无自定义 pi 地址时，列表条目显示「使用 pi 自带地址」。
              const entryPiBinding = findVariant(presets, entry.vendorId, entry.endpointId)?.pi;
              const entryPiBuiltInEmpty =
                ((entryPiBinding?.piNativeBuiltin === true &&
                  (entryPiBinding.baseUrl ?? "").trim() === "") ||
                  entry.piNativeBuiltin === true) &&
                (entry.customUrls?.openai ?? "").trim() === "";
              if (entryPiBuiltInEmpty) {
                extraItems.push(
                  <span key="pi-builtin" data-apipool-pi-builtin-entry={entry.id}>
                    {t("apiPool.piBuiltInEndpoint")}
                  </span>,
                );
              }
              return (
                <AccountRow
                  key={entry.id}
                  className={highlightedId === entry.id ? "is-highlighted" : undefined}
                  data-apipool-entry={entry.id}
                  data-pool-entry={entry.id}
                  data-apipool-vendor={group.vendorId}
                  title={<span data-apipool-entry-name="1">{entry.name}</span>}
                  subtitle={`${endpointLabel(presets, entry, locale)} · ${entry.keyMasked}`}
                  badges={badges}
                  extraMeta={extraItems.length > 0 ? <>{extraItems}</> : undefined}
                  actions={
                    <>
                      <ActionButton
                        data-apipool-action="refresh-models"
                        data-apipool-entry-id={entry.id}
                        disabled={watching || isRefreshing}
                        onClick={() => void onRefreshModels(entry)}
                      >
                        {isRefreshing ? t("apiPool.refreshingModels") : t("apiPool.refreshModels")}
                      </ActionButton>
                      <ActionButton
                        data-apipool-action="test"
                        data-apipool-entry-id={entry.id}
                        disabled={watching || testingId === entry.id}
                        onClick={() => void onTest(entry)}
                      >
                        {t("apiPool.test")}
                      </ActionButton>
                      <ActionButton
                        data-apipool-action="edit"
                        data-apipool-entry-id={entry.id}
                        disabled={watching || busy}
                        onClick={() => openEdit(entry)}
                      >
                        {t("apiPool.edit")}
                      </ActionButton>
                      <ActionButton
                        variant="danger"
                        data-apipool-action="delete"
                        data-apipool-entry-id={entry.id}
                        disabled={watching || busy}
                        onClick={() => void onDelete(entry)}
                      >
                        {t("apiPool.delete")}
                      </ActionButton>
                    </>
                  }
                >
                  {entry.boundAgents.length > 0 && (
                    <span data-apipool-bound-agents="1">
                      {entry.boundAgents.map((agent) => (
                        <ActionButton
                          key={agent}
                          data-apipool-bound-agent={agent}
                          onClick={() => props.onOpenPane(agent)}
                        >
                          {agent}
                        </ActionButton>
                      ))}
                    </span>
                  )}
                </AccountRow>
              );
            })}
          </SettingsSection>
        ))
      )}

      {myVendors.length > 0 && (
        <SettingsSection
          title={t("apiPool.myVendors")}
          dataSection="my-vendors"
          data-apipool-my-vendors="1"
        >
          {vendorError !== null && (
            <p role="alert" data-apipool-vendor-error="1">
              {vendorError}
            </p>
          )}
          {myVendors.map((vendor) => {
            const urls = presetProtocolUrls(vendor);
            const inUse = vendor.inUse ?? 0;
            const editing = editingVendor?.id === vendor.id ? editingVendor : null;
            const confirmingDelete = deletingVendorId === vendor.id;
            const subtitle = [urls.anthropic, urls.openai].filter((u) => u !== "").join(" · ");
            return (
              <AccountRow
                key={vendor.id}
                data-apipool-vendor={vendor.id}
                data-user-vendor={vendor.id}
                leading={<VendorBadge vendorId={vendor.id} label={localizedVendorLabel(vendor, locale)} size="md" />}
                title={
                  editing?.mode === "rename" ? (
                    <input
                      type="text"
                      data-apipool-vendor-field="label"
                      data-user-vendor-label={vendor.id}
                      aria-label={t("apiPool.vendorNamePlaceholder")}
                      placeholder={t("apiPool.vendorNamePlaceholder")}
                      value={vendorDraft.label}
                      disabled={watching || vendorBusy}
                      onChange={(event) =>
                        setVendorDraft((prev) => ({ ...prev, label: event.target.value }))
                      }
                      onKeyDown={(event) => {
                        if (event.nativeEvent.isComposing || (event as unknown as { isComposing?: boolean }).isComposing || event.keyCode === 229) return;
                        if (event.key === "Enter") {
                          event.preventDefault();
                          void onSaveVendorEdit(vendor);
                        } else if (event.key === "Escape") {
                          event.preventDefault();
                          event.stopPropagation();
                          setEditingVendor(null);
                        }
                      }}
                    />
                  ) : (
                    localizedVendorLabel(vendor, locale)
                  )
                }
                subtitle={editing?.mode === "address" ? undefined : subtitle !== "" ? subtitle : undefined}
                badges={
                  inUse > 0
                    ? [{ label: t("apiPool.vendorInUse", { count: inUse }), tone: "warning" as const }]
                    : undefined
                }
                extraMeta={
                  editing?.mode === "address" ? (
                    <>
                      <label>
                        <span>{t("apiPool.anthropicUrl")}</span>
                        <input
                          type="text"
                          data-apipool-vendor-field="anthropicUrl"
                          data-user-vendor-anthropic-url={vendor.id}
                          value={vendorDraft.anthropicUrl}
                          disabled={watching || vendorBusy}
                          onChange={(event) =>
                            setVendorDraft((prev) => ({ ...prev, anthropicUrl: event.target.value }))
                          }
                        />
                      </label>
                      <label>
                        <span>{t("apiPool.openaiUrl")}</span>
                        <input
                          type="text"
                          data-apipool-vendor-field="openaiUrl"
                          data-user-vendor-openai-url={vendor.id}
                          value={vendorDraft.openaiUrl}
                          disabled={watching || vendorBusy}
                          onChange={(event) =>
                            setVendorDraft((prev) => ({ ...prev, openaiUrl: event.target.value }))
                          }
                        />
                      </label>
                    </>
                  ) : undefined
                }
                actions={
                  editing ? (
                    <>
                      <ActionButton
                        data-apipool-vendor-action="save"
                        data-user-vendor-id={vendor.id}
                        disabled={watching || vendorBusy}
                        onClick={() => void onSaveVendorEdit(vendor)}
                      >
                        {t("apiPool.save")}
                      </ActionButton>
                      <ActionButton
                        data-apipool-vendor-action="cancel"
                        disabled={vendorBusy}
                        onClick={() => setEditingVendor(null)}
                      >
                        {t("apiPool.cancel")}
                      </ActionButton>
                    </>
                  ) : confirmingDelete ? (
                    <>
                      <span data-apipool-vendor-delete-confirm={vendor.id} role="alert">
                        {t("apiPool.vendorDeleteConfirmText", { label: vendor.label })}
                      </span>
                      <ActionButton
                        variant="danger"
                        data-apipool-vendor-action="delete-confirm"
                        data-user-vendor-id={vendor.id}
                        disabled={watching || vendorBusy}
                        onClick={() => void onDeleteVendor(vendor)}
                      >
                        {t("apiPool.vendorDeleteConfirm")}
                      </ActionButton>
                      <ActionButton
                        data-apipool-vendor-action="delete-cancel"
                        data-user-vendor-id={vendor.id}
                        disabled={vendorBusy}
                        onClick={() => setDeletingVendorId(null)}
                      >
                        {t("apiPool.cancel")}
                      </ActionButton>
                    </>
                  ) : (
                    <>
                      <ActionButton
                        data-apipool-vendor-action="rename"
                        data-user-vendor-id={vendor.id}
                        disabled={watching || vendorBusy}
                        onClick={() => startVendorEdit(vendor, "rename")}
                      >
                        {t("apiPool.vendorRename")}
                      </ActionButton>
                      <ActionButton
                        data-apipool-vendor-action="edit-address"
                        data-user-vendor-id={vendor.id}
                        disabled={watching || vendorBusy}
                        onClick={() => startVendorEdit(vendor, "address")}
                      >
                        {t("apiPool.vendorEditAddress")}
                      </ActionButton>
                      <ActionButton
                        variant="danger"
                        data-apipool-vendor-action="delete"
                        data-user-vendor-id={vendor.id}
                        disabled={watching || vendorBusy || inUse > 0}
                        onClick={() => setDeletingVendorId(vendor.id)}
                      >
                        {t("apiPool.delete")}
                      </ActionButton>
                    </>
                  )
                }
              />
            );
          })}
        </SettingsSection>
      )}

      {form && (
        <CodingHubModal
          ariaLabel={form.editingId ? t("apiPool.formEdit") : t("apiPool.formNew")}
          onClose={closeForm}
          busy={busy}
          className="ch-apipool-dialog-card"
          desktopMaxWidth="720px"
          backdropClassName="ch-apipool-backdrop"
          backdropProps={{ "data-apipool-backdrop": "entry-form" }}
          dialogProps={{ "data-apipool-dialog": "entry-form", "data-ch-api-pool-page": "1" }}
        >
          <div className="ch-apipool-dialog-header">
            <h4>{form.editingId ? t("apiPool.formEdit") : t("apiPool.formNew")}</h4>
            <ActionButton data-apipool-action="close-dialog" disabled={busy} onClick={closeForm}>
              {t("apiPool.close")}
            </ActionButton>
          </div>
          {formError !== null && (
            <p role="alert" data-apipool-form-error="1">
              {formError}
            </p>
          )}
          {duplicateHint && (
            <div role="alert" data-apipool-duplicate="1" data-apipool-form-error="1" className="ch-apipool-duplicate">
              <span>{t("apiPool.duplicateExists", { name: duplicateHint.existingName })}</span>
              <ActionButton data-apipool-action="view-existing" onClick={onViewExistingEntry}>
                {t("apiPool.viewExistingEntry")}
              </ActionButton>
            </div>
          )}
          {(() => {
            const editingEntry = form.editingId
              ? entries.find((e) => e.id === form.editingId) ?? null
              : null;
            const incompat = editingEntry
              ? computeIncompatibleBoundAgents(
                  editingEntry.boundAgents,
                  form.vendorId,
                  form.endpointId,
                  form.anthropicUrl,
                  form.openaiUrl,
                  presets,
                )
              : [];
            if (incompat.length === 0) return null;
            return (
              <p role="alert" data-apipool-incompatible-warning="1">
                {`以下 agent 的 API 条目不支持该端点：${incompat.join("、")}，请先在 Agent 页删除这些条目`}
              </p>
            );
          })()}
          <label>
            <span>{t("apiPool.name")}</span>
            <input
              type="text"
              data-apipool-field="name"
              placeholder={t("apiPool.namePlaceholder")}
              value={form.name}
              disabled={watching || busy}
              onChange={(event) => patchForm({ name: event.target.value })}
            />
          </label>
          <label>
            <span>{t("apiPool.vendor")}</span>
            <select
              data-apipool-field="vendorId"
              value={form.vendorId}
              disabled={watching || busy}
              onChange={(event) => onVendorChange(event.target.value)}
            >
              {!currentVendor && <option value={form.vendorId}>{form.vendorId}</option>}
              {presets.map((preset) => (
                <option key={preset.id} value={preset.id}>
                  {localizedVendorLabel(preset, locale)}
                </option>
              ))}
            </select>
          </label>
          <label>
            <span>{t("apiPool.endpoint")}</span>
            <select
              data-apipool-field="endpointId"
              value={form.endpointId}
              disabled={watching || busy}
              onChange={(event) => onEndpointChange(event.target.value)}
            >
              {currentVendor &&
                !currentVendor.variants.some((variant) => variant.id === form.endpointId) && (
                  <option value={form.endpointId}>{form.endpointId}</option>
                )}
              {visibleVariants.map((variant) => (
                <option key={variant.id} value={variant.id}>
                  {localizedVendorLabel(variant, locale, form.vendorId)}
                </option>
              ))}
            </select>
          </label>
          {currentVariant?.billingNote ? (
            <p data-apipool-billing-note="1">{currentVariant.billingNote}</p>
          ) : null}

          {isCustomForm ? (
            <>
              <label>
                <span>{t("apiPool.anthropicUrl")}</span>
                <input
                  type="text"
                  data-apipool-field="anthropicUrl"
                  placeholder={t("apiPool.customUrlPlaceholder")}
                  value={form.anthropicUrl}
                  disabled={watching || busy}
                  onChange={(event) => patchForm({ anthropicUrl: event.target.value })}
                />
              </label>
              <label>
                <span>{t("apiPool.openaiUrl")}</span>
                <input
                  type="text"
                  data-apipool-field="openaiUrl"
                  placeholder={t("apiPool.customUrlPlaceholder")}
                  value={form.openaiUrl}
                  disabled={watching || busy}
                  onChange={(event) => patchForm({ openaiUrl: event.target.value })}
                />
              </label>
              {(form.anthropicUrl.trim() !== "" || form.openaiUrl.trim() !== "") && (
                <div data-apipool-save-as-vendor="1" className="ch-apipool-save-as-vendor">
                  <label htmlFor="ch-apipool-save-as-vendor-name">
                    <span>{t("apiPool.saveAsVendorName")}</span>
                  </label>
                  <input
                    id="ch-apipool-save-as-vendor-name"
                    type="text"
                    data-apipool-field="vendorName"
                    data-save-as-vendor-name="1"
                    placeholder={t("apiPool.vendorNamePlaceholder")}
                    value={form.vendorName}
                    disabled={watching || busy || savingVendor}
                    onChange={(event) => patchForm({ vendorName: event.target.value })}
                    onKeyDown={(event) => {
                      if (event.nativeEvent.isComposing || (event as unknown as { isComposing?: boolean }).isComposing || event.keyCode === 229) return;
                      if (event.key === "Enter") {
                        event.preventDefault();
                        void onSaveAsVendor();
                      } else if (event.key === "Escape") {
                        event.preventDefault();
                        event.stopPropagation();
                        closeForm();
                      }
                    }}
                  />
                  <ActionButton
                    data-apipool-action="save-as-vendor"
                    data-save-as-vendor="1"
                    disabled={watching || busy || savingVendor}
                    onClick={() => void onSaveAsVendor()}
                  >
                    {t("apiPool.saveAsVendor")}
                  </ActionButton>
                </div>
              )}
            </>
          ) : (
            <div data-apipool-preset-preview="1">
              <p>{t("apiPool.presetPreview")}</p>
              {GROUP_KEYS.map((groupKey) => {
                const binding: VendorGroupBinding | undefined = currentVariant?.[groupKey];
                if (!binding) return null;
                // C676 / I-331：pi 自带供应商空地址显示「使用 pi 自带地址」而非空白，
                // 并提供可编辑的自定义 pi 地址输入（中转/代理）；填写后以自定义地址为准。
                const piBuiltInEmpty =
                  groupKey === "pi" &&
                  binding.piNativeBuiltin === true &&
                  (binding.baseUrl ?? "").trim() === "";
                return (
                  <label key={groupKey}>
                    <span>{groupKey}</span>
                    {piBuiltInEmpty ? (
                      <>
                        {form.piUrl.trim() === "" && (
                          <span data-apipool-pi-builtin="1">{t("apiPool.piBuiltInEndpoint")}</span>
                        )}
                        <input
                          type="text"
                          data-apipool-preset-url={groupKey}
                          data-apipool-field="piUrl"
                          placeholder={t("apiPool.piBuiltInEndpoint")}
                          value={form.piUrl}
                          disabled={watching || busy}
                          onChange={(event) => patchForm({ piUrl: event.target.value })}
                        />
                      </>
                    ) : (
                      <input
                        type="text"
                        readOnly
                        data-apipool-preset-url={groupKey}
                        value={binding.baseUrl ?? ""}
                      />
                    )}
                  </label>
                );
              })}
            </div>
          )}

          <label>
            <span>{t("apiPool.apiKey")}</span>
            <input
              type="password"
              data-apipool-field="apiKey"
              value={form.apiKey}
              disabled={watching || busy}
              onChange={(event) => patchForm({ apiKey: event.target.value })}
            />
            {form.editingId ? <span>{t("apiPool.apiKeyEditHint")}</span> : null}
          </label>

          <div data-apipool-actions="1">
            <ActionButton
              data-apipool-action="fetch-models"
              disabled={watching || busy || fetchingModels}
              onClick={() => void onFetchModels()}
            >
              {fetchingModels ? t("apiPool.fetchingModels") : t("apiPool.fetchModels")}
            </ActionButton>
          </div>
          {form.availableModels.length > 0 && (
            <div data-apipool-models="1">
              <div className="ch-apipool-models-header">
                <p>{t("apiPool.models")}</p>
                <div className="ch-apipool-models-actions">
                  <ActionButton data-apipool-action="select-all-models" disabled={watching || busy} onClick={() => setForm((prev) => (prev ? { ...prev, selectedModels: selectAllPoolModels(prev.availableModels) } : prev))}>{t("apiPool.selectAllModels")}</ActionButton>
                  <ActionButton data-apipool-action="deselect-all-models" disabled={watching || busy} onClick={() => setForm((prev) => (prev ? { ...prev, selectedModels: deselectAllPoolModels() } : prev))}>{t("apiPool.deselectAllModels")}</ActionButton>
                </div>
              </div>
              {form.availableModels.map((model) => {
                const isStale = form.staleModels.includes(model);
                return (
                  <label key={model}>
                    <input type="checkbox" data-apipool-model-option={model} checked={form.selectedModels.includes(model)} disabled={watching || busy} onChange={(event) => toggleModel(model, event.target.checked)} />
                    <span>{model}{isStale && <span className="ch-apipool-model-stale" data-apipool-model-stale={model}>{" "}（{t("apiPool.modelNotReturned")}）</span>}</span>
                  </label>
                );
              })}
            </div>
          )}

          <div data-apipool-actions="1">
            <ActionButton
              variant="primary"
              data-apipool-action="save"
              disabled={watching || busy}
              onClick={() => void onSave()}
            >
              {busy ? t("apiPool.saving") : t("apiPool.save")}
            </ActionButton>
            <ActionButton data-apipool-action="cancel" disabled={busy} onClick={closeForm}>
              {t("apiPool.cancel")}
            </ActionButton>
          </div>
        </CodingHubModal>
      )}

      {importPreview && (
        <CodingHubModal
          ariaLabel={t("apiPool.importPreviewTitle")}
          onClose={() => setImportPreview(null)}
          busy={importBusy}
          desktopMaxWidth="720px"
          dialogProps={{ "data-apipool-dialog": "import-preview", "data-ch-api-pool-page": "1" }}
        >
          <h4>{t("apiPool.importPreviewTitle")}</h4>
          {importPreview.length === 0 ? (
            <p>{t("apiPool.importEmpty")}</p>
          ) : (
            <>
              <p>{t("apiPool.importPreviewIntro")}</p>
              <ul>
                {importPreview.map((item, index) => (
                  <li key={index} data-apipool-import-entry={index}>
                    <span>{item.name || item.id || item.provider || ""}</span>{" "}
                    <span>{item.provider || item.vendorId || ""}</span>{" "}
                    <span>{item.baseUrl || ""}</span>
                    {typeof item.models?.length === "number" ? (
                      <span> {t("apiPool.modelsCount", { count: item.models.length })}</span>
                    ) : null}
                  </li>
                ))}
              </ul>
            </>
          )}
          <div data-apipool-actions="1">
            <ActionButton
              variant="primary"
              data-apipool-action="import-confirm"
              disabled={watching || importBusy}
              onClick={() => void onImportConfirm()}
            >
              {t("apiPool.importConfirm")}
            </ActionButton>
            <ActionButton
              data-apipool-action="import-cancel"
              disabled={importBusy}
              onClick={() => setImportPreview(null)}
            >
              {t("apiPool.cancel")}
            </ActionButton>
          </div>
        </CodingHubModal>
      )}
    </section>
  );
}
