import "../auth/auth.css";

import { useCallback, useEffect, useState } from "react";

import { useT } from "../../lib/i18n.ts";
import {
  devicesFromBody,
  errorTextFromBody,
  fetchAuthStatus,
  revokeAllowlistedDevice,
  type AuthDevice,
} from "../auth/api.ts";

export interface CodingHubDeviceListProps {
  /** 受控设备列表（传入时由父组件管理，不主动发状态请求）。 */
  devices?: AuthDevice[];
  /** 当前浏览器对应的设备 ID，用于标记「本机」并触发吊销二次确认。 */
  currentDeviceId?: string | null;
  /** 外部加载态（仅受控模式使用）。 */
  loading?: boolean;
  /** 自拉模式刷新令牌：变化时重新拉取 `/_portal/api/auth/status`。 */
  refreshKey?: number;
  /** 吊销成功后的设备列表回调。 */
  onDevicesChange?: (devices: AuthDevice[]) => void;
  /** 错误上报回调（未传时在组件内部就地展示）。 */
  onError?: (message: string) => void;
  /** 展示变体：设置页区块（section）或弹窗内嵌（embedded）。 */
  variant?: "section" | "embedded";
}

export function CodingHubDeviceList({
  devices: controlledDevices,
  currentDeviceId: controlledDeviceId,
  loading: controlledLoading,
  refreshKey = 0,
  onDevicesChange,
  onError,
  variant = "section",
}: CodingHubDeviceListProps) {
  const t = useT();
  const isControlled = controlledDevices !== undefined;
  const [internalDevices, setInternalDevices] = useState<AuthDevice[]>([]);
  const [internalDeviceId, setInternalDeviceId] = useState<string | null>(null);
  const [internalLoading, setInternalLoading] = useState(!isControlled);
  const [internalError, setInternalError] = useState<string | null>(null);
  const [confirmingId, setConfirmingId] = useState<string | null>(null);
  const [revokingId, setRevokingId] = useState<string | null>(null);

  const reportError = useCallback(
    (message: string) => {
      if (onError) onError(message);
      else setInternalError(message);
    },
    [onError],
  );

  const loadSelf = useCallback(async () => {
    setInternalLoading(true);
    setInternalError(null);
    try {
      const status = await fetchAuthStatus();
      setInternalDevices(Array.isArray(status.devices) ? status.devices : []);
      setInternalDeviceId(typeof status.deviceId === "string" ? status.deviceId : null);
    } catch {
      reportError(t("auth.error.requestFailed"));
    } finally {
      setInternalLoading(false);
    }
  }, [reportError, t]);

  useEffect(() => {
    if (isControlled) return;
    void loadSelf();
  }, [isControlled, loadSelf, refreshKey]);

  const devices = isControlled ? controlledDevices : internalDevices;
  const currentDeviceId = isControlled ? (controlledDeviceId ?? null) : internalDeviceId;
  const loading = isControlled ? (controlledLoading ?? false) : internalLoading;

  const executeRevoke = async (id: string) => {
    setRevokingId(id);
    if (!onError) setInternalError(null);
    try {
      const result = await revokeAllowlistedDevice(id);
      if (!result.ok) {
        reportError(errorTextFromBody(result.body, t("auth.error.verificationFailed")));
        return;
      }
      setConfirmingId(null);
      const updated = devicesFromBody(result.body);
      if (updated !== null) {
        if (isControlled) onDevicesChange?.(updated);
        else setInternalDevices(updated);
      } else if (!isControlled) {
        await loadSelf();
      } else {
        onDevicesChange?.(devices.filter((item) => item.id !== id));
      }
    } catch {
      reportError(t("auth.error.requestFailed"));
    } finally {
      setRevokingId(null);
    }
  };

  const handleRevokeClick = (device: AuthDevice, isCurrent: boolean) => {
    if (isCurrent) {
      setConfirmingId(device.id);
      return;
    }
    setConfirmingId(null);
    void executeRevoke(device.id);
  };

  return (
    <div
      className={variant === "section" ? "ch-auth-device-section" : "ch-auth-device-embedded"}
      data-codinghub-device-list="1"
    >
      <h3 className="ch-auth-section-title">{t("auth.devices.listTitle")}</h3>
      {loading && devices.length === 0 ? (
        <p className="ch-auth-window" role="status">{t("auth.devices.loading")}</p>
      ) : devices.length === 0 ? (
        <p className="access-gate-copy">{t("auth.devices.empty")}</p>
      ) : (
        devices.map((device) => {
          const isCurrent = currentDeviceId !== null && device.id === currentDeviceId;
          const confirming = confirmingId === device.id;
          const busy = revokingId === device.id;
          return (
            <div className="ch-auth-device-row" key={device.id} data-device-id={device.id}>
              <div className="ch-auth-device-info">
                <div className="ch-auth-device-head">
                  <strong>{device.label}</strong>
                  {isCurrent && (
                    <span className="ch-auth-device-badge" data-current-device="1">
                      {t("auth.devices.thisDevice")}
                    </span>
                  )}
                </div>
                <div className="ch-auth-device-details">
                  <span className="ch-auth-device-meta">{device.source}</span>{" "}
                  <span className="ch-auth-device-meta">{device.role}</span>
                  {device.created_at ? (
                    <span className="ch-auth-device-meta"> {t("auth.devices.addedAt", { time: device.created_at })}</span>
                  ) : null}
                  {device.last_seen_at ? (
                    <span className="ch-auth-device-meta"> {t("auth.devices.lastSeen", { time: device.last_seen_at })}</span>
                  ) : null}
                </div>
                {confirming && (
                  <p className="ch-auth-confirm-note" role="alert">
                    {t("auth.devices.revokeCurrentConfirm")}
                  </p>
                )}
              </div>
              <div className="ch-auth-device-actions">
                {confirming ? (
                  <>
                    <button
                      type="button"
                      className="ch-auth-btn-danger"
                      disabled={busy}
                      onClick={() => void executeRevoke(device.id)}
                    >
                      {t("auth.devices.confirmRevoke")}
                    </button>
                    <button
                      type="button"
                      disabled={busy}
                      onClick={() => setConfirmingId(null)}
                    >
                      {t("auth.devices.cancel")}
                    </button>
                  </>
                ) : (
                  <button
                    type="button"
                    disabled={busy}
                    onClick={() => handleRevokeClick(device, isCurrent)}
                  >
                    {t("auth.devices.revoke")}
                  </button>
                )}
              </div>
            </div>
          );
        })
      )}
      {!onError && internalError !== null && (
        <p className="access-gate-error" role="alert">{internalError}</p>
      )}
    </div>
  );
}
