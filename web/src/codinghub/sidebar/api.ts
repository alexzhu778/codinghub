import type {
  BrowseResponse,
  CodingHubWorkspace,
  DeleteSessionTarget,
  ExternalPluginSubmission,
  InitializerPluginCopyBlock,
  InitializerPluginExtension,
  InitializerPluginField,
  InitializerPluginInitialState,
  InitializerPluginPrerequisites,
  InitializerPluginSeatColumn,
  InitializerPluginStaticSeat,
  InstalledPluginItem,
  InstalledPluginPrerequisites,
  PanelDiscoveredSession,
  PanelProfile,
  PluginChatAction,
  PluginChatActionResult,
  PluginChatDeliveryLock,
  PluginChatFeedInfo,
  PluginChatFeedSnapshot,
  PluginChatImageAttachment,
  PluginChatMessage,
  PluginChatModelControl,
  PluginChatModelOption,
  PluginChatPendingAction,
  PluginChatPendingActionButton,
  PluginChatResourceKind,
  PluginChatResourcePreview,
  PluginChatSeat,
  PluginChatSeatCopyAction,
  ProjectDetailResponse,
  RotateCapabilityAgent,
  RotateCapabilityModel,
  RotateCapabilityProfile,
  SubcliConfig,
  SubcliRow,
  SwitchOptionsResponse,
  TrashedSessionEntry,
  VerifierMode,
  WorkspaceKind,
  WorkspacePreflightResponse,
  WorkspacesResponse,
} from "./types.ts";

export interface ApiCallResult<T> {
  ok: boolean;
  status: number;
  code: string | null;
  error: string | null;
  data: T | null;
}

async function parseJsonSafe(res: Response): Promise<unknown> {
  try {
    return await res.json();
  } catch {
    return null;
  }
}

export async function callJson<T>(
  url: string,
  init?: RequestInit,
  fetchImpl: typeof fetch = fetch,
  timeoutMs = 30_000,
): Promise<ApiCallResult<T>> {
  const controller = typeof AbortController !== "undefined" ? new AbortController() : null;
  let timedOut = false;
  let timer: ReturnType<typeof setTimeout> | null = null;
  const upstreamSignal = init?.signal;
  const onUpstreamAbort = () => controller?.abort();
  if (controller && upstreamSignal) {
    if (upstreamSignal.aborted) controller.abort();
    else upstreamSignal.addEventListener("abort", onUpstreamAbort, { once: true });
  }
  if (controller && Number.isFinite(timeoutMs) && timeoutMs > 0) {
    timer = setTimeout(() => {
      timedOut = true;
      controller.abort();
    }, timeoutMs);
  }
  try {
    const headers = new Headers(init?.headers);
    if (init?.body !== undefined && !headers.has("Content-Type")) {
      headers.set("Content-Type", "application/json");
    }
    const reqInit: RequestInit = controller
      ? { ...init, headers, signal: controller.signal }
      : { ...init, headers };
    const res = await fetchImpl(url, reqInit);
    const body = await parseJsonSafe(res);
    const rec = body && typeof body === "object" && !Array.isArray(body)
      ? (body as Record<string, unknown>)
      : null;
    const code = typeof rec?.code === "string" ? rec.code : null;
    const error = typeof rec?.error === "string"
      ? rec.error
      : !res.ok
        ? `HTTP ${res.status}`
        : null;
    return {
      ok: res.ok,
      status: res.status,
      code,
      error,
      data: body as T | null,
    };
  } catch (err) {
    if (timedOut) {
      return {
        ok: false,
        status: 408,
        code: "timeout",
        error: "请求超时，请稍后重试",
        data: null,
      };
    }
    return {
      ok: false,
      status: 0,
      code: "network_error",
      error: err instanceof Error ? err.message : String(err),
      data: null,
    };
  } finally {
    if (timer !== null) clearTimeout(timer);
    if (upstreamSignal) upstreamSignal.removeEventListener("abort", onUpstreamAbort);
  }
}

export function fetchWorkspaces(fetchImpl: typeof fetch = fetch) {
  return callJson<WorkspacesResponse>("/_portal/api/workspaces", undefined, fetchImpl);
}

export function preflightWorkspace(
  payload: { dir?: string; parent?: string; folderName?: string; kind: WorkspaceKind },
  fetchImpl: typeof fetch = fetch,
) {
  return callJson<WorkspacePreflightResponse>(
    "/_portal/api/workspaces/preflight",
    { method: "POST", body: JSON.stringify(payload) },
    fetchImpl,
  );
}

export function createWorkspace(
  payload: {
    dir?: string;
    parent?: string;
    folderName?: string;
    kind: WorkspaceKind;
    name?: string;
    confirmBak: boolean;
    reuseProject?: boolean;
    verifierMode?: VerifierMode;
    architect?: { enabled: boolean; name?: string };
    verifierName?: string;
  },
  fetchImpl: typeof fetch = fetch,
) {
  return callJson<{ ok?: boolean; workspace?: CodingHubWorkspace }>(
    "/_portal/api/workspaces",
    { method: "POST", body: JSON.stringify(payload) },
    fetchImpl,
  );
}

export function patchWorkspace(
  id: string,
  patch: { name?: string; pinned?: boolean; order?: number },
  fetchImpl: typeof fetch = fetch,
) {
  return callJson<{ ok?: boolean; workspace?: CodingHubWorkspace }>(
    `/_portal/api/workspaces/${encodeURIComponent(id)}`,
    { method: "PATCH", body: JSON.stringify(patch) },
    fetchImpl,
  );
}

export function switchWorkspaceKind(
  id: string,
  payload: { kind: WorkspaceKind; confirmBak?: boolean; force?: boolean; reuseProject?: boolean },
  fetchImpl: typeof fetch = fetch,
) {
  return callJson<{ ok?: boolean; workspace?: CodingHubWorkspace; bakDir?: string }>(
    `/_portal/api/workspaces/${encodeURIComponent(id)}/kind`,
    { method: "POST", body: JSON.stringify(payload) },
    fetchImpl,
  );
}

export function deleteWorkspace(id: string, fetchImpl: typeof fetch = fetch) {
  return callJson<{ ok?: boolean }>(
    `/_portal/api/workspaces/${encodeURIComponent(id)}`,
    { method: "DELETE" },
    fetchImpl,
  );
}

export function reviveSeat(
  workspaceId: string,
  name: string,
  fetchImpl: typeof fetch = fetch,
) {
  return callJson<{ ok?: boolean }>(
    "/_portal/api/seat/revive",
    { method: "POST", body: JSON.stringify({ workspaceId, name }) },
    fetchImpl,
  );
}

export function cancelRotate(
  workspaceId: string,
  name: string,
  fetchImpl: typeof fetch = fetch,
) {
  return callJson<{ ok?: boolean }>(
    "/_portal/api/rotate/cancel",
    { method: "POST", body: JSON.stringify({ workspaceId, name }) },
    fetchImpl,
  );
}

export function browseDirectory(path = "~", fetchImpl: typeof fetch = fetch) {
  return callJson<BrowseResponse>(
    `/_init/api/browse?path=${encodeURIComponent(path)}`,
    undefined,
    fetchImpl,
  );
}

