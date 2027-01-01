export interface OvisdRecoveryState {
  /** Blocking overlay when HTTP returns 503 ovisd_unavailable */
  visible: boolean;
  reason: string;
  /** Non-blocking banner when /ws fails continuously for >= threshold on ovisd */
  wsBannerVisible: boolean;
  wsBannerReason: string;
}

export interface OvisdRecoveryEnv {
  fetch: typeof fetch;
  WebSocket?: typeof WebSocket;
  isOnline?: () => boolean;
  now?: () => number;
  setTimeout?: typeof setTimeout;
  clearTimeout?: typeof clearTimeout;
  wsFailThresholdMs?: number;
}

export const DEFAULT_WS_FAIL_THRESHOLD_MS = 10_000;
export const DEFAULT_WS_BANNER_REASON = "连不上终端服务，正在重试";

export function isOvisWsUrl(rawUrl: string | URL): boolean {
  try {
    const u = typeof rawUrl === "string"
      ? new URL(rawUrl, typeof window !== "undefined" ? window.location.href : "http://127.0.0.1")
      : rawUrl;
    return u.pathname === "/ws" || u.pathname.endsWith("/ws");
  } catch {
    return String(rawUrl).includes("/ws");
  }
}

export function createOvisdRecoveryController(env: OvisdRecoveryEnv) {
  const rawFetch = env.fetch;
  const isOnline = env.isOnline ?? (() => (typeof navigator === "undefined" ? true : navigator.onLine !== false));
  const now = env.now ?? (() => Date.now());
  const setTimer = env.setTimeout ?? ((fn: () => void, ms: number) => globalThis.setTimeout(fn, ms));
  const clearTimer = env.clearTimeout ?? ((id: ReturnType<typeof setTimeout>) => globalThis.clearTimeout(id));
  const wsFailThresholdMs = env.wsFailThresholdMs ?? DEFAULT_WS_FAIL_THRESHOLD_MS;

  const listeners = new Set<(state: OvisdRecoveryState) => void>();
  let state: OvisdRecoveryState = {
    visible: false,
    reason: "",
    wsBannerVisible: false,
    wsBannerReason: "",
  };
  let wsFailureStartedAt: number | null = null;
  let wsBannerTimer: ReturnType<typeof setTimeout> | null = null;
  let wsProbeInFlight = false;

  function emit(next: OvisdRecoveryState) {
    if (
      state.visible === next.visible &&
      state.reason === next.reason &&
      state.wsBannerVisible === next.wsBannerVisible &&
      state.wsBannerReason === next.wsBannerReason
    ) {
      return;
    }
    state = next;
    for (const fn of listeners) fn(state);
  }

  function clearWsTimer() {
    if (wsBannerTimer !== null) {
      clearTimer(wsBannerTimer);
      wsBannerTimer = null;
    }
  }

  function reportUnavailable(reason?: string) {
    const msg = reason && reason.trim()
      ? reason.trim()
      : "终端服务暂不可用，正在尝试自动重连。";
    emit({ ...state, visible: true, reason: msg });
  }

  function clearUnavailable() {
    emit({ ...state, visible: false, reason: "" });
  }

  function onWsOpen() {
    wsFailureStartedAt = null;
    clearWsTimer();
    if (state.wsBannerVisible) {
      emit({ ...state, wsBannerVisible: false, wsBannerReason: "" });
    }
  }

  async function evaluateWsFailureBanner() {
    wsBannerTimer = null;
    if (wsFailureStartedAt === null || wsProbeInFlight) return;
    if (!isOnline()) {
      // Normal browser offline disconnect: do not blame ovisd
      return;
    }
    wsProbeInFlight = true;
    try {
      const res = await rawFetch("/api/health", {
        credentials: "same-origin",
        cache: "no-store",
      });
      if (!res.ok) return;
      const data = await res.json() as { ok?: boolean };
      // If WS already recovered while probing, do not show
      if (wsFailureStartedAt === null) return;
      if (res.ok && data?.ok === true) {
        emit({ ...state, wsBannerVisible: true, wsBannerReason: DEFAULT_WS_BANNER_REASON });
      } else if (state.wsBannerVisible) {
        emit({ ...state, wsBannerVisible: false, wsBannerReason: "" });
      }
    } catch {
      // HTTP to :7320 also failed -> normal network disconnect, do not show ovisd WS banner
    } finally {
      wsProbeInFlight = false;
    }
  }

  function onWsFailure() {
    if (wsFailureStartedAt === null) {
      wsFailureStartedAt = now();
    }
    if (state.wsBannerVisible) return;
    const elapsed = now() - wsFailureStartedAt;
    const remaining = Math.max(0, wsFailThresholdMs - elapsed);
    if (wsBannerTimer === null) {
      wsBannerTimer = setTimer(() => {
        void evaluateWsFailureBanner();
      }, remaining);
    }
  }

  async function wrappedFetch(...args: Parameters<typeof fetch>): Promise<Response> {
    const res = await rawFetch(...args);
    const backendHdr = res.headers.get("x-codinghub-ovis-backend");
    const reqUrl = typeof args[0] === "string"
      ? args[0]
      : args[0] instanceof URL
        ? args[0].href
        : (args[0] as Request | undefined)?.url ?? "";
    if (res.status === 503) {
      try {
        const cloned = res.clone();
        const data = await cloned.json() as { error?: { code?: string; message?: string } };
        if (data?.error?.code === "ovisd_unavailable" || backendHdr === "ovisd") {
          reportUnavailable(data?.error?.message);
        }
      } catch {
        if (backendHdr === "ovisd") {
          reportUnavailable();
        }
      }
    } else if (res.status === 502 && backendHdr === "ovisd" && reqUrl.includes("/api/session")) {
      // Snapshot/herdr-core unreachable on ovisd: show non-blocking terminal-service banner with 1-click Ovis switch-back.
      try {
        const cloned = res.clone();
        const data = await cloned.json() as { error?: { code?: string; message?: string } };
        if (data?.error?.code === "snapshot_failed") {
          emit({
            ...state,
            wsBannerVisible: true,
            wsBannerReason: "连不上终端服务，正在重试",
          });
        }
      } catch {
        emit({
          ...state,
          wsBannerVisible: true,
          wsBannerReason: "连不上终端服务，正在重试",
        });
      }
    } else if (res.ok && reqUrl.includes("/api/session") && state.wsBannerVisible && state.wsBannerReason === "连不上终端服务，正在重试") {
      emit({ ...state, wsBannerVisible: false, wsBannerReason: "" });
    }
    return res;
  }

  function wrapWebSocket(RawWS: typeof WebSocket): typeof WebSocket {
    class TrackedWebSocket extends RawWS {
      constructor(url: string | URL, protocols?: string | string[]) {
        super(url, protocols);
        if (isOvisWsUrl(url)) {
          let opened = false;
          this.addEventListener("open", () => {
            opened = true;
            onWsOpen();
          });
          this.addEventListener("error", () => {
            onWsFailure();
          });
          this.addEventListener("close", (ev: CloseEvent) => {
            if (!opened || (ev && ev.code !== 1000 && ev.code !== 1001)) {
              onWsFailure();
            }
          });
        }
      }
    }
    return TrackedWebSocket as unknown as typeof WebSocket;
  }

  return {
    getState: () => state,
    subscribe(fn: (s: OvisdRecoveryState) => void) {
      listeners.add(fn);
      return () => { listeners.delete(fn); };
    },
    rawFetch,
    wrappedFetch,
    wrapWebSocket,
    reportUnavailable,
    clearUnavailable,
    onWsOpen,
    onWsFailure,
    evaluateWsFailureBanner,
    dispose() {
      clearWsTimer();
      listeners.clear();
    },
  };
}
