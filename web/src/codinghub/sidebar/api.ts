import type {
  BrowseResponse,
  CodingHubWorkspace,
  DeleteSessionTarget,
  PanelDiscoveredSession,
  PanelProfile,
  ProjectDetailResponse,
  RotateCapabilityAgent,
  SubcliConfig,
  SubcliRow,
  TrashedSessionEntry,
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

async function callJson<T>(
  url: string,
  init?: RequestInit,
  fetchImpl: typeof fetch = fetch,
): Promise<ApiCallResult<T>> {
  try {
    const headers = new Headers(init?.headers);
    if (init?.body !== undefined && !headers.has("Content-Type")) {
      headers.set("Content-Type", "application/json");
    }
    const res = await fetchImpl(url, { ...init, headers });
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
    return {
      ok: false,
      status: 0,
      code: "network_error",
      error: err instanceof Error ? err.message : String(err),
      data: null,
    };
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
    ifMatch?: string | null;
    members: Array<{ name: string; role: string; position: string; hcTerm: string; status?: string }>;
    subcliConfig?: SubcliConfig;
    subclis?: SubcliRow[];
  },
  fetchImpl: typeof fetch = fetch,
) {
  return callJson<{ ok?: boolean; rosterHash?: string; subcliWarnings?: string[] }>(
    "/_init/api/save",
    { method: "POST", body: JSON.stringify(payload) },
    fetchImpl,
  );
}

export function fetchRotateCapabilities(fetchImpl: typeof fetch = fetch) {
  return callJson<{ ok?: boolean; agents?: RotateCapabilityAgent[] }>(
    "/_init/api/rotate/capabilities",
    undefined,
    fetchImpl,
  );
}

export function triggerRotate(
  payload: {
    dir: string;
    role: string;
    mode: "auto" | "force" | "cancel";
    targetEngine?: string;
    targetModel?: string;
    targetEffort?: string;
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
  payload: { agent: string; sessionId: string; cwd: string; profileId?: string; name?: string },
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
  return callJson<PanelProfile[]>(`/_panel/api/v1/profiles${qs}`, undefined, fetchImpl);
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