export function fetchProjectDetail(dir: string, fetchImpl: typeof fetch = fetch) {
  return callJson<ProjectDetailResponse>(
    `/_init/api/project?dir=${encodeURIComponent(dir)}`,
    undefined,
    fetchImpl,
  );
}

export function saveProjectTeam(
  payload: {
    dir: string;
    mode?: string;
    fullAccess?: boolean;
    verifierMode?: VerifierMode;
    ifMatch?: string | null;
    members: Array<{ name: string; role: string; position: string; hcTerm: string; runtime?: string; status?: string }>;
    subcliConfig?: SubcliConfig;
    subclis?: SubcliRow[];
    externalPlugins?: ExternalPluginSubmission[];
  },
  fetchImpl: typeof fetch = fetch,
) {
  return callJson<{
    ok?: boolean;
    rosterHash?: string;
    subcliWarnings?: string[];
    error?: string;
    externalHookError?: { pluginName?: string | null; stderr?: string } | null;
  }>(
    "/_init/api/save",
    { method: "POST", body: JSON.stringify(payload) },
    fetchImpl,
    15_000,
  ).then((res) => {
    if (res.ok) return res;
    const data = res.data;
    let error = res.error;
    const bodyError = typeof data?.error === "string" && data.error.trim() ? data.error.trim() : "";
    if (bodyError) {
      error = bodyError;
    } else if (data?.externalHookError) {
      const plugin = data.externalHookError.pluginName?.trim() ?? "";
      const stderr = data.externalHookError.stderr?.trim() ?? "";
      const parts = [plugin, stderr].filter(Boolean);
      if (parts.length > 0) error = parts.join(": ");
    }
    if (res.status === 502 && error && !/502/.test(error) && !bodyError && !data?.externalHookError) {
      error = `${error} (HTTP 502)`;
    }
    return { ...res, error };
  });
}

function asRecord(value: unknown): Record<string, unknown> | null {
  return value && typeof value === "object" && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : null;
}

function normalizePluginField(raw: unknown): InitializerPluginField | null {
  const rec = asRecord(raw);
  if (!rec) return null;
  const key = typeof rec.key === "string" ? rec.key.trim() : "";
  if (!key) return null;
  const label = typeof rec.label === "string" && rec.label.trim()
    ? rec.label
    : (typeof rec.title === "string" && rec.title.trim() ? rec.title : key);
  const type = typeof rec.type === "string" && rec.type.trim() ? rec.type.trim() : "text";
  const out: InitializerPluginField = { key, label, type };
  if (typeof rec.placeholder === "string") out.placeholder = rec.placeholder;
  if (typeof rec.default === "string" || typeof rec.default === "number" || typeof rec.default === "boolean") {
    out.default = rec.default;
  }
  if (rec.required === true) out.required = true;
  if (Array.isArray(rec.options)) out.options = rec.options as NonNullable<InitializerPluginField["options"]>;
  return out;
}

function normalizePluginSeatColumn(raw: unknown): InitializerPluginSeatColumn | null {
  const rec = asRecord(raw);
  if (!rec) return null;
  const key = typeof rec.key === "string" ? rec.key.trim() : "";
  if (!key) return null;
  const title = typeof rec.title === "string" && rec.title.trim()
    ? rec.title
    : (typeof rec.label === "string" && rec.label.trim() ? rec.label : key);
  const type = typeof rec.type === "string" && rec.type.trim() ? rec.type.trim() : "string";
  const out: InitializerPluginSeatColumn = { key, title, type };
  if (Array.isArray(rec.enum)) {
    const en = rec.enum.filter((v): v is string => typeof v === "string");
    if (en.length > 0) out.enum = en;
  }
  if (typeof rec.default === "string" || typeof rec.default === "number" || typeof rec.default === "boolean") {
    out.default = rec.default;
  }
  if (rec.required === true) out.required = true;
  if (typeof rec.placeholder === "string") out.placeholder = rec.placeholder;
  if (rec.readOnly === true) out.readOnly = true;
  if (rec.deprecated === true) out.deprecated = true;
  const disabledWhen = asRecord(rec.disabledWhen);
  if (disabledWhen) {
    const cleaned: Record<string, string[]> = {};
    for (const [rawKey, rawVals] of Object.entries(disabledWhen)) {
      const key = rawKey.trim();
      if (!/^[A-Za-z0-9_.-]{1,64}$/.test(key)) continue;
      if (!Array.isArray(rawVals)) continue;
      const vals = rawVals.filter((v): v is string => typeof v === "string");
      if (vals.length > 0) cleaned[key] = vals;
    }
    if (Object.keys(cleaned).length > 0) out.disabledWhen = cleaned;
  }
  return out;
}

function normalizePluginStaticSeat(raw: unknown): InitializerPluginStaticSeat | null {
  if (typeof raw === "string") {
    const id = raw.trim();
    return id ? { id, label: id } : null;
  }
  const rec = asRecord(raw);
  if (!rec) return null;
  const out: InitializerPluginStaticSeat = {};
  for (const key of ["id", "name", "key", "label", "title", "description", "position", "engine"] as const) {
    if (typeof rec[key] === "string") out[key] = rec[key] as string;
  }
  if (!out.id && out.name) out.id = out.name;
  if (!out.id && out.key) out.id = out.key;
  if (rec.defaultEnabled === true) out.defaultEnabled = true;
  return out;
}

function normalizePluginCopyBlocks(raw: unknown): InitializerPluginCopyBlock[] {
  if (!Array.isArray(raw)) return [];
  const out: InitializerPluginCopyBlock[] = [];
  for (let idx = 0; idx < raw.length && out.length < 20; idx += 1) {
    const rec = asRecord(raw[idx]);
    if (!rec) continue;
    const title = typeof rec.title === "string" ? rec.title.trim() : "";
    const content = typeof rec.content === "string" ? rec.content : "";
    if (!title || !content.trim()) continue;
    const block: InitializerPluginCopyBlock = {
      id: typeof rec.id === "string" && rec.id.trim()
        ? rec.id.trim().slice(0, 80)
        : `block-${idx}`,
      title: title.slice(0, 120),
      content: content.slice(0, 16384),
    };
    if (typeof rec.group === "string" && rec.group.trim()) block.group = rec.group.trim().slice(0, 120);
    if (typeof rec.subtitle === "string" && rec.subtitle.trim()) block.subtitle = rec.subtitle.trim().slice(0, 240);
    if (typeof rec.badge === "string" && rec.badge.trim()) block.badge = rec.badge.trim().slice(0, 48);
    out.push(block);
  }
  return out;
}

function normalizePluginPrerequisites(raw: unknown): InitializerPluginPrerequisites {
  const rec = asRecord(raw);
  if (!rec) return { ready: true, missing: [] };
  const ready = rec.ready === false ? false : true;
  const missing: string[] = [];
  if (Array.isArray(rec.missing)) {
    for (const item of rec.missing) {
      if (missing.length >= 12) break;
      if (typeof item !== "string") continue;
      const trimmed = item.trim();
      if (!trimmed) continue;
      missing.push(trimmed.slice(0, 240));
    }
  }
  const out: InitializerPluginPrerequisites = { ready, missing };
  if (typeof rec.guide === "string") {
    const guide = rec.guide.trim().slice(0, 1024);
    if (guide) out.guide = guide;
  }
  return out;
}

