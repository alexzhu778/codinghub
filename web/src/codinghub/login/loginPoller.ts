/**
 * 全局登录自动检测轮询（Stage 135 S1b）。
 *
 * 模块级全局 store，不依赖 SettingsDialog 是否打开：登录终端拉起后
 * 每 3 秒 `POST /_panel/api/v1/profiles/{id}/check`，`status === "valid"`
 * 即成功停止；15 分钟（900_000ms）未成功即超时停止。测试可注入
 * `intervalMs` / `timeoutMs` / `fetchImpl`。
 */

export const LOGIN_POLL_INTERVAL_MS = 3000;
export const DEFAULT_LOGIN_POLL_INTERVAL_MS = LOGIN_POLL_INTERVAL_MS;
export const LOGIN_CHECK_INTERVAL_MS = LOGIN_POLL_INTERVAL_MS;

export const LOGIN_TIMEOUT_MS = 900_000;
export const DEFAULT_LOGIN_TIMEOUT_MS = LOGIN_TIMEOUT_MS;
export const LOGIN_POLL_TIMEOUT_MS = LOGIN_TIMEOUT_MS;

export type LoginPollerStatus = "idle" | "polling" | "succeeded" | "timeout" | "failed" | "closed";

export interface LoginPollerSnapshot {
  status: LoginPollerStatus;
  /** 与 `status` 同义的别名，便于不同订阅方的读法。 */
  phase: LoginPollerStatus;
  state: LoginPollerStatus;
  profileId: string | null;
  label: string | null;
  paneId: string | null;
  startedAt: number | null;
  error: string | null;
}

export interface LoginPollerStartOptions {
  profileId: string;
  label?: string;
  paneId?: string | null;
  previousStatus?: string;
  previousCheckedAt?: string;
  intervalMs?: number;
  timeoutMs?: number;
  fetchImpl?: typeof fetch;
}

export interface StartAccountLoginOptions {
  profileId: string;
  label?: string;
  previousStatus?: string;
  previousCheckedAt?: string;
  onCloseSettings: () => void;
  onOpenPane: (paneId: string) => void;
  intervalMs?: number;
  timeoutMs?: number;
  fetchImpl?: typeof fetch;
}

const IDLE_SNAPSHOT: LoginPollerSnapshot = {
  status: "idle",
  phase: "idle",
  state: "idle",
  profileId: null,
  label: null,
  paneId: null,
  startedAt: null,
  error: null,
};

let snapshot: LoginPollerSnapshot = { ...IDLE_SNAPSHOT };
const listeners = new Set<() => void>();

let intervalTimer: ReturnType<typeof setInterval> | null = null;
let timeoutTimer: ReturnType<typeof setTimeout> | null = null;
/** 每次 start/stop 递增；迟到的异步 check 回包按代次丢弃。 */
let generation = 0;
let activeFetchImpl: typeof fetch | undefined;

function emit(): void {
  for (const listener of [...listeners]) listener();
}

function setSnapshot(next: LoginPollerSnapshot): void {
  snapshot = next;
  emit();
}

