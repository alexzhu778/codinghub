import { useEffect, useRef, useState, type KeyboardEvent } from "react";
import type { PaneView } from "../../lib/actions.ts";
import { useT } from "../../lib/i18n.ts";
import {
  postPortalPaneKey,
  QUICK_KEY_ITEMS,
  type PaneKeyPayload,
} from "./api.ts";

export interface QuickKeysBarProps {
  paneId: string;
  view: PaneView;
  locked: boolean;
  compact?: boolean;
  fetchImpl?: typeof fetch;
}

export function QuickKeysBar({
  paneId,
  view,
  locked,
  compact = false,
  fetchImpl = fetch,
}: QuickKeysBarProps) {
  const t = useT();
  const [menuOpen, setMenuOpen] = useState(false);
  const [sending, setSending] = useState(false);
  const [toast, setToast] = useState<{ text: string; isError: boolean } | null>(null);
  const rootRef = useRef<HTMLDivElement | null>(null);
  const toastTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  useEffect(() => {
    if (!menuOpen) return;
    const onDocDown = (ev: MouseEvent) => {
      if (rootRef.current && !rootRef.current.contains(ev.target as Node)) {
        setMenuOpen(false);
      }
    };
    document.addEventListener("mousedown", onDocDown);
    return () => document.removeEventListener("mousedown", onDocDown);
  }, [menuOpen]);

  useEffect(() => {
    return () => {
      if (toastTimerRef.current) clearTimeout(toastTimerRef.current);
    };
  }, []);

  // AT10: strictly render ONLY in terminal view; completely omitted in chat view.
  if (view !== "terminal") return null;

  const showToast = (text: string, isError: boolean) => {
    setToast({ text, isError });
    if (toastTimerRef.current) clearTimeout(toastTimerRef.current);
    toastTimerRef.current = setTimeout(() => setToast(null), 2_400);
  };

  const dispatchKey = async (payload: PaneKeyPayload) => {
    if (locked || sending) return;
    setMenuOpen(false);
    setSending(true);
    try {
      const res = await postPortalPaneKey(paneId, payload, fetchImpl);
      if (res.kind === "ok") {
        const eng = res.engine ? ` (${res.engine})` : "";
        showToast(
          t("keys.sent", { pane: `${res.paneId}${eng}`, key: res.key }),
          false,
        );
      } else if (res.kind === "skipped") {
        showToast(
          t("keys.skipped", {
            pane: res.paneId,
            msg: res.message || t("keys.skippedDefault"),
          }),
          false,
        );
      } else if (res.network) {
        showToast(t("keys.networkError", { msg: res.error }), true);
      } else {
        showToast(
          t("keys.failed", {
            pane: res.paneId,
            err: res.error || t("keys.sendFailed"),
          }),
          true,
        );
      }
    } finally {
      setSending(false);
    }
  };

  const disabled = locked || sending;

  const onActivateKey = (ev: KeyboardEvent, fn: () => void) => {
    if (disabled) return;
    if (ev.key === "Enter" || ev.key === " ") {
      ev.preventDefault();
      fn();
    }
  };

  return (
    <div
      ref={rootRef}
      className={`ch-quick-keys${compact ? " ch-quick-keys--floating" : ""}`}
      data-ch-quick-keys="1"
      data-pane-id={paneId}
    >
      <span
        role="button"
        tabIndex={disabled ? -1 : 0}
        aria-disabled={disabled ? "true" : undefined}
        className="ch-quick-keys-btn"
        title={t("keys.steerTitle")}
        onClick={() => {
          if (!disabled) void dispatchKey({ action: "steer" });
        }}
        onKeyDown={(ev) => onActivateKey(ev, () => void dispatchKey({ action: "steer" }))}
      >
        {t("keys.steer")}
      </span>
      <span
        role="button"
        tabIndex={disabled ? -1 : 0}
        aria-disabled={disabled ? "true" : undefined}
        className="ch-quick-keys-btn"
        aria-label={t("keys.moreKeys")}
        aria-expanded={menuOpen}
        title={t("keys.moreKeys")}
        onClick={() => {
          if (!disabled) setMenuOpen((prev) => !prev);
        }}
        onKeyDown={(ev) => onActivateKey(ev, () => setMenuOpen((prev) => !prev))}
      >
        ▾
      </span>
      {menuOpen && !locked ? (
        <div className="ch-quick-keys-menu" role="menu">
          {QUICK_KEY_ITEMS.map((item) => (
            <span
              key={item.key}
              role="menuitem"
              tabIndex={0}
              className="ch-quick-keys-item"
              onClick={() => void dispatchKey({ action: "key", key: item.key })}
              onKeyDown={(ev) =>
                onActivateKey(ev, () => void dispatchKey({ action: "key", key: item.key }))
              }
            >
              {item.label}
            </span>
          ))}
        </div>
      ) : null}
      {toast ? (
        <div
          role="status"
          className={`ch-quick-keys-toast${toast.isError ? " is-err" : ""}`}
        >
          {toast.text}
        </div>
      ) : null}
    </div>
  );
}