function normalizePluginInitialState(raw: unknown): InitializerPluginInitialState | undefined {
  const rec = asRecord(raw);
  if (!rec) return undefined;
  const state: InitializerPluginInitialState = {
    enabled: rec.enabled === true,
    config: asRecord(rec.config) ?? {},
    seats: Array.isArray(rec.seats) ? rec.seats : [],
    prerequisites: normalizePluginPrerequisites(rec.prerequisites),
  };
  const copyBlocks = normalizePluginCopyBlocks(rec.copyBlocks);
  if (copyBlocks.length > 0) state.copyBlocks = copyBlocks;
  return state;
}

function normalizePluginExtension(raw: unknown): InitializerPluginExtension | null {
  const rec = asRecord(raw);
  if (!rec) return null;
  const pluginName = typeof rec.pluginName === "string"
    ? rec.pluginName.trim()
    : (typeof rec.name === "string" ? rec.name.trim() : "");
  if (!pluginName) return null;
  const title = typeof rec.title === "string" && rec.title.trim() ? rec.title.trim() : pluginName;
  const out: InitializerPluginExtension = {
    pluginName,
    title,
    fields: Array.isArray(rec.fields)
      ? rec.fields.map(normalizePluginField).filter((f): f is InitializerPluginField => f !== null)
      : [],
    seats: Array.isArray(rec.seats)
      ? rec.seats.map(normalizePluginStaticSeat).filter((s): s is InitializerPluginStaticSeat => s !== null)
      : [],
    seatColumns: Array.isArray(rec.seatColumns)
      ? rec.seatColumns.map(normalizePluginSeatColumn).filter((c): c is InitializerPluginSeatColumn => c !== null)
      : [],
  };
  if (typeof rec.description === "string" && rec.description.trim()) out.description = rec.description;
  const initialState = normalizePluginInitialState(rec.initialState);
  if (initialState) out.initialState = initialState;
  return out;
}

/**
 * 读取初始化器已启用插件声明的通用扩展口（GET /_init/api/plugins）。
 * 端点不可用 / 404 / 返回体异常时优雅降级为空数组，绝不阻断弹窗打开。
 */
export async function fetchInitializerPlugins(
  dir?: string,
  fetchImpl: typeof fetch = fetch,
): Promise<InitializerPluginExtension[]> {
  const qs = dir && dir.trim() ? `?dir=${encodeURIComponent(dir)}` : "";
  try {
    const res = await fetchImpl(`/_init/api/plugins${qs}`);
    if (!res || !res.ok) return [];
    const body = await parseJsonSafe(res);
    const list = Array.isArray(body)
      ? body
      : asRecord(body) && Array.isArray(asRecord(body)!.plugins)
        ? (asRecord(body)!.plugins as unknown[])
        : [];
    return list
      .map(normalizePluginExtension)
      .filter((p): p is InitializerPluginExtension => p !== null);
  } catch {
    return [];
  }
}

const COPY_ACTION_ID_RE = /^[A-Za-z0-9._-]{1,64}$/;

function normalizePluginChatSeatCopyActions(raw: unknown): PluginChatSeatCopyAction[] {
  if (!Array.isArray(raw)) return [];
  const out: PluginChatSeatCopyAction[] = [];
  const seen = new Set<string>();
  for (const item of raw) {
    if (out.length >= 5) break;
    const rec = asRecord(item);
    if (!rec) continue;
    const id = typeof rec.id === "string" ? rec.id.trim() : "";
    if (!id || !COPY_ACTION_ID_RE.test(id) || seen.has(id)) continue;
    const label = typeof rec.label === "string"
      ? rec.label.replace(/[\u0000-\u001f\u007f]+/g, "").trim().slice(0, 60)
      : "";
    if (!label) continue;
    const text = typeof rec.text === "string" ? rec.text.slice(0, 8000) : "";
    if (!text.trim()) continue;
    if (rec.mode !== undefined && rec.mode !== "copy" && rec.mode !== "send") continue;
    seen.add(id);
    const entry: PluginChatSeatCopyAction = { id, label, text };
    if (rec.mode === "send") entry.mode = "send";
    out.push(entry);
  }
  return out;
}

function normalizePluginChatModelControl(raw: unknown): PluginChatModelControl | null {
  const rec = asRecord(raw);
  if (!rec) return null;
  const cleanText = (value: unknown, maxLen: number): string => (typeof value === "string"
    ? value.replace(/[\u0000-\u001f\u007f]+/g, "").trim().slice(0, maxLen)
    : "");
  const models: PluginChatModelOption[] = [];
  if (Array.isArray(rec.models)) {
    const seen = new Set<string>();
    for (const item of rec.models) {
      if (models.length >= 100) break;
      const mRec = asRecord(item);
      if (!mRec) continue;
      const id = cleanText(mRec.id, 240);
      if (!id || seen.has(id)) continue;
      seen.add(id);
      const label = cleanText(mRec.label, 240);
      models.push({ id, label: label || id, locked: mRec.locked === true });
    }
  }
  const currentText = cleanText(rec.currentModel, 240);
  const menuText = cleanText(rec.menuCapturedAt, 64);
  return {
    currentModel: currentText || null,
    models,
    menuCapturedAt: menuText || null,
    canSwitchModel: rec.canSwitchModel === true,
    canRefreshModels: rec.canRefreshModels === true,
  };
}