function stopTimers(): void {
  if (intervalTimer !== null) {
    clearInterval(intervalTimer);
    intervalTimer = null;
  }
  if (timeoutTimer !== null) {
    clearTimeout(timeoutTimer);
    timeoutTimer = null;
  }
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

function getSnapshot(): LoginPollerSnapshot {
  return snapshot;
}

function start(options: LoginPollerStartOptions): void {
  stopTimers();
  generation += 1;
  const gen = generation;
  activeFetchImpl = options.fetchImpl;

  const intervalMs =
    typeof options.intervalMs === "number" && options.intervalMs > 0
      ? options.intervalMs
      : LOGIN_POLL_INTERVAL_MS;
  const timeoutMs =
    typeof options.timeoutMs === "number" && options.timeoutMs > 0
      ? options.timeoutMs
      : LOGIN_TIMEOUT_MS;

  const startedAt = Date.now();
  const prevStatusLower = (options.previousStatus ?? "").trim().toLowerCase();
  const startedValid = prevStatusLower === "valid" || prevStatusLower.startsWith("valid ");
  const prevCheckedAt = (options.previousCheckedAt ?? "").trim();
  let sawNonValid = false;

  setSnapshot({
    status: "polling",
    phase: "polling",
    state: "polling",
    profileId: options.profileId,
    label: options.label ?? null,
    paneId: options.paneId ?? null,
    startedAt,
    error: null,
  });

  const extractCheckedAt = (rec: Record<string, unknown>): string => {
    for (const k of ["checkedAt", "checked_at", "updatedAt", "updated_at", "lastCheckedAt", "last_checked_at"]) {
      const v = rec[k];
      if (typeof v === "string" && v.trim() !== "") return v.trim();
    }
    return "";
  };

  const tick = async (): Promise<void> => {
    if (gen !== generation) return;
    const fetchImpl = activeFetchImpl ?? globalThis.fetch;
    if (typeof fetchImpl !== "function") return;
    try {
      const res = await fetchImpl(
        `/_panel/api/v1/profiles/${encodeURIComponent(options.profileId)}/check`,
        {
          method: "POST",
          credentials: "same-origin",
          headers: { "Content-Type": "application/json" },
        },
      );
      if (gen !== generation) return;
      let body: unknown = null;
      try {
        body = await res.json();
      } catch {
        body = null;
      }
      if (gen !== generation) return;
      const rec = body && typeof body === "object" ? (body as Record<string, unknown>) : null;
      const status = rec?.status;
      if (status === "valid") {
        if (startedValid && !sawNonValid) {
          const checkedAt = rec ? extractCheckedAt(rec) : "";
          const parsedTs = checkedAt ? Date.parse(checkedAt) : Number.NaN;
          const isNewerTs =
            checkedAt !== "" &&
            checkedAt !== prevCheckedAt &&
            (Number.isNaN(parsedTs) ? prevCheckedAt !== "" : parsedTs >= startedAt);
          if (!isNewerTs) return;
        }
        stopTimers();
        generation += 1;
        setSnapshot({
          ...snapshot,
          status: "succeeded",
          phase: "succeeded",
          state: "succeeded",
          error: null,
        });
      } else if (typeof status === "string" && status.trim() !== "") {
        sawNonValid = true;
      }
    } catch {
      // 单次检测失败不终止轮询：下个周期重试，直到成功 / 超时 / 面板关闭。
    }
  };

  intervalTimer = setInterval(() => {
    void tick();
  }, intervalMs);

  timeoutTimer = setTimeout(() => {
    if (gen !== generation) return;
    stopTimers();
    generation += 1;
    setSnapshot({
      ...snapshot,
      status: "timeout",
      phase: "timeout",
      state: "timeout",
    });
  }, timeoutMs);
}

function notifyPaneClosed(paneId: string): void {
  if (snapshot.paneId !== null && snapshot.paneId !== paneId) return;
  stopTimers();
  generation += 1;
  activeFetchImpl = undefined;
  setSnapshot({ ...IDLE_SNAPSHOT });
}

function dismiss(): void {
  stopTimers();
  generation += 1;
  activeFetchImpl = undefined;
  setSnapshot({ ...IDLE_SNAPSHOT });
}

function resetForTests(): void {
  stopTimers();
  generation += 1;
  activeFetchImpl = undefined;
  setSnapshot({ ...IDLE_SNAPSHOT });
}

export const loginPoller = {
  subscribe,
  getSnapshot,
  start,
  notifyPaneClosed,
  dismiss,
  resetForTests,
};

export { start, subscribe, getSnapshot, dismiss, notifyPaneClosed, resetForTests };
export function startLoginPoller(options: LoginPollerStartOptions): void {
  loginPoller.start(options);
}

function paneIdFromLoginTerminalBody(body: unknown): string {
  if (!body || typeof body !== "object") return "";
  const record = body as Record<string, unknown>;
  const candidates = ["paneId", "terminalName", "address", "terminal", "pane_id", "name"];
  for (const key of candidates) {
    const value = record[key];
    if (typeof value === "string" && value.trim() !== "") return value;
  }
  const nested = record.data;
  if (nested && typeof nested === "object") return paneIdFromLoginTerminalBody(nested);
  return "";
}

/**
 * 启动账号登录：调用顺序严格为
 *   1. `POST /_panel/api/v1/profiles/{id}/login-terminal` 取 `paneId`
 *      （兼容 `terminalName` / `paneId` / `address`）；
 *   2. `onCloseSettings()`；
 *   3. `onOpenPane(paneId)`；
 *   4. `loginPoller.start({ profileId, label, paneId })`。
 */
function errorFromLoginTerminalBody(body: unknown, status: number): string {
  if (body && typeof body === "object") {
    const rec = body as Record<string, unknown>;
    for (const k of ["error", "message", "detail"]) {
      const v = rec[k];
      if (typeof v === "string" && v.trim() !== "") return v.trim();
    }
  }
  return status > 0 ? `HTTP ${status}` : "network_error";
}

export async function startAccountLogin(
  options: StartAccountLoginOptions,
): Promise<string> {
  const fetchImpl = options.fetchImpl ?? globalThis.fetch;
  let res: Response;
  try {
    res = await fetchImpl(
      `/_panel/api/v1/profiles/${encodeURIComponent(options.profileId)}/login-terminal`,
      {
        method: "POST",
        credentials: "same-origin",
        headers: { "Content-Type": "application/json" },
      },
    );
  } catch (err) {
    stopTimers();
    generation += 1;
    setSnapshot({
      status: "failed",
      phase: "failed",
      state: "failed",
      profileId: options.profileId,
      label: options.label ?? null,
      paneId: null,
      startedAt: Date.now(),
      error: err instanceof Error ? err.message : String(err),
    });
    return "";
  }
  let body: unknown = null;
  try {
    body = await res.json();
  } catch {
    body = null;
  }
  const paneId = paneIdFromLoginTerminalBody(body);
  if (!res.ok || paneId === "") {
    stopTimers();
    generation += 1;
    const errText = !res.ok
      ? errorFromLoginTerminalBody(body, res.status)
      : "no_terminal_address";
    setSnapshot({
      status: "failed",
      phase: "failed",
      state: "failed",
      profileId: options.profileId,
      label: options.label ?? null,
      paneId: null,
      startedAt: Date.now(),
      error: errText,
    });
    return "";
  }

  options.onCloseSettings();
  options.onOpenPane(paneId);
  loginPoller.start({
    profileId: options.profileId,
    label: options.label,
    paneId,
    previousStatus: options.previousStatus,
    previousCheckedAt: options.previousCheckedAt,
    intervalMs: options.intervalMs,
    timeoutMs: options.timeoutMs,
    fetchImpl: options.fetchImpl,
  });
  return paneId;
}

export default loginPoller;
