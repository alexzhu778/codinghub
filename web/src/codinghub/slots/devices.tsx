import "../../components/AccessGate.css";
import "../auth/auth.css";

import { type FormEvent, useCallback, useEffect, useRef, useState } from "react";

import { useT } from "../../lib/i18n.ts";
import { copyText, selectContents } from "../../lib/clipboard.ts";
import {
  changeAccountPassword,
  closePairingToken,
  errorTextFromBody,
  fetchAuthStatus,
  formatRemaining,
  generatePairingToken,
  remainingSecondsUntil,
  validatePasswordChange,
  type AuthDevice,
} from "../auth/api.ts";
import { CodingHubDeviceList } from "./device-list.tsx";
import { CodingHubModal } from "../ui/index.ts";

export function CodingHubPairingSheet({ open, onClose }: { open: boolean; onClose: () => void }) {
  const t = useT();
  const [devices, setDevices] = useState<AuthDevice[]>([]);
  const [currentDeviceId, setCurrentDeviceId] = useState<string | null>(null);
  const [tokenWindowOpen, setTokenWindowOpen] = useState(false);
  const [tokenExpiresAt, setTokenExpiresAt] = useState<string | null>(null);
  const [isDefaultPassword, setIsDefaultPassword] = useState(false);
  const [loading, setLoading] = useState(false);
  const [generatedToken, setGeneratedToken] = useState<string | null>(null);
  const [copied, setCopied] = useState(false);
  const [copyFailedManual, setCopyFailedManual] = useState(false);
  const tokenRef = useRef<HTMLSpanElement | null>(null);
  const [tokenMessage, setTokenMessage] = useState<string | null>(null);
  const [tokenError, setTokenError] = useState<string | null>(null);
  const [currentPassword, setCurrentPassword] = useState("");
  const [newPassword, setNewPassword] = useState("");
  const [confirmPassword, setConfirmPassword] = useState("");
  const [passwordMessage, setPasswordMessage] = useState<string | null>(null);
  const [passwordError, setPasswordError] = useState<string | null>(null);
  const [nowMs, setNowMs] = useState(() => Date.now());

  const refreshStatus = useCallback(async () => {
    setLoading(true);
    try {
      const status = await fetchAuthStatus();
      setDevices(Array.isArray(status.devices) ? status.devices : []);
      setCurrentDeviceId(typeof status.deviceId === "string" ? status.deviceId : null);
      setTokenWindowOpen(status.tokenWindowOpen === true);
      setTokenExpiresAt(typeof status.tokenExpiresAt === "string" ? status.tokenExpiresAt : null);
      setIsDefaultPassword(status.isDefaultPassword === true);
      setNowMs(Date.now());
    } catch {
      setTokenError(t("auth.error.requestFailed"));
    } finally {
      setLoading(false);
    }
  }, [t]);

  useEffect(() => {
    if (!open) return;
    setTokenMessage(null);
    setTokenError(null);
    setPasswordMessage(null);
    setPasswordError(null);
    setGeneratedToken(null);
    setCopied(false);
    setCopyFailedManual(false);
    void refreshStatus();
  }, [open, refreshStatus]);

  // 配对码倒计时：每秒刷新，到期归零后回到关闭态。
  useEffect(() => {
    if (!open || !tokenWindowOpen || !tokenExpiresAt) return;
    const timer = setInterval(() => setNowMs(Date.now()), 1000);
    return () => clearInterval(timer);
  }, [open, tokenWindowOpen, tokenExpiresAt]);

  const remaining = remainingSecondsUntil(tokenExpiresAt, nowMs);
  const windowOpenNow = tokenWindowOpen && remaining > 0;

  const copyGeneratedToken = async () => {
    if (generatedToken === null) return;
    let ok = false;
    try {
      ok = await copyText(generatedToken, tokenRef.current);
    } catch {
      ok = false;
    }
    if (ok) {
      setCopied(true);
      setCopyFailedManual(false);
    } else {
      if (tokenRef.current) {
        try {
          selectContents(tokenRef.current);
        } catch {
          // 无 DOM 选择环境时仅保留手动提示。
        }
      }
      setCopied(false);
      setCopyFailedManual(true);
    }
  };

  const handleGenerate = async () => {
    setTokenError(null);
    setTokenMessage(null);
    try {
      const result = await generatePairingToken();
      if (!result.ok) {
        setTokenError(errorTextFromBody(result.body, t("auth.error.verificationFailed")));
        return;
      }
      setGeneratedToken(typeof result.body.token === "string" ? result.body.token : null);
      setCopied(false);
      setCopyFailedManual(false);
      setTokenWindowOpen(true);
      setTokenExpiresAt(typeof result.body.expiresAt === "string" ? result.body.expiresAt : null);
      setNowMs(Date.now());
      setTokenMessage(t("auth.devices.generated"));
    } catch {
      setTokenError(t("auth.error.requestFailed"));
    }
  };

  const handleCloseChannel = async () => {
    setTokenError(null);
    try {
      const result = await closePairingToken();
      if (!result.ok) {
        setTokenError(errorTextFromBody(result.body, t("auth.error.verificationFailed")));
        return;
      }
      setTokenWindowOpen(false);
      setTokenExpiresAt(null);
      setGeneratedToken(null);
      setCopied(false);
      setTokenMessage(t("auth.devices.channelClosedMsg"));
    } catch {
      setTokenError(t("auth.error.requestFailed"));
    }
  };

  const submitPasswordChange = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    setPasswordError(null);
    setPasswordMessage(null);
    const problem = validatePasswordChange(currentPassword, newPassword, confirmPassword);
    if (problem !== null) {
      setPasswordError(t(problem));
      return;
    }
    try {
      const result = await changeAccountPassword(currentPassword, newPassword);
      if (!result.ok) {
        setPasswordError(errorTextFromBody(result.body, t("auth.error.verificationFailed")));
        return;
      }
      setCurrentPassword("");
      setNewPassword("");
      setConfirmPassword("");
      setIsDefaultPassword(result.body.isDefaultPassword === true);
      setPasswordMessage(t("auth.devices.passwordUpdated"));
    } catch {
      setPasswordError(t("auth.error.requestFailed"));
    }
  };

  if (!open) return null;

  return (
    <CodingHubModal
      open={open}
      onClose={onClose}
      ariaLabel={t("auth.devices.title")}
      className="ch-auth-sheet"
      backdropClassName="ch-auth-overlay"
      desktopMaxWidth="560px"
    >
        <div className="ch-auth-sheet-head">
          <h2 className="ch-auth-sheet-title">{t("auth.devices.title")}</h2>
          <button type="button" className="access-gate-submit" onClick={onClose}>{t("auth.devices.close")}</button>
        </div>

        <div>
          <h3 className="ch-auth-section-title">{t("auth.devices.pairingTitle")}</h3>
          <p className="ch-auth-window" role="status">
            {windowOpenNow
              ? t("auth.devices.pairingOpen", { time: formatRemaining(remaining) })
              : t("auth.devices.pairingClosed")}
          </p>
          {generatedToken !== null && (
            <div className="ch-auth-token-box">
              <span ref={tokenRef}>{generatedToken}</span>
              <button type="button" onClick={() => void copyGeneratedToken()}>{t("auth.devices.copy")}</button>
              {copied && <span>{t("auth.devices.copied")}</span>}
              {copyFailedManual && (
                <span role="status" data-copy-manual="1">{t("auth.devices.copyFailedManual")}</span>
              )}
            </div>
          )}
          <div className="ch-auth-actions">
            <button type="button" className="access-gate-submit" onClick={() => void handleGenerate()}>
              {t("auth.devices.generate")}
            </button>
            {windowOpenNow && (
              <button type="button" onClick={() => void handleCloseChannel()}>
                {t("auth.devices.closeChannel")}
              </button>
            )}
          </div>
          {tokenMessage !== null && <p className="ch-auth-ok" role="status">{tokenMessage}</p>}
          {tokenError !== null && <p className="access-gate-error" role="alert">{tokenError}</p>}
          {loading && <p className="ch-auth-window" role="status">{t("auth.devices.loading")}</p>}
        </div>

        <CodingHubDeviceList
          devices={devices}
          currentDeviceId={currentDeviceId}
          loading={loading}
          onDevicesChange={setDevices}
          onError={setTokenError}
          variant="embedded"
        />

        <div>
          <h3 className="ch-auth-section-title">{t("auth.devices.passwordTitle")}</h3>
          {isDefaultPassword && (
            <p className="ch-auth-hint" role="alert">{t("auth.devices.defaultPasswordWarning")}</p>
          )}
          <form onSubmit={(event) => void submitPasswordChange(event)}>
            <label className="access-gate-label ch-auth-field" htmlFor="ch-devices-current-password">{t("auth.devices.currentPassword")}</label>
            <input
              id="ch-devices-current-password"
              name="currentPassword"
              type="password"
              className="access-gate-input"
              autoComplete="current-password"
              value={currentPassword}
              onChange={(event) => setCurrentPassword(event.target.value)}
            />
            <label className="access-gate-label ch-auth-field" htmlFor="ch-devices-new-password">{t("auth.devices.newPassword")}</label>
            <input
              id="ch-devices-new-password"
              name="newPassword"
              type="password"
              className="access-gate-input"
              autoComplete="new-password"
              value={newPassword}
              onChange={(event) => setNewPassword(event.target.value)}
            />
            <label className="access-gate-label ch-auth-field" htmlFor="ch-devices-confirm-password">{t("auth.devices.confirmNewPassword")}</label>
            <input
              id="ch-devices-confirm-password"
              name="confirmNewPassword"
              type="password"
              className="access-gate-input"
              autoComplete="new-password"
              value={confirmPassword}
              onChange={(event) => setConfirmPassword(event.target.value)}
            />
            <button type="submit" className="access-gate-submit">
              {t("auth.devices.changePasswordSubmit")}
            </button>
          </form>
          {passwordMessage !== null && <p className="ch-auth-ok" role="status">{passwordMessage}</p>}
          {passwordError !== null && <p className="access-gate-error" role="alert">{passwordError}</p>}
        </div>
    </CodingHubModal>
  );
}