function normalizePluginChatSeat(raw: unknown, index: number): PluginChatSeat | null {
  const rec = asRecord(raw);
  if (!rec) return null;
  const id = typeof rec.id === "string" && rec.id.trim() ? rec.id.trim() : "";
  if (!id) return null;
  const label = typeof rec.label === "string" && rec.label.trim()
    ? rec.label.trim()
    : (id || `Seat ${index + 1}`);
  const status =
    rec.status === "online" ||
    rec.status === "running" ||
    rec.status === "idle" ||
    rec.status === "offline"
      ? rec.status
      : "offline";
  const rawCaps = asRecord(rec.capabilities);
  const seat: PluginChatSeat = {
    id,
    label,
    status,
    capabilities: {
      canSend: rawCaps?.canSend === true,
      canLoadOlder: rawCaps?.canLoadOlder === true,
    },
  };
  if (typeof rec.position === "string" && rec.position.trim()) seat.position = rec.position.trim();
  else if (typeof rec.role === "string" && rec.role.trim()) seat.position = rec.role.trim();
  if (typeof rec.engine === "string" && rec.engine.trim()) seat.engine = rec.engine.trim();
  if (typeof rec.iconSvg === "string" && rec.iconSvg.trim()) seat.iconSvg = rec.iconSvg.trim();
  if (typeof rec.updatedAt === "string" && rec.updatedAt.trim()) seat.updatedAt = rec.updatedAt.trim();
  if (typeof rec.messageCount === "number" && Number.isInteger(rec.messageCount) && rec.messageCount >= 0) {
    seat.messageCount = rec.messageCount;
  }
  seat.needsAttention = rec.needsAttention === true;
  seat.needsDecision = rec.needsDecision === true;
  seat.decisionQuestion =
    seat.needsDecision && typeof rec.decisionQuestion === "string" && rec.decisionQuestion.trim()
      ? rec.decisionQuestion.replace(/[\u0000-\u001f\u007f]+/g, " ").replace(/\s+/g, " ").trim().slice(0, 160) || null
      : null;
  if (seat.needsDecision && typeof rec.decisionCount === "number" && Number.isInteger(rec.decisionCount) && rec.decisionCount > 0) {
    (seat as PluginChatSeat & { decisionCount?: number }).decisionCount = Math.min(rec.decisionCount, 99);
  }
  if (typeof rec.pendingActionsCount === "number" && Number.isInteger(rec.pendingActionsCount) && rec.pendingActionsCount >= 0) {
    seat.pendingActionsCount = rec.pendingActionsCount;
  } else {
    seat.pendingActionsCount = 0;
  }
  seat.accountBound = rec.accountBound === true;
  if (rec.authWarning === "login_required" || rec.authWarning === "account_mismatch") {
    seat.authWarning = rec.authWarning;
  } else if (rec.authWarning === null) {
    seat.authWarning = null;
  }
  if (typeof rec.engineLabel === "string" && rec.engineLabel.trim()) {
    seat.engineLabel = rec.engineLabel.trim();
  }
  if (typeof rec.profileId === "number" && Number.isInteger(rec.profileId) && rec.profileId >= 0) {
    seat.profileId = rec.profileId;
  } else if (rec.profileId === null) {
    seat.profileId = null;
  }
  if (typeof rec.account === "string" && rec.account.trim()) {
    seat.account = rec.account.trim();
  } else if (rec.account === null) {
    seat.account = null;
  }
  if (typeof rec.tabOpen === "boolean") {
    seat.tabOpen = rec.tabOpen;
  }
  if (Array.isArray(rec.liveRoutes)) {
    const routes: Array<{ profileId: number; account: string | null }> = [];
    const seen = new Set<number>();
    for (const rawRoute of rec.liveRoutes) {
      if (routes.length >= 16) break;
      const rRec = asRecord(rawRoute);
      if (!rRec || typeof rRec.profileId !== "number" || !Number.isInteger(rRec.profileId) || rRec.profileId < 0) continue;
      if (seen.has(rRec.profileId)) continue;
      seen.add(rRec.profileId);
      const acc = typeof rRec.account === "string" && rRec.account.trim() ? rRec.account.trim() : null;
      routes.push({ profileId: rRec.profileId, account: acc });
    }
    routes.sort((a, b) => a.profileId - b.profileId);
    seat.liveRoutes = routes;
  }
  const copyActions = normalizePluginChatSeatCopyActions(rec.copyActions);
  if (copyActions.length > 0) seat.copyActions = copyActions;
  const deliveryLock = normalizePluginChatDeliveryLock(rec.deliveryLock);
  if (deliveryLock) seat.deliveryLock = deliveryLock;
  const modelControl = normalizePluginChatModelControl(rec.modelControl);
  if (modelControl) seat.modelControl = modelControl;
  return seat;
}

function normalizePluginChatDeliveryLock(raw: unknown): PluginChatDeliveryLock | null {
  const rec = asRecord(raw);
  if (!rec) return null;
  if (rec.phase !== "delivering_countdown" && rec.phase !== "delivering_locked") return null;
  const rawSec = typeof rec.countdownSec === "number" && Number.isFinite(rec.countdownSec) && rec.countdownSec >= 0
    ? Math.min(3600, Math.floor(rec.countdownSec))
    : 0;
  const out: PluginChatDeliveryLock = { phase: rec.phase, countdownSec: rawSec };
  if (typeof rec.unlockAt === "string" && rec.unlockAt.trim()) out.unlockAt = rec.unlockAt.trim();
  else if (rec.unlockAt === null) out.unlockAt = null;
  if (typeof rec.reason === "string" && rec.reason.trim()) out.reason = rec.reason.trim();
  if (typeof rec.queueLength === "number" && Number.isInteger(rec.queueLength) && rec.queueLength >= 0) {
    out.queueLength = rec.queueLength;
  }
  return out;
}

function normalizePluginChatFeed(raw: unknown, fallbackName?: string): PluginChatFeedInfo | null {
  const rec = asRecord(raw);
  if (!rec) return null;
  const name = typeof rec.name === "string" && rec.name.trim()
    ? rec.name.trim()
    : (fallbackName ?? "");
  if (!name) return null;
  const title = typeof rec.title === "string" && rec.title.trim() ? rec.title.trim() : name;
  const seats: PluginChatSeat[] = [];
  if (Array.isArray(rec.seats)) {
    rec.seats.forEach((item, index) => {
      const seat = normalizePluginChatSeat(item, index);
      if (seat) seats.push(seat);
    });
  }
  const out: PluginChatFeedInfo = {
    name,
    title,
    ready: rec.ready === true,
    connected: rec.connected === true,
    hint: typeof rec.hint === "string" ? rec.hint : "",
    seats,
  };
  if (typeof rec.bridgeRunning === "boolean") out.bridgeRunning = rec.bridgeRunning;
  if (typeof rec.extensionConnected === "boolean") out.extensionConnected = rec.extensionConnected;
  return out;
}

export function normalizePluginChatMessage(raw: unknown, index: number): PluginChatMessage | null {
  const rec = asRecord(raw);
  if (!rec) return null;
  if (rec.role !== "user" && rec.role !== "assistant") return null;
  if (typeof rec.text !== "string") return null;
  const id = typeof rec.id === "string" && rec.id.trim() ? rec.id.trim() : `msg-${index}`;
  const ts = typeof rec.ts === "string" && rec.ts.trim() ? rec.ts.trim() : null;
  const out: PluginChatMessage = { id, role: rec.role, ts, text: rec.text };
  if (typeof rec.end_ts === "string" && rec.end_ts.trim()) out.end_ts = rec.end_ts.trim(); else if (rec.end_ts === null) out.end_ts = null;
  if (rec.ts_approx === true) out.ts_approx = true;
  if (typeof rec.seq === "number" && Number.isSafeInteger(rec.seq) && rec.seq >= 0) out.seq = rec.seq;
  return out;
}

