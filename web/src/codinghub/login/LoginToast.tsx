import { useSyncExternalStore, type CSSProperties } from "react";

import { useT } from "../../lib/i18n.ts";
import { loginPoller } from "./loginPoller.ts";

export interface LoginToastProps {
  /** 点击「关闭登录终端」时交给父级的回调（父级关闭对应 pane）。 */
  onClosePane?: (paneId: string) => void;
  /** 兼容别名：关闭登录终端回调。 */
  onCloseTerminal?: (paneId: string) => void;
  /** 兼容别名：toast 关闭 / dismiss 时的回调。 */
  onDismiss?: () => void;
}

const toastStyle: CSSProperties = {
  position: "fixed",
  right: 16,
  bottom: 16,
  zIndex: 10300,
  display: "flex",
  alignItems: "center",
  gap: 10,
  padding: "10px 14px",
  borderRadius: 10,
  background: "var(--surface-raised, #fff)",
  color: "var(--text, inherit)",
  border: "1px solid var(--border, rgba(128,128,128,0.35))",
  boxShadow: "0 8px 24px rgba(0,0,0,0.18)",
  fontSize: 13,
};

const buttonStyle: CSSProperties = {
  padding: "6px 12px",
  borderRadius: 6,
  border: "1px solid var(--border, rgba(128,128,128,0.3))",
  background: "var(--surface-raised, transparent)",
  color: "inherit",
  cursor: "pointer",
  fontSize: 12,
};

/**
 * 全局登录结果 toast：订阅 `loginPoller` 全局 store，
 * 不依赖 SettingsDialog 是否打开。仅在 `succeeded` / `timeout` 时展示。
 */
export function LoginToast(props: LoginToastProps) {
  const t = useT();
  const snap = useSyncExternalStore(loginPoller.subscribe, loginPoller.getSnapshot);

  const dismiss = () => {
    loginPoller.dismiss();
    props.onDismiss?.();
  };

  if (snap.status === "succeeded") {
    const label = snap.label ?? snap.profileId ?? "";
    const onCloseTerminal = () => {
      const paneId = snap.paneId ?? "";
      if (props.onClosePane) props.onClosePane(paneId);
      else if (props.onCloseTerminal) props.onCloseTerminal(paneId);
      dismiss();
    };
    return (
      <div data-login-toast="succeeded" role="status" style={toastStyle}>
        <span>{t("login.succeeded", { label })}</span>
        <button
          type="button"
          data-login-toast-action="close-terminal"
          style={buttonStyle}
          onClick={onCloseTerminal}
        >
          {t("login.closeTerminal")}
        </button>
        <button
          type="button"
          data-login-toast-action="dismiss"
          aria-label={t("login.dismiss")}
          style={buttonStyle}
          onClick={dismiss}
        >
          {t("login.dismiss")}
        </button>
      </div>
    );
  }

  if (snap.status === "failed") {
    const errText =
      snap.error === "no_terminal_address" || !snap.error
        ? t("login.failedNoAddress")
        : snap.error;
    return (
      <div data-login-toast="failed" role="alert" style={toastStyle}>
        <span>{t("login.failed", { err: errText })}</span>
        <button
          type="button"
          data-login-toast-action="dismiss"
          aria-label={t("login.dismiss")}
          style={buttonStyle}
          onClick={dismiss}
        >
          {t("login.dismiss")}
        </button>
      </div>
    );
  }

  if (snap.status === "timeout") {
    return (
      <div data-login-toast="timeout" role="status" style={toastStyle}>
        <span>{t("login.timeout")}</span>
        <button
          type="button"
          data-login-toast-action="dismiss"
          aria-label={t("login.dismiss")}
          style={buttonStyle}
          onClick={dismiss}
        >
          {t("login.dismiss")}
        </button>
      </div>
    );
  }

  return null;
}

export default LoginToast;
