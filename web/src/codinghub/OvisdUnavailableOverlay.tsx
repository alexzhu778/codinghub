import { useEffect, useState } from "react";
import {
  createOvisdRecoveryController,
  type OvisdRecoveryState,
} from "./ovisdUnavailableState";

type Controller = ReturnType<typeof createOvisdRecoveryController>;

let singleton: Controller | null = null;
let installed = false;

function getController(): Controller | null {
  if (singleton) return singleton;
  if (typeof window === "undefined" || typeof window.fetch !== "function") return null;
  singleton = createOvisdRecoveryController({
    fetch: window.fetch.bind(window),
    WebSocket: typeof window.WebSocket === "function" ? window.WebSocket : undefined,
  });
  return singleton;
}

export function reportOvisdUnavailable(reason?: string) {
  getController()?.reportUnavailable(reason);
}

export function installOvisdUnavailableInterceptor() {
  if (installed || typeof window === "undefined" || typeof window.fetch !== "function") return;
  const ctrl = getController();
  if (!ctrl) return;
  installed = true;
  const wrappedFetch = (input: string | URL | Request, init?: RequestInit) =>
    ctrl.wrappedFetch(input, init);
  window.fetch = Object.assign(wrappedFetch, { preconnect: window.fetch.preconnect });
  if (typeof window.WebSocket === "function") {
    window.WebSocket = ctrl.wrapWebSocket(window.WebSocket);
  }
}

/**
 * Stage 143 / D-089：页面内故障恢复浮层 + /ws 连续断连非遮挡提示条。
 * 挂载于根部，不依赖任何其他接口成功：
 * 1) 任一 HTTP 接口返回 503 ovisd_unavailable → 整页恢复浮层 +「立即重试」；
 * 2) 走自有后端时 /ws 连续失败约 10 秒（无 503）→ 顶部不挡内容的提示条「连不上新后端，正在重试」，连上自动消失。
 */
export function OvisdUnavailableOverlay() {
  const [state, setState] = useState<OvisdRecoveryState>(() => (
    getController()?.getState() ?? {
      visible: false,
      reason: "",
      wsBannerVisible: false,
      wsBannerReason: "",
    }
  ));
  const [retries, setRetries] = useState(0);

  useEffect(() => {
    installOvisdUnavailableInterceptor();
    const ctrl = getController();
    if (!ctrl) return;
    setState(ctrl.getState());
    return ctrl.subscribe((next) => setState(next));
  }, []);

  useEffect(() => {
    if (!state.visible) return;
    let alive = true;
    const ctrl = getController();
    const timer = window.setInterval(async () => {
      if (!alive) return;
      setRetries((n) => n + 1);
      try {
        const fn = ctrl?.rawFetch ?? window.fetch.bind(window);
        const res = await fn("/api/health", {
          credentials: "same-origin",
          cache: "no-store",
        });
        if (!res.ok) return;
        const data = await res.json() as { ok?: boolean };
        if (!alive) return;
        if (res.ok && data?.ok === true) {
          ctrl?.clearUnavailable();
          window.location.reload();
        }
      } catch {
        /* keep retrying */
      }
    }, 3000);
    return () => {
      alive = false;
      window.clearInterval(timer);
    };
  }, [state.visible]);

  if (state.visible) {
    return (
      <div
        role="alertdialog"
        aria-modal="true"
        data-testid="ovisd-unavailable-overlay"
        style={{
          position: "fixed",
          inset: 0,
          zIndex: 99999,
          display: "flex",
          alignItems: "center",
          justifyContent: "center",
          background: "rgba(15, 17, 22, 0.88)",
          color: "#e6eaf2",
          padding: 24,
          fontFamily: "system-ui, -apple-system, sans-serif",
        }}
      >
        <div
          style={{
            maxWidth: 460,
            width: "100%",
            background: "#1c202a",
            border: "1px solid rgba(255, 255, 255, 0.14)",
            borderRadius: 12,
            padding: 24,
            boxShadow: "0 16px 48px rgba(0, 0, 0, 0.45)",
          }}
        >
          <h2 style={{ margin: "0 0 10px", fontSize: 18, fontWeight: 600 }}>
            终端服务暂不可用
          </h2>
          <p style={{ margin: "0 0 12px", fontSize: 14, lineHeight: 1.6, opacity: 0.9 }}>
            {state.reason}
          </p>
          <p style={{ margin: "0 0 18px", fontSize: 13, opacity: 0.72 }}>
            自动重连中…（已检测 {retries} 次）
          </p>
          <div style={{ display: "flex", gap: 10, alignItems: "center" }}>
            <button
              type="button"
              data-testid="ovisd-retry-btn"
              onClick={() => window.location.reload()}
              style={{
                padding: "9px 16px",
                borderRadius: 8,
                border: "none",
                background: "#3b82f6",
                color: "#ffffff",
                fontSize: 14,
                fontWeight: 600,
                cursor: "pointer",
              }}
            >
              立即重试
            </button>
          </div>
        </div>
      </div>
    );
  }

  if (state.wsBannerVisible) {
    return (
      <div
        role="status"
        aria-live="polite"
        data-testid="ovisd-ws-banner"
        style={{
          position: "fixed",
          top: 10,
          left: "50%",
          transform: "translateX(-50%)",
          zIndex: 99990,
          display: "flex",
          alignItems: "center",
          gap: 12,
          background: "rgba(28, 32, 42, 0.96)",
          color: "#e6eaf2",
          border: "1px solid rgba(251, 191, 36, 0.45)",
          borderRadius: 999,
          padding: "7px 14px",
          fontSize: 13,
          fontFamily: "system-ui, -apple-system, sans-serif",
          boxShadow: "0 8px 24px rgba(0, 0, 0, 0.35)",
          maxWidth: "calc(100vw - 24px)",
        }}
      >
        <span>{state.wsBannerReason || "连不上终端服务，正在重试"}</span>
        <button
          type="button"
          data-testid="ovisd-ws-retry-btn"
          onClick={() => window.location.reload()}
          style={{
            padding: "4px 11px",
            borderRadius: 999,
            border: "none",
            background: "#3b82f6",
            color: "#ffffff",
            fontSize: 12,
            fontWeight: 600,
            cursor: "pointer",
            whiteSpace: "nowrap",
          }}
        >
          立即重试
        </button>
      </div>
    );
  }

  return null;
}