function normalizePluginChatPendingActions(raw: unknown): PluginChatPendingAction[] {
  if (!Array.isArray(raw)) return [];
  const out: PluginChatPendingAction[] = [];
  for (const item of raw) {
    if (out.length >= 10) break;
    const rec = asRecord(item);
    if (!rec) continue;
    const id = typeof rec.id === "string" ? rec.id.trim() : "";
    const title = typeof rec.title === "string" ? rec.title.trim() : "";
    if (!id || !title || !Array.isArray(rec.buttons)) continue;
    const buttons: PluginChatPendingActionButton[] = [];
    for (const rawBtn of rec.buttons) {
      if (buttons.length >= 6) break;
      const btnRec = asRecord(rawBtn);
      if (!btnRec) continue;
      const btnId = typeof btnRec.id === "string" ? btnRec.id.trim() : "";
      const label = typeof btnRec.label === "string" ? btnRec.label.trim() : "";
      if (!btnId || !label) continue;
      const btn: PluginChatPendingActionButton = { id: btnId, label };
      if (btnRec.variant === "primary" || btnRec.variant === "danger" || btnRec.variant === "secondary") {
        btn.variant = btnRec.variant;
      }
      buttons.push(btn);
    }
    if (buttons.length === 0) continue;
    const card: PluginChatPendingAction = { id, title, buttons };
    if (typeof rec.summary === "string" && rec.summary.trim()) {
      card.summary = rec.summary.trim();
    }
    out.push(card);
  }
  return out;
}

function normalizePluginChatSnapshot(raw: unknown, fallbackSeatId: string): PluginChatFeedSnapshot {
  const rec = asRecord(raw);
  const seatId = typeof rec?.seatId === "string" && rec.seatId.trim()
    ? rec.seatId.trim()
    : fallbackSeatId;
  const messages: PluginChatMessage[] = [];
  if (Array.isArray(rec?.messages)) {
    rec.messages.forEach((item, index) => {
      const msg = normalizePluginChatMessage(item, index);
      if (msg) messages.push(msg);
    });
  }
  const pendingActions = normalizePluginChatPendingActions(rec?.pendingActions);
  const out: PluginChatFeedSnapshot = {
    seatId,
    connected: rec?.connected === true,
    hasMore: rec?.hasMore === true,
    loadingOlder: rec?.loadingOlder === true,
    updatedAt: typeof rec?.updatedAt === "string" && rec.updatedAt.trim() ? rec.updatedAt.trim() : null,
    messages,
    pendingActions,
  };
  if (typeof rec?.unchanged === "boolean") out.unchanged = rec.unchanged;
  if (typeof rec?.rev === "number" && Number.isSafeInteger(rec.rev) && rec.rev >= 0) out.rev = rec.rev;
  if (typeof rec?.totalCount === "number" && Number.isSafeInteger(rec.totalCount) && rec.totalCount >= 0) {
    out.totalCount = rec.totalCount;
  }
  if (rec?.nextBefore === null) {
    out.nextBefore = null;
  } else if (typeof rec?.nextBefore === "number" && Number.isSafeInteger(rec.nextBefore) && rec.nextBefore >= 0) {
    out.nextBefore = rec.nextBefore;
  } else if (typeof rec?.nextBefore === "string" && rec.nextBefore.trim()) {
    const nextBefore = rec.nextBefore.trim();
    if (nextBefore.length <= 80 && !/[\u0000-\u001f\u007f]/.test(nextBefore)) out.nextBefore = nextBefore;
  }
  if (typeof rec?.bridgeRunning === "boolean") out.bridgeRunning = rec.bridgeRunning;
  if (typeof rec?.extensionConnected === "boolean") out.extensionConnected = rec.extensionConnected;
  const deliveryLock = normalizePluginChatDeliveryLock(rec?.deliveryLock);
  if (deliveryLock) out.deliveryLock = deliveryLock;
  const modelControl = normalizePluginChatModelControl(rec?.modelControl);
  if (modelControl) out.modelControl = modelControl;
  return out;
}

/**
 * 读取通用外部对话流插件列表（GET /_portal/api/plugins/chat-feeds）。
 * 端点不可用 / 404 / 返回体异常时优雅降级为空数组，绝不阻塞侧栏。
 */
export async function fetchPluginChatFeeds(
  dir?: string,
  fetchImpl: typeof fetch = fetch,
): Promise<PluginChatFeedInfo[]> {
  const qs = dir && dir.trim() ? `?dir=${encodeURIComponent(dir)}` : "";
  try {
    const res = await fetchImpl(`/_portal/api/plugins/chat-feeds${qs}`);
    if (!res || !res.ok) return [];
    const body = await parseJsonSafe(res);
    const rec = asRecord(body);
    const list = Array.isArray(body)
      ? body
      : rec && Array.isArray(rec.feeds)
        ? (rec.feeds as unknown[])
        : [];
    return list
      .map((item) => normalizePluginChatFeed(item))
      .filter((feed): feed is PluginChatFeedInfo => feed !== null);
  } catch {
    return [];
  }
}

export interface PluginChatMessagesRequestOptions {
  dir?: string;
  limit?: number;
  before?: number | string | null;
  sinceRev?: number | string | null;
}

/**
 * 读取指定外部席位的消息快照（GET /_portal/api/plugins/chat-feeds/:name/messages?seatId=...）。
 * 可选分页/增量参数 limit / before / sinceRev 仅在调用方传入时拼入查询串；不传时保持全量兼容。
 */
export async function fetchPluginChatMessages(
  pluginName: string,
  seatId: string,
  dirOrOptions?: string | PluginChatMessagesRequestOptions,
  fetchImpl: typeof fetch = fetch,
  extraOptions?: PluginChatMessagesRequestOptions,
): Promise<PluginChatFeedSnapshot> {
  let dir: string | undefined;
  let options: PluginChatMessagesRequestOptions | undefined;
  if (typeof dirOrOptions === "string") {
    dir = dirOrOptions;
    options = extraOptions;
  } else if (dirOrOptions && typeof dirOrOptions === "object") {
    options = { ...dirOrOptions, ...(extraOptions ?? {}) };
    dir = options.dir;
  } else {
    options = extraOptions;
  }
  const params = new URLSearchParams({ seatId });
  if (dir && dir.trim()) params.set("dir", dir);
  if (options?.limit !== undefined && options.limit !== null && String(options.limit).trim() !== "") {
    params.set("limit", String(options.limit).trim());
  }
  if (options?.before !== undefined && options.before !== null && String(options.before).trim() !== "") {
    params.set("before", String(options.before).trim());
  }
  if (options?.sinceRev !== undefined && options.sinceRev !== null && String(options.sinceRev).trim() !== "") {
    params.set("sinceRev", String(options.sinceRev).trim());
  }
  const res = await callJson<unknown>(
    `/_portal/api/plugins/chat-feeds/${encodeURIComponent(pluginName)}/messages?${params.toString()}`,
    undefined,
    fetchImpl,
  );
  if (!res.ok) {
    const err = new Error(res.error || `HTTP ${res.status}`) as Error & { status?: number; code?: string | null };
    err.status = res.status;
    err.code = res.code;
    throw err;
  }
  const rec = asRecord(res.data);
  const raw = rec && rec.feed !== undefined ? rec.feed : res.data;
  return normalizePluginChatSnapshot(raw, seatId);
}

/**
 * 触发通用外部对话流插件动作（POST /_portal/api/plugins/chat-feeds/:name/action）。
 * 失败时抛出带服务端错误信息的异常。
 */
