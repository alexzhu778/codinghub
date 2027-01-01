import { useEffect, useState } from "react";
import { fetchAuthStatus } from "./api.ts";

function isZhLocale(): boolean {
  if (typeof document !== "undefined") {
    const htmlLang = document.documentElement?.lang?.toLowerCase();
    if (htmlLang) return htmlLang.startsWith("zh");
  }
  if (typeof navigator !== "undefined") {
    return (navigator.language || "").toLowerCase().startsWith("zh");
  }
  return false;
}

export function TestModeBanner() {
  const [testMode, setTestMode] = useState(false);

  useEffect(() => {
    let alive = true;
    fetchAuthStatus()
      .then((status) => {
        if (alive && status.testMode === true) setTestMode(true);
      })
      .catch(() => {
        /* fail-closed: leave banner hidden when auth status is unavailable */
      });
    return () => {
      alive = false;
    };
  }, []);

  if (!testMode) return null;

  const text = isZhLocale()
    ? "测试模式 — 免登录隔离实例"
    : "Test mode — isolated unauthenticated instance";

  return (
    <div
      role="status"
      aria-live="polite"
      data-ch-test-mode-banner="1"
      style={{
        position: "relative",
        zIndex: 10000,
        width: "100%",
        padding: "6px 12px",
        textAlign: "center",
        fontSize: 12,
        fontWeight: 600,
        letterSpacing: "0.02em",
        background: "#b45309",
        color: "#ffffff",
      }}
    >
      {text}
    </div>
  );
}
