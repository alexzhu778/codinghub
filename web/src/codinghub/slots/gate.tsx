import "../../components/AccessGate.css";
import "../auth/auth.css";

import { type FormEvent, useCallback, useEffect, useState } from "react";

import { useT } from "../../lib/i18n.ts";
import {
  codeFromBody,
  completeBootstrapPassword,
  errorTextFromBody,
  fetchAuthStatus,
  formatRemaining,
  loginWithPasswordGate,
  remainingSecondsUntil,
  validateBootstrapPasswords,
  verifyPairingToken,
  type AuthStatus,
} from "../auth/api.ts";
import markUrl from "../brand/mark.svg";
import { scrollFocusedIntoView } from "../ui/index.ts";

type GateStep = "loading" | "password" | "bootstrap" | "token";

export function CodingHubGate({ onUnlocked }: { onUnlocked: () => void }) {
  const t = useT();
  const [step, setStep] = useState<GateStep>("loading");
  const [username, setUsername] = useState("admin");
  const [password, setPassword] = useState("");
  const [newPassword, setNewPassword] = useState("");
  const [confirmPassword, setConfirmPassword] = useState("");
  const [bootstrapLabel, setBootstrapLabel] = useState("");
  const [pairingToken, setPairingToken] = useState("");
  const [tokenLabel, setTokenLabel] = useState("");
  const [firstBootstrapAvailable, setFirstBootstrapAvailable] = useState(false);
  const [tokenWindowOpen, setTokenWindowOpen] = useState(false);
  const [tokenExpiresAt, setTokenExpiresAt] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [submitting, setSubmitting] = useState(false);
  const [nowMs, setNowMs] = useState(() => Date.now());

  const applyTokenWindow = useCallback((open: boolean, expiresAt: string | null | undefined) => {
    setTokenWindowOpen(open);
    setTokenExpiresAt(expiresAt ?? null);
  }, []);

  const applyStatus = useCallback(
    (status: AuthStatus): boolean => {
      if (status.authenticated === true) {
        onUnlocked();
        return true;
      }
      setFirstBootstrapAvailable(status.firstBootstrapAvailable === true);
      if (status.bootstrapPasswordChangeRequired === true) {
        setStep("bootstrap");
        return true;
      }
      if (status.passwordStepPassed === true) {
        applyTokenWindow(status.tokenWindowOpen === true, status.tokenExpiresAt ?? null);
        setStep("token");
        return true;
      }
      setStep("password");
      return true;
    },
    [applyTokenWindow, onUnlocked],
  );

  const refreshStatus = useCallback(async () => {
    try {
      const status = await fetchAuthStatus();
      applyStatus(status);
    } catch {
      setStep((current) => (current === "loading" ? "password" : current));
    }
  }, [applyStatus]);

  useEffect(() => {
    void refreshStatus();
  }, [refreshStatus]);

  // 配对码倒计时：每秒刷新一次，基于服务端下发的到期时间实时推算剩余。
  useEffect(() => {
    if (step !== "token" || !tokenWindowOpen || !tokenExpiresAt) return;
    const timer = setInterval(() => setNowMs(Date.now()), 1000);
    return () => clearInterval(timer);
  }, [step, tokenWindowOpen, tokenExpiresAt]);

  const remaining = remainingSecondsUntil(tokenExpiresAt, nowMs);
  const windowOpenNow = tokenWindowOpen && remaining > 0;

  const submitPasswordStep = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (submitting) return;
    setSubmitting(true);
    setError(null);
    try {
      const result = await loginWithPasswordGate(username.trim(), password);
      if (!result.ok) {
        setError(errorTextFromBody(result.body, t("auth.error.verificationFailed")));
        return;
      }
      if (result.body.step === "done" && result.body.whitelisted === true) {
        setPassword("");
        onUnlocked();
        return;
      }
      if (result.body.step === "bootstrap_change_password_required") {
        setFirstBootstrapAvailable(true);
        setPassword("");
        setStep("bootstrap");
        return;
      }
      applyTokenWindow(
        result.body.tokenWindowOpen === true,
        typeof result.body.tokenExpiresAt === "string" ? result.body.tokenExpiresAt : null,
      );
      setNowMs(Date.now());
      setStep("token");
    } catch {
      setError(t("auth.error.requestFailed"));
    } finally {
      setSubmitting(false);
    }
  };

  const submitBootstrapStep = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (submitting) return;
    const problem = validateBootstrapPasswords(newPassword, confirmPassword);
    if (problem !== null) {
      setError(t(problem));
      return;
    }
    setSubmitting(true);
    setError(null);
    try {
      const result = await completeBootstrapPassword(newPassword, bootstrapLabel.trim());
      if (!result.ok) {
        setError(errorTextFromBody(result.body, t("auth.error.verificationFailed")));
        const code = codeFromBody(result.body);
        if (code === "password_step_required") {
          setStep("password");
        } else if (code === "bootstrap_already_claimed") {
          await refreshStatus();
        }
        return;
      }
      setPassword("");
      setPairingToken("");
      setNewPassword("");
      setConfirmPassword("");
      onUnlocked();
    } catch {
      setError(t("auth.error.requestFailed"));
    } finally {
      setSubmitting(false);
    }
  };

  const submitTokenStep = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (submitting) return;
    setSubmitting(true);
    setError(null);
    try {
      const result = await verifyPairingToken(pairingToken.trim(), tokenLabel.trim());
      if (!result.ok) {
        setError(errorTextFromBody(result.body, t("auth.error.verificationFailed")));
        if (codeFromBody(result.body) === "password_step_required") {
          setStep("password");
        }
        return;
      }
      setPassword("");
      setPairingToken("");
      onUnlocked();
    } catch {
      setError(t("auth.error.requestFailed"));
    } finally {
      setSubmitting(false);
    }
  };

  if (step === "loading") {
    return (
      <main
        className="access-gate-screen"
        onFocus={(event) => scrollFocusedIntoView(event.currentTarget, event.target)}
      >
        <div className="access-gate">
          <img src={markUrl} alt="" width="44" height="44" className="access-gate-mark" />
          <h1 className="access-gate-title">{t("auth.gate.title")}</h1>
        </div>
      </main>
    );
  }

  return (
    <main
      className="access-gate-screen"
      onFocus={(event) => scrollFocusedIntoView(event.currentTarget, event.target)}
    >
      <div className="access-gate" data-testid="codinghub-gate">
        <img src={markUrl} alt="" width="44" height="44" className="access-gate-mark" />

        {step === "password" && (
          <>
            <h1 className="access-gate-title">{t("auth.gate.title")}</h1>
            {firstBootstrapAvailable && (
              <p className="ch-auth-hint" role="status">{t("auth.gate.firstBootstrapHint")}</p>
            )}
            <form onSubmit={(event) => void submitPasswordStep(event)}>
              <label className="access-gate-label" htmlFor="ch-gate-username">{t("auth.gate.username")}</label>
              <input
                id="ch-gate-username"
                name="username"
                className="access-gate-input"
                autoComplete="username"
                value={username}
                onChange={(event) => setUsername(event.target.value)}
              />
              <label className="access-gate-label" htmlFor="ch-gate-password">{t("auth.gate.password")}</label>
              <input
                id="ch-gate-password"
                name="password"
                type="password"
                className="access-gate-input"
                autoComplete="current-password"
                value={password}
                onChange={(event) => setPassword(event.target.value)}
              />
              <button type="submit" className="access-gate-submit" disabled={submitting}>
                {t(submitting ? "auth.gate.signingIn" : "auth.gate.signIn")}
              </button>
            </form>
          </>
        )}

        {step === "bootstrap" && (
          <>
            <h1 className="access-gate-title">{t("auth.gate.bootstrapTitle")}</h1>
            <p className="access-gate-copy">{t("auth.gate.bootstrapCopy")}</p>
            <form onSubmit={(event) => void submitBootstrapStep(event)}>
              <label className="access-gate-label" htmlFor="ch-gate-new-password">{t("auth.gate.newPassword")}</label>
              <input
                id="ch-gate-new-password"
                name="newPassword"
                type="password"
                className="access-gate-input"
                autoComplete="new-password"
                value={newPassword}
                onChange={(event) => setNewPassword(event.target.value)}
              />
              <label className="access-gate-label" htmlFor="ch-gate-confirm-password">{t("auth.gate.confirmNewPassword")}</label>
              <input
                id="ch-gate-confirm-password"
                name="confirmNewPassword"
                type="password"
                className="access-gate-input"
                autoComplete="new-password"
                value={confirmPassword}
                onChange={(event) => setConfirmPassword(event.target.value)}
              />
              <label className="access-gate-label" htmlFor="ch-gate-bootstrap-label">{t("auth.gate.deviceLabel")}</label>
              <input
                id="ch-gate-bootstrap-label"
                name="label"
                className="access-gate-input"
                value={bootstrapLabel}
                onChange={(event) => setBootstrapLabel(event.target.value)}
              />
              <button type="submit" className="access-gate-submit" disabled={submitting}>
                {t("auth.gate.savePassword")}
              </button>
            </form>
          </>
        )}

        {step === "token" && (
          <>
            <h1 className="access-gate-title">{t("auth.gate.tokenTitle")}</h1>
            <p className="access-gate-copy">{t("auth.gate.tokenCopy")}</p>
            <p className="ch-auth-window" role="status">
              {windowOpenNow
                ? t("auth.gate.tokenWindowOpen", { time: formatRemaining(remaining) })
                : t("auth.gate.tokenWindowClosed")}
            </p>
            <form onSubmit={(event) => void submitTokenStep(event)}>
              <label className="access-gate-label" htmlFor="ch-gate-token">{t("auth.gate.token")}</label>
              <input
                id="ch-gate-token"
                name="token"
                className="access-gate-input"
                autoComplete="one-time-code"
                value={pairingToken}
                onChange={(event) => setPairingToken(event.target.value)}
              />
              <label className="access-gate-label" htmlFor="ch-gate-token-label">{t("auth.gate.deviceLabel")}</label>
              <input
                id="ch-gate-token-label"
                name="label"
                className="access-gate-input"
                value={tokenLabel}
                onChange={(event) => setTokenLabel(event.target.value)}
              />
              <button type="submit" className="access-gate-submit" disabled={submitting}>
                {t(submitting ? "auth.gate.verifying" : "auth.gate.verifyToken")}
              </button>
            </form>
          </>
        )}

        {error !== null && (
          <p className="access-gate-error" role="alert">{error}</p>
        )}
      </div>
    </main>
  );
}