function normalizePluginChatResource(raw: unknown, fallbackUrl: string): PluginChatResourcePreview {
  const rec = asRecord(raw);
  const supported = rec?.supported === true;
  const rawKind = typeof rec?.kind === "string" ? rec.kind.trim().toLowerCase() : "";
  const kind: PluginChatResourceKind = supported
    ? (rawKind === "markdown" || rawKind === "code" || rawKind === "text" ? rawKind : "text")
    : "unsupported";
  let fallbackTitle = fallbackUrl;
  try {
    fallbackTitle = new URL(fallbackUrl).hostname || fallbackUrl;
  } catch {
    fallbackTitle = fallbackUrl;
  }
  const title = typeof rec?.title === "string" && rec.title.trim() ? rec.title.trim() : fallbackTitle;
  const mimeType = typeof rec?.mimeType === "string" ? rec.mimeType.trim() : "";
  const content = supported && typeof rec?.content === "string" ? rec.content : "";
  const truncated = supported && rec?.truncated === true;
  const url = typeof rec?.url === "string" && /^https?:\/\//i.test(rec.url.trim())
    ? rec.url.trim()
    : fallbackUrl;
  const out: PluginChatResourcePreview = {
    supported,
    title,
    mimeType,
    kind,
    content,
    truncated,
    url,
  };
  if (typeof rec?.reason === "string" && rec.reason.trim()) {
    out.reason = rec.reason.trim();
  }
  return out;
}

/**
 * 读取外部对话流中的链接资源预览（GET /_portal/api/plugins/chat-feeds/:name/resource?url=...）。
 */
export async function fetchPluginChatResource(
  pluginName: string,
  url: string,
  dir?: string,
  fetchImpl: typeof fetch = fetch,
): Promise<PluginChatResourcePreview> {
  const params = new URLSearchParams({ url });
  if (dir && dir.trim()) params.set("dir", dir);
  const res = await callJson<unknown>(
    `/_portal/api/plugins/chat-feeds/${encodeURIComponent(pluginName)}/resource?${params.toString()}`,
    undefined,
    fetchImpl,
  );
  if (!res.ok) {
    const err = new Error(res.error || `HTTP ${res.status}`) as Error & { status?: number; code?: string | null };
    err.status = res.status;
    err.code = res.code;
    throw err;
  }
  const rec = asRecord(res.data);
  const raw = rec && rec.resource !== undefined ? rec.resource : res.data;
  return normalizePluginChatResource(raw, url);
}

function collectActionErrorTexts(input: unknown, out: string[], depth: number): void {
  if (depth > 3 || input === null || input === undefined) return;
  if (typeof input === "string") {
    const text = input.trim();
    if (text) out.push(text);
    return;
  }
  if (typeof input !== "object") return;
  const rec = input as Record<string, unknown>;
  for (const key of ["message", "error", "code"] as const) {
    const value = rec[key];
    if (typeof value === "string" && value.trim()) out.push(value.trim());
  }
  if (input instanceof Error && input.message.trim()) out.push(input.message.trim());
  if (rec.result !== undefined && rec.result !== input) collectActionErrorTexts(rec.result, out, depth + 1);
}

export function pluginChatActionErrorDetail(input: unknown): string {
  const texts: string[] = [];
  collectActionErrorTexts(input, texts, 0);
  return texts[0] ?? "";
}

export function isSeatNotConnectedSignal(input: unknown): boolean {
  const texts: string[] = [];
  collectActionErrorTexts(input, texts, 0);
  const joinedUpper = texts.join(" ").toUpperCase();
  if (joinedUpper.includes("SEAT_NOT_CONNECTED")) return true;
  return texts.some((text) => text.includes("未报到") || text.includes("尚未报到"));
}

export async function triggerPluginChatAction(
  pluginName: string,
  body: {
    action: PluginChatAction;
    seatId?: string;
    profileId?: number;
    text?: string;
    attachments?: PluginChatImageAttachment[];
    actionId?: string;
    buttonId?: string;
    dir?: string;
  },
  fetchImpl: typeof fetch = fetch,
): Promise<PluginChatActionResult> {
  const res = await callJson<unknown>(
    `/_portal/api/plugins/chat-feeds/${encodeURIComponent(pluginName)}/action`,
    { method: "POST", body: JSON.stringify(body) },
    fetchImpl,
  );
  if (!res.ok) {
    const err = new Error(res.error || `HTTP ${res.status}`) as Error & { status?: number; code?: string | null };
    err.status = res.status;
    err.code = res.code;
    throw err;
  }
  const rec = asRecord(res.data);
  const raw = asRecord(rec?.result) ?? rec ?? {};
  const result: PluginChatActionResult = {
    ok: raw.ok !== false,
    action: body.action,
  };
  const resolvedSeatId = typeof raw.seatId === "string" && raw.seatId.trim()
    ? raw.seatId.trim()
    : body.seatId;
  if (resolvedSeatId) result.seatId = resolvedSeatId;
  if (typeof raw.sent === "boolean") result.sent = raw.sent;
  if (typeof raw.triggered === "boolean") result.triggered = raw.triggered;
  if (typeof raw.running === "boolean") result.running = raw.running;
  if (typeof raw.connected === "boolean") result.connected = raw.connected;
  if (typeof raw.bridgeRunning === "boolean") result.bridgeRunning = raw.bridgeRunning;
  if (typeof raw.extensionConnected === "boolean") result.extensionConnected = raw.extensionConnected;
  if (typeof raw.profileId === "number" && Number.isInteger(raw.profileId) && raw.profileId >= 0) {
    result.profileId = raw.profileId;
  }
  if (typeof raw.loadedMore === "boolean") result.loadedMore = raw.loadedMore;
  if (typeof raw.totalCount === "number" && Number.isInteger(raw.totalCount) && raw.totalCount >= 0) {
    result.totalCount = raw.totalCount;
  }
  if (typeof raw.message === "string" && raw.message.trim()) result.message = raw.message.trim();
  const rawCode = typeof raw.code === "string" && raw.code.trim()
    ? raw.code.trim().slice(0, 128)
    : (typeof rec?.code === "string" && rec.code.trim() ? rec.code.trim().slice(0, 128) : "");
  if (rawCode) result.code = rawCode;
  const rawError = typeof raw.error === "string" && raw.error.trim()
    ? raw.error.trim().slice(0, 512)
    : (typeof rec?.error === "string" && rec.error.trim() ? rec.error.trim().slice(0, 512) : "");
  if (rawError) result.error = rawError;
  if (!result.message && (rawError || rawCode)) result.message = rawError || rawCode;
  if (asRecord(raw.feed)) {
    result.feed = normalizePluginChatSnapshot(raw.feed, resolvedSeatId ?? "");
  }
  return result;
}

function normalizeInstalledPluginPrerequisites(raw: unknown): InstalledPluginPrerequisites {
  const rec = asRecord(raw);
  if (!rec) return { ready: true, missing: [], guide: "" };
  const missing: string[] = [];
  if (Array.isArray(rec.missing)) {
    for (const item of rec.missing) {
      if (missing.length >= 24) break;
      if (typeof item !== "string") continue;
      const trimmed = item.trim();
      if (!trimmed) continue;
      missing.push(trimmed.slice(0, 240));
    }
  }
  return {
    ready: rec.ready !== false,
    missing,
    guide: typeof rec.guide === "string" ? rec.guide.trim().slice(0, 2048) : "",
  };
}

function normalizeInstalledPlugin(raw: unknown): InstalledPluginItem | null {
  const rec = asRecord(raw);
  if (!rec) return null;
  const name = typeof rec.name === "string" ? rec.name.trim() : "";
  if (!name) return null;
  const displayName = typeof rec.displayName === "string" && rec.displayName.trim()
    ? rec.displayName.trim()
    : name;
  return {
    name,
    displayName,
    description: typeof rec.description === "string" ? rec.description.trim() : "",
    switchKey: typeof rec.switchKey === "string" ? rec.switchKey.trim() : "",
    enabled: rec.enabled === true,
    prerequisites: normalizeInstalledPluginPrerequisites(rec.prerequisites),
  };
}

/**
 * 读取已安装插件列表（GET /_portal/api/plugins）。
 * 端点不可用 / 404 / 返回体异常时优雅降级为空数组，绝不阻塞设置页。
 */
export async function fetchInstalledPlugins(fetchImpl: typeof fetch = fetch): Promise<InstalledPluginItem[]> {
  try {
    const res = await fetchImpl("/_portal/api/plugins");
    if (!res || !res.ok) return [];
    const body = await parseJsonSafe(res);
    const rec = asRecord(body);
    const list = Array.isArray(body)
      ? body
      : rec && Array.isArray(rec.plugins)
        ? (rec.plugins as unknown[])
        : [];
    return list
      .map(normalizeInstalledPlugin)
      .filter((plugin): plugin is InstalledPluginItem => plugin !== null);
  } catch {
    return [];
  }
}

export type ToggleInstalledPluginResult =
  | { ok: true; plugin: InstalledPluginItem }
  | { ok: false; status: number; code?: string; error: string; prerequisites?: InstalledPluginPrerequisites };

/**
 * 切换已安装插件开关（POST /_portal/api/plugins/:name/toggle）。
 * 结构化返回，便于页面精准识别 412 prerequisites_not_met 并原地展示缺失项与引导。
 */
export async function toggleInstalledPlugin(
  name: string,
  enabled: boolean,
  fetchImpl: typeof fetch = fetch,
): Promise<ToggleInstalledPluginResult> {
  const res = await callJson<unknown>(
    `/_portal/api/plugins/${encodeURIComponent(name)}/toggle`,
    { method: "POST", body: JSON.stringify({ enabled }) },
    fetchImpl,
  );
  const rec = asRecord(res.data);
  if (res.ok) {
    const rawPlugin = rec && rec.plugin !== undefined ? rec.plugin : res.data;
    const plugin = normalizeInstalledPlugin(rawPlugin);
    if (!plugin) {
      return {
        ok: false,
        status: res.status,
        code: res.code ?? undefined,
        error: res.error ?? "Invalid plugin response",
      };
    }
    return { ok: true, plugin };
  }
  const result: { ok: false; status: number; code?: string; error: string; prerequisites?: InstalledPluginPrerequisites } = {
    ok: false,
    status: res.status,
    error: res.error ?? `HTTP ${res.status}`,
  };
  if (res.code) result.code = res.code;
  const prereqRaw = rec?.prerequisites !== undefined
    ? rec.prerequisites
    : (rec && (Array.isArray(rec.missing) || typeof rec.guide === "string") ? rec : undefined);
  if (prereqRaw !== undefined) {
    result.prerequisites = normalizeInstalledPluginPrerequisites(prereqRaw);
  }
  return result;
}

function normalizeEffortList(raw: unknown): string[] {
  if (!Array.isArray(raw)) return [];
  const out: string[] = [];
  for (const value of raw) {
    if (typeof value !== "string") continue;
    const trimmed = value.trim();
    if (!trimmed || out.includes(trimmed)) continue;
    out.push(trimmed);
  }
  return out;
}

function normalizeRotateModel(raw: unknown): RotateCapabilityModel | null {
  if (typeof raw === "string") {
    const id = raw.trim();
    return id ? { id, label: id, efforts: [] } : null;
  }
  const rec = asRecord(raw);
  if (!rec) return null;
  const id = typeof rec.id === "string" ? rec.id.trim() : "";
  if (!id) return null;
  const label = typeof rec.label === "string" && rec.label.trim() ? rec.label : id;
  const model: RotateCapabilityModel = { id, label, efforts: normalizeEffortList(rec.efforts) };
  if (typeof rec.defaultEffort === "string") model.defaultEffort = rec.defaultEffort;
  else if (rec.defaultEffort === null) model.defaultEffort = null;
  return model;
}

export function isRetiredLiveSnapshotProfile(raw: {
  id?: string | null;
  profileId?: string | null;
  name?: string | null;
  authKind?: string | null;
  auth_kind?: string | null;
} | null | undefined): boolean {
  if (!raw) return false;
  const authKind = String(raw.authKind ?? raw.auth_kind ?? "").trim().toLowerCase();
  const id = String(raw.id ?? raw.profileId ?? "").trim().toLowerCase();
  const name = String(raw.name ?? "").trim().toLowerCase();
  return authKind === "live_snapshot" || id === "opencode-live" || name === "opencode-live";
}

function normalizeRotateProfile(raw: unknown): RotateCapabilityProfile | null {
  const rec = asRecord(raw);
  if (!rec) return null;
  const profileId =
    typeof rec.profileId === "string" && rec.profileId.trim()
      ? rec.profileId.trim()
      : typeof rec.id === "string" && rec.id.trim()
        ? rec.id.trim()
        : "";
  if (!profileId) return null;
  const authKind =
    typeof rec.authKind === "string"
      ? rec.authKind.trim()
      : typeof rec.auth_kind === "string"
        ? rec.auth_kind.trim()
        : undefined;
  // 后端 RotateProfileCapability 序列化字段为 profileName（camelCase），兼容旧 name
  const name =
    typeof rec.name === "string" && rec.name.trim()
      ? rec.name.trim()
      : typeof rec.profileName === "string" && rec.profileName.trim()
        ? rec.profileName.trim()
        : undefined;
  if (isRetiredLiveSnapshotProfile({ id: profileId, name, authKind })) return null;
  const models: RotateCapabilityModel[] = [];
  if (Array.isArray(rec.models)) {
    for (const item of rec.models) {
      const model = normalizeRotateModel(item);
      if (model) models.push(model);
    }
  }
  const profile: RotateCapabilityProfile = { profileId, models };
  if (name) profile.name = name;
  if (typeof rec.kind === "string" && rec.kind.trim()) profile.kind = rec.kind.trim();
  if (authKind) profile.authKind = authKind;
  if (typeof rec.isHostDefault === "boolean") profile.isHostDefault = rec.isHostDefault;
  else if (typeof rec.is_host_default === "boolean") profile.isHostDefault = rec.is_host_default;
  if (typeof rec.authed === "boolean") profile.authed = rec.authed;
  if (typeof rec.defaultModel === "string") profile.defaultModel = rec.defaultModel;
  else if (rec.defaultModel === null) profile.defaultModel = null;
  return profile;
}

function normalizeRotateAgent(raw: unknown): RotateCapabilityAgent | null {
  const rec = asRecord(raw);
  if (!rec) return null;
  const engine = typeof rec.engine === "string" ? rec.engine.trim() : "";
  if (!engine) return null;
  const agent: RotateCapabilityAgent = { engine };
  if (typeof rec.label === "string" && rec.label.trim()) agent.label = rec.label;
  const models: RotateCapabilityModel[] = [];
  if (Array.isArray(rec.models)) {
    for (const item of rec.models) {
      const model = normalizeRotateModel(item);
      if (model) models.push(model);
    }
  }
  agent.models = models;
  if (Array.isArray(rec.profiles)) {
    const profiles = rec.profiles
      .map(normalizeRotateProfile)
      .filter((p): p is RotateCapabilityProfile => p !== null);
    agent.profiles = profiles;
  }
  const efforts = normalizeEffortList(rec.efforts);
  if (efforts.length > 0) agent.efforts = efforts;
  if (typeof rec.defaultModel === "string") agent.defaultModel = rec.defaultModel;
  else if (rec.defaultModel === null) agent.defaultModel = null;
  if (typeof rec.defaultEffort === "string") agent.defaultEffort = rec.defaultEffort;
  else if (rec.defaultEffort === null) agent.defaultEffort = null;
  return agent;
}

export function fetchRotateCapabilities(fetchImpl: typeof fetch = fetch) {
  return callJson<{ ok?: boolean; agents?: RotateCapabilityAgent[] }>(
    "/_init/api/rotate/capabilities",
    undefined,
    fetchImpl,
  ).then((res) => {
    const rec = asRecord(res.data);
    if (!rec) return res;
    const rawAgents = Array.isArray(rec.agents) ? rec.agents : [];
    const agents = rawAgents
      .map(normalizeRotateAgent)
      .filter((a): a is RotateCapabilityAgent => a !== null);
    const data: { ok?: boolean; agents?: RotateCapabilityAgent[] } = { agents };
    if (typeof rec.ok === "boolean") data.ok = rec.ok;
    return { ...res, data };
  });
}

export function triggerRotate(
  payload: {
    dir: string;
    role: string;
    mode: "auto" | "force" | "cancel";
    targetEngine?: string;
    targetModel?: string;
    targetEffort?: string;
    targetProfile?: string;
    skipWait?: boolean;
  },
  fetchImpl: typeof fetch = fetch,
) {
  return callJson<{ ok?: boolean; message?: string; output?: string }>(
    "/_init/api/rotate/trigger",
    { method: "POST", body: JSON.stringify(payload) },
    fetchImpl,
  );
}

export function fetchPanelSessions(limit = 200, fetchImpl: typeof fetch = fetch) {
  return callJson<PanelDiscoveredSession[]>(
    `/_panel/api/v1/sessions?limit=${limit}`,
    undefined,
    fetchImpl,
  );
}

export function deletePanelSessions(
  items: DeleteSessionTarget[],
  fetchImpl: typeof fetch = fetch,
) {
  return callJson<{ ok?: boolean; results?: Array<{ deleted: boolean; error?: string | null }> }>(
    "/_panel/api/v1/sessions/delete",
    { method: "POST", body: JSON.stringify({ items }) },
    fetchImpl,
  );
}

export function fetchTrashedSessions(fetchImpl: typeof fetch = fetch) {
  return callJson<TrashedSessionEntry[]>(
    "/_panel/api/v1/sessions/trash",
    undefined,
    fetchImpl,
  );
}

export function restoreTrashedSession(
  payload: { agent: string; sessionId: string; trashId?: string },
  fetchImpl: typeof fetch = fetch,
) {
  return callJson<TrashedSessionEntry>(
    "/_panel/api/v1/sessions/trash/restore",
    { method: "POST", body: JSON.stringify(payload) },
    fetchImpl,
  );
}

export function purgeTrashedSession(
  payload: { agent: string; sessionId: string; trashId?: string },
  fetchImpl: typeof fetch = fetch,
) {
  return callJson<{ ok?: boolean; purged?: boolean }>(
    "/_panel/api/v1/sessions/trash/purge",
    { method: "POST", body: JSON.stringify(payload) },
    fetchImpl,
  );
}

export function resumePanelSession(
  payload: { agent: string; sessionId: string; cwd: string },
  fetchImpl: typeof fetch = fetch,
) {
  return callJson<Record<string, unknown>>(
    "/_panel/api/v1/instances/resume",
    { method: "POST", body: JSON.stringify(payload) },
    fetchImpl,
  );
}

export function fetchPanelProfiles(agent?: string, fetchImpl: typeof fetch = fetch) {
  const qs = agent ? `?agent=${encodeURIComponent(agent)}` : "";
  return callJson<PanelProfile[]>(`/_panel/api/v1/profiles${qs}`, undefined, fetchImpl).then((res) => {
    if (!res.ok || !Array.isArray(res.data)) return res;
    return {
      ...res,
      data: res.data.filter((p) => !isRetiredLiveSnapshotProfile(p)),
    };
  });
}

export function getSwitchOptions(target: string, fetchImpl: typeof fetch = fetch) {
  return callJson<SwitchOptionsResponse>(
    `/_panel/api/v1/instances/${encodeURIComponent(target)}/switch-options`,
    undefined,
    fetchImpl,
  );
}

export function switchInstanceProfile(
  target: string,
  payload: { profileId: string; sessionId?: string },
  fetchImpl: typeof fetch = fetch,
) {
  return callJson<Record<string, unknown>>(
    `/_panel/api/v1/instances/${encodeURIComponent(target)}/switch-profile`,
    { method: "POST", body: JSON.stringify(payload) },
    fetchImpl,
  );
}

export function restartInstance(
  target: string,
  payload: { sessionId?: string } = {},
  fetchImpl: typeof fetch = fetch,
) {
  return callJson<Record<string, unknown>>(
    `/_panel/api/v1/instances/${encodeURIComponent(target)}/restart`,
    { method: "POST", body: JSON.stringify(payload) },
    fetchImpl,
  );
}

export function killInstance(target: string, fetchImpl: typeof fetch = fetch) {
  return callJson<{ ok?: boolean }>(
    `/_panel/api/v1/instances/${encodeURIComponent(target)}/kill`,
    { method: "POST" },
    fetchImpl,
  );
}

/**
 * I-401：删除实例（DELETE /instances/{target}）——herdr rm 终端并删面板记录，
 * 与顶部标签 ×（tab/close 移除终端）效果对齐：kill 后必须再删，否则已结束终端
 * 滞留列表。cleanupDir=false：只移除终端与记录，不删隔离实例目录（历史恢复仍可用）。
 */
export function deleteInstance(target: string, fetchImpl: typeof fetch = fetch) {
  return callJson<{ ok?: boolean; deleted?: boolean }>(
    `/_panel/api/v1/instances/${encodeURIComponent(target)}?cleanupDir=false`,
    { method: "DELETE" },
    fetchImpl,
  );
}
