import { useCallback, useEffect, useRef, useState } from "react";
import "./github.css";

import { useT } from "../../../lib/i18n.ts";
import { copyText } from "../../../lib/clipboard.ts";
import { AccountRow, ActionButton, SettingsSection, type AccountBadge } from "../ui/index.ts";
import { CodingHubModal } from "../../ui/index.ts";
import {
  activateGitHubAccount,
  cancelGitHubDeviceFlow,
  createGitHubAccount,
  deleteGitHubAccount,
  getGitHubDeviceFlowStatus,
  listGitHubAccounts,
  startGitHubDeviceFlow,
  updateGitHubAccount,
  verifyGitHubAccount,
  type CreateGitHubPatInput,
  type GitHubAccountSummary,
  type GitHubDeviceStartResponse,
  type StartGitHubDeviceFlowInput,
  type UpdateGitHubAccountInput,
} from "./api.ts";

export interface CodingHubGitHubPageProps {
  watching: boolean;
}

type AddTab = "device" | "pat";

type BusyAction = "activate" | "verify";

function formatLocalTimestamp(raw: string | null): string {
  if (raw === null || raw.trim() === "") return "";
  const date = new Date(raw.trim());
  if (Number.isNaN(date.getTime())) return raw.trim();
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())} ${pad(date.getHours())}:${pad(date.getMinutes())}`;
}

function authKindLabel(t: ReturnType<typeof useT>, authKind: string): string {
  if (authKind === "device_flow") return t("github.authDeviceFlow");
  if (authKind === "pat") return t("github.authPat");
  return authKind;
}

/** 后端状态归一：completed 为准，authorized 为兼容别名；拒绝类统一 failed。 */
function isDeviceSuccess(status: string): boolean {
  return status === "completed" || status === "authorized";
}

function isDeviceDenied(status: string): boolean {
  return status === "failed" || status === "access_denied" || status === "denied";
}

export function CodingHubGitHubPage(props: CodingHubGitHubPageProps) {
  const t = useT();
  const watching = props.watching;

  const [accounts, setAccounts] = useState<GitHubAccountSummary[]>([]);
  const [loading, setLoading] = useState(true);
  const [message, setMessage] = useState<string | null>(null);
  const [errorMessage, setErrorMessage] = useState<string | null>(null);

  // 新增弹窗（设备码 / PAT 双标签共用 label 与 Git 署名）
  const [addOpen, setAddOpen] = useState(false);
  const [addTab, setAddTab] = useState<AddTab>("device");
  const [addLabel, setAddLabel] = useState("");
  const [addToken, setAddToken] = useState("");
  const [addGitUserName, setAddGitUserName] = useState("");
  const [addGitUserEmail, setAddGitUserEmail] = useState("");
  const [formError, setFormError] = useState<string | null>(null);
  const [creating, setCreating] = useState(false);

  // 设备码等待态
  const [deviceSession, setDeviceSessionState] = useState<GitHubDeviceStartResponse | null>(null);
  const [copied, setCopied] = useState(false);
  const [copyError, setCopyError] = useState<string | null>(null);
  const deviceSessionRef = useRef<GitHubDeviceStartResponse | null>(null);
  const userCodeRef = useRef<HTMLSpanElement | null>(null);
  const copyTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  // 编辑弹窗
  const [editing, setEditing] = useState<GitHubAccountSummary | null>(null);
  const [editLabel, setEditLabel] = useState("");
  const [editGitUserName, setEditGitUserName] = useState("");
  const [editGitUserEmail, setEditGitUserEmail] = useState("");
  const [editToken, setEditToken] = useState("");
  const [editError, setEditError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);

  // 删除确认
  const [deleteTarget, setDeleteTarget] = useState<GitHubAccountSummary | null>(null);
  const [deleteError, setDeleteError] = useState<string | null>(null);
  const [deleting, setDeleting] = useState(false);

  const [busy, setBusy] = useState<{ id: string; action: BusyAction } | null>(null);

  const setDeviceSession = useCallback((session: GitHubDeviceStartResponse | null) => {
    deviceSessionRef.current = session;
    setDeviceSessionState(session);
    if (session === null) {
      setCopied(false);
      setCopyError(null);
      if (copyTimerRef.current !== null) {
        clearTimeout(copyTimerRef.current);
        copyTimerRef.current = null;
      }
    }
  }, []);

  const load = useCallback(async () => {
    try {
      const result = await listGitHubAccounts();
      if (!result.ok) {
        setErrorMessage(t("github.loadFailed", { err: result.error ?? `HTTP ${result.status}` }));
        return;
      }
      setAccounts(result.body);
    } catch (err) {
      setErrorMessage(
        t("github.loadFailed", { err: err instanceof Error ? err.message : String(err) }),
      );
    } finally {
      setLoading(false);
    }
  }, [t]);

  const loadRef = useRef(load);
  loadRef.current = load;

  useEffect(() => {
    void load();
  }, [load]);

  // 设备码轮询：受控递归 setTimeout（按后端 interval 秒）；弹窗关闭 / 会话终结 /
  // 组件卸载时 effect cleanup 立即 clearTimeout。手动取消与关闭走 cancelDeviceFlow，
  // 组件卸载再由下方空依赖 effect 兜底取消（ref 镜像当前会话）。
  useEffect(() => {
    if (!deviceSession) return;
    let cancelled = false;
    let timer: ReturnType<typeof setTimeout> | null = null;
    const sessionId = deviceSession.sessionId;
    const delayMs = Math.max(1, deviceSession.interval || 1) * 1000;
    const poll = async () => {
      try {
        const result = await getGitHubDeviceFlowStatus(sessionId);
        if (cancelled) return;
        if (!result.ok) {
          setFormError(result.error ?? t("github.device.pollFailed"));
          setDeviceSession(null);
          return;
        }
        const status = result.body.status;
        if (isDeviceSuccess(status)) {
          setDeviceSession(null);
          setAddOpen(false);
          resetAddForm();
          setMessage(
            result.body.account
              ? t("github.device.authorizedMsg", { login: result.body.account.login })
              : t("github.device.authorizedPlain"),
          );
          void loadRef.current();
          return;
        }
        if (status === "expired") {
          setFormError(result.body.error ?? t("github.device.expiredDefault"));
          setDeviceSession(null);
          return;
        }
        if (isDeviceDenied(status)) {
          setFormError(result.body.error ?? t("github.device.deniedDefault"));
          setDeviceSession(null);
          return;
        }
        // pending：按 interval 续期下一轮
        timer = setTimeout(() => {
          void poll();
        }, delayMs);
      } catch (err) {
        if (cancelled) return;
        setFormError(
          err instanceof Error && err.message !== "" ? err.message : t("github.device.pollFailed"),
        );
        setDeviceSession(null);
      }
    };
    timer = setTimeout(() => {
      void poll();
    }, delayMs);
    return () => {
      cancelled = true;
      if (timer !== null) clearTimeout(timer);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [deviceSession, t, setDeviceSession]);

  // 组件卸载时若仍有等待中的设备码会话，取消并停轮询（timer 由轮询 effect cleanup 清理）。
  useEffect(() => {
    return () => {
      const session = deviceSessionRef.current;
      if (session !== null) {
        deviceSessionRef.current = null;
        void cancelGitHubDeviceFlow(session.sessionId).catch(() => {
          // 会话可能已由后端过期清理；取消失败静默。
        });
      }
      if (copyTimerRef.current !== null) clearTimeout(copyTimerRef.current);
    };
  }, []);

  const resetAddForm = useCallback(() => {
    setAddTab("device");
    setAddLabel("");
    setAddToken("");
    setAddGitUserName("");
    setAddGitUserEmail("");
    setFormError(null);
    setCreating(false);
    setDeviceSession(null);
  }, [setDeviceSession]);

  const cancelDeviceFlow = useCallback(() => {
    const session = deviceSessionRef.current;
    setDeviceSession(null);
    if (session !== null) {
      void cancelGitHubDeviceFlow(session.sessionId).catch(() => {
        // 会话可能已由后端过期清理；取消失败静默。
      });
    }
  }, [setDeviceSession]);

  const closeAddModal = useCallback(() => {
    cancelDeviceFlow();
    setAddOpen(false);
    resetAddForm();
  }, [cancelDeviceFlow, resetAddForm]);

  /** 手动取消：取消会话、停止轮询、关闭弹窗，并给出已取消提示（可重新发起）。 */
  const handleCancelDevice = () => {
    if (watching) return;
    cancelDeviceFlow();
    setAddOpen(false);
    resetAddForm();
    setMessage(t("github.device.cancelledMsg"));
  };

  const openAddModal = () => {
    if (watching || creating) return;
    resetAddForm();
    setAddOpen(true);
  };

  const optionalText = (value: string): string | undefined => {
    const trimmed = value.trim();
    return trimmed === "" ? undefined : trimmed;
  };

  const handleStartDeviceFlow = async () => {
    if (watching || creating) return;
    setFormError(null);
    setCreating(true);
    try {
      const input: StartGitHubDeviceFlowInput = {};
      const label = optionalText(addLabel);
      if (label !== undefined) input.label = label;
      const gitUserName = optionalText(addGitUserName);
      if (gitUserName !== undefined) input.gitUserName = gitUserName;
      const gitUserEmail = optionalText(addGitUserEmail);
      if (gitUserEmail !== undefined) input.gitUserEmail = gitUserEmail;
      const result = await startGitHubDeviceFlow(input);
      if (!result.ok || result.body === null) {
        setFormError(
          t("github.device.startFailed", { err: result.error ?? `HTTP ${result.status}` }),
        );
        return;
      }
      setDeviceSession(result.body);
    } catch (err) {
      setFormError(
        t("github.device.startFailed", {
          err: err instanceof Error ? err.message : String(err),
        }),
      );
    } finally {
      setCreating(false);
    }
  };

  const handleCreatePat = async () => {
    if (watching || creating) return;
    const token = addToken.trim();
    if (token === "") {
      setFormError(t("github.pat.tokenRequired"));
      return;
    }
    setFormError(null);
    setCreating(true);
    try {
      const input: CreateGitHubPatInput = { token };
      const label = optionalText(addLabel);
      if (label !== undefined) input.label = label;
      const gitUserName = optionalText(addGitUserName);
      if (gitUserName !== undefined) input.gitUserName = gitUserName;
      const gitUserEmail = optionalText(addGitUserEmail);
      if (gitUserEmail !== undefined) input.gitUserEmail = gitUserEmail;
      // 取出请求内容后立即清空令牌框：失败（HTTP/网络异常）也绝不残留明文令牌；
      // 其余字段（label/Git 署名）与错误提示保留在失败分支不变。
      setAddToken("");
      const result = await createGitHubAccount(input);
      if (!result.ok) {
        setFormError(
          t("github.pat.createFailed", { err: result.error ?? `HTTP ${result.status}` }),
        );
        return;
      }
      setAddOpen(false);
      resetAddForm();
      setMessage(
        result.body
          ? t("github.pat.createdMsg", { login: result.body.login })
          : t("github.pat.createdPlain"),
      );
      await loadRef.current();
    } catch (err) {
      setFormError(
        t("github.pat.createFailed", {
          err: err instanceof Error ? err.message : String(err),
        }),
      );
    } finally {
      setCreating(false);
    }
  };

  const handleCopyUserCode = async (userCode: string) => {
    let ok = false;
    try {
      ok = await copyText(userCode, userCodeRef.current);
    } catch {
      ok = false;
    }
    if (ok) {
      setCopied(true);
      setCopyError(null);
      if (copyTimerRef.current !== null) clearTimeout(copyTimerRef.current);
      copyTimerRef.current = setTimeout(() => setCopied(false), 2000);
    } else {
      setCopied(false);
      setCopyError(t("github.device.copyFailed"));
    }
  };

  const handleActivate = async (account: GitHubAccountSummary) => {
    if (watching || busy) return;
    setBusy({ id: account.id, action: "activate" });
    setMessage(null);
    setErrorMessage(null);
    try {
      const result = await activateGitHubAccount(account.id);
      if (!result.ok) {
        setErrorMessage(
          t("github.activateFailed", { err: result.error ?? `HTTP ${result.status}` }),
        );
        return;
      }
      setMessage(t("github.activatedMsg", { login: account.login }));
      await loadRef.current();
    } catch (err) {
      setErrorMessage(
        t("github.activateFailed", {
          err: err instanceof Error ? err.message : String(err),
        }),
      );
    } finally {
      setBusy(null);
    }
  };

  const handleVerify = async (account: GitHubAccountSummary) => {
    if (watching || busy) return;
    setBusy({ id: account.id, action: "verify" });
    setMessage(null);
    setErrorMessage(null);
    try {
      const result = await verifyGitHubAccount(account.id);
      if (!result.ok) {
        setErrorMessage(
          t("github.verifyFailed", { err: result.error ?? `HTTP ${result.status}` }),
        );
      } else if (result.body?.lastError) {
        // 后端验活失败以 HTTP 200 + lastError 落库，绝不误报成功。
        setErrorMessage(t("github.verifyFailed", { err: result.body.lastError }));
      } else {
        setMessage(t("github.verifiedMsg", { login: account.login }));
      }
      await loadRef.current();
    } catch (err) {
      setErrorMessage(
        t("github.verifyFailed", {
          err: err instanceof Error ? err.message : String(err),
        }),
      );
    } finally {
      setBusy(null);
    }
  };

  const openEdit = (account: GitHubAccountSummary) => {
    if (watching || busy) return;
    setEditing(account);
    setEditLabel(account.label);
    setEditGitUserName(account.gitUserName ?? "");
    setEditGitUserEmail(account.gitUserEmail ?? "");
    setEditToken("");
    setEditError(null);
  };

  const closeEdit = () => {
    setEditing(null);
    setEditToken("");
    setEditError(null);
  };

  const handleSaveEdit = async () => {
    if (watching || saving || !editing) return;
    setSaving(true);
    setEditError(null);
    setMessage(null);
    setErrorMessage(null);
    try {
      const input: UpdateGitHubAccountInput = {
        label: editLabel.trim(),
        gitUserName: editGitUserName.trim(),
        gitUserEmail: editGitUserEmail.trim(),
        ...(editToken.trim() !== "" ? { token: editToken.trim() } : {}),
      };
      // 取出请求内容后立即清空换令牌框：失败（HTTP/网络异常）也绝不残留明文令牌；
      // 失败分支保留 label/Git 署名、保持弹窗打开并显示错误提示。
      setEditToken("");
      const result = await updateGitHubAccount(editing.id, input);
      if (!result.ok) {
        setEditError(
          t("github.updateFailed", { err: result.error ?? `HTTP ${result.status}` }),
        );
        return;
      }
      const login = editing.login;
      setEditing(null);
      setMessage(t("github.updatedMsg", { login }));
      await loadRef.current();
    } catch (err) {
      setEditError(
        t("github.updateFailed", {
          err: err instanceof Error ? err.message : String(err),
        }),
      );
    } finally {
      setSaving(false);
    }
  };

  const openDelete = (account: GitHubAccountSummary) => {
    if (watching) return;
    setDeleteError(null);
    setDeleteTarget(account);
  };

  const handleDelete = async () => {
    if (watching || deleting || !deleteTarget) return;
    setDeleting(true);
    setDeleteError(null);
    const target = deleteTarget;
    try {
      const result = await deleteGitHubAccount(target.id);
      if (!result.ok) {
        setDeleteError(
          t("github.deleteFailed", { err: result.error ?? `HTTP ${result.status}` }),
        );
        return;
      }
      setDeleteTarget(null);
      setMessage(
        target.isActive ? t("github.deletedActiveMsg") : t("github.deletedMsg", { login: target.login }),
      );
      await loadRef.current();
    } catch (err) {
      setDeleteError(
        t("github.deleteFailed", {
          err: err instanceof Error ? err.message : String(err),
        }),
      );
    } finally {
      setDeleting(false);
    }
  };

  return (
    <section data-ch-github-page="1" aria-label={t("github.title")}>
      <SettingsSection
        title={t("github.title")}
        description={t("github.description")}
        dataSection="github-accounts"
        actions={
          <>
            <ActionButton
              data-github-action="refresh"
              disabled={loading}
              onClick={() => void loadRef.current()}
            >
              {loading ? t("github.loading") : t("github.refresh")}
            </ActionButton>
            <ActionButton
              variant="primary"
              data-github-action="add"
              disabled={watching || creating}
              onClick={openAddModal}
            >
              {t("github.add")}
            </ActionButton>
          </>
        }
      >
        {watching && (
          <p role="status" data-github-readonly="1">
            {t("github.readonlyHint")}
          </p>
        )}
        {message !== null && (
          <p role="status" data-github-message="1">
            {message}
          </p>
        )}
        {errorMessage !== null && (
          <p role="alert" data-github-error="1">
            {errorMessage}
          </p>
        )}

        {loading && accounts.length === 0 ? (
          <p>{t("github.loading")}</p>
        ) : accounts.length === 0 ? (
          <div>
            <p>{t("github.empty")}</p>
            <ActionButton
              variant="primary"
              data-github-action="add-empty"
              disabled={watching || creating}
              onClick={openAddModal}
            >
              {t("github.add")}
            </ActionButton>
          </div>
        ) : (
          accounts.map((account) => {
            const badges: AccountBadge[] = [
              { label: authKindLabel(t, account.authKind), tone: "accent" },
            ];
            if (account.isActive) {
              badges.push({ label: t("github.activeBadge"), tone: "success" });
            }
            if (account.tokenHint !== "") {
              badges.push({ label: account.tokenHint, tone: "neutral" });
            }
            return (
              <AccountRow
                key={account.id}
                data-github-account={account.id}
                title={<span data-github-account-label="1">{account.label}</span>}
                subtitle={`@${account.login}${account.displayName ? ` · ${account.displayName}` : ""}${account.email ? ` · ${account.email}` : ""}`}
                badges={badges}
                active={account.isActive}
                extraMeta={
                  <span className="ch-github-meta">
                    <span data-github-meta="scopes">
                      {t("github.scopes")}: {account.scopes.length > 0 ? account.scopes.join(", ") : "—"}
                    </span>
                    <span data-github-meta="git-name">
                      {t("github.gitUserName")}: {account.gitUserName ?? t("github.notSet")}
                    </span>
                    <span data-github-meta="git-email">
                      {t("github.gitUserEmail")}: {account.gitUserEmail ?? t("github.notSet")}
                    </span>
                    <span data-github-meta="last-verified">
                      {t("github.lastVerified")}:{" "}
                      {account.lastVerifiedAt
                        ? formatLocalTimestamp(account.lastVerifiedAt)
                        : t("github.neverVerified")}
                    </span>
                    {account.lastError ? (
                      <span role="alert" data-github-meta="last-error">
                        {account.lastError}
                      </span>
                    ) : null}
                  </span>
                }
                actions={
                  <>
                    <ActionButton
                      variant="primary"
                      data-github-action="activate"
                      data-github-account-id={account.id}
                      disabled={watching || busy !== null || account.isActive}
                      onClick={() => void handleActivate(account)}
                    >
                      {busy?.id === account.id && busy.action === "activate"
                        ? t("github.working")
                        : t("github.activate")}
                    </ActionButton>
                    <ActionButton
                      data-github-action="verify"
                      data-github-account-id={account.id}
                      disabled={watching || busy !== null}
                      onClick={() => void handleVerify(account)}
                    >
                      {busy?.id === account.id && busy.action === "verify"
                        ? t("github.working")
                        : t("github.verify")}
                    </ActionButton>
                    <ActionButton
                      data-github-action="edit"
                      data-github-account-id={account.id}
                      disabled={watching || busy !== null}
                      onClick={() => openEdit(account)}
                    >
                      {t("github.edit")}
                    </ActionButton>
                    <ActionButton
                      variant="danger"
                      data-github-action="delete"
                      data-github-account-id={account.id}
                      disabled={watching || busy !== null}
                      onClick={() => openDelete(account)}
                    >
                      {t("github.delete")}
                    </ActionButton>
                  </>
                }
              />
            );
          })
        )}
      </SettingsSection>

      {addOpen && (
        <CodingHubModal
          ariaLabel={t("github.addTitle")}
          onClose={closeAddModal}
          busy={creating}
          className="ch-github-dialog-card"
          desktopMaxWidth="560px"
          backdropClassName="ch-github-backdrop"
          backdropProps={{ "data-github-backdrop": "add" }}
          dialogProps={{ "data-github-dialog": "add" }}
        >
            <div className="ch-github-dialog-header">
              <h4>{t("github.addTitle")}</h4>
              <ActionButton data-github-action="close-add" disabled={creating} onClick={closeAddModal}>
                {t("github.close")}
              </ActionButton>
            </div>

            <div className="ch-github-actions">
              <ActionButton
                variant={addTab === "device" ? "primary" : "default"}
                data-github-tab="device"
                disabled={deviceSession !== null || creating}
                onClick={() => setAddTab("device")}
              >
                {t("github.deviceTab")}
              </ActionButton>
              <ActionButton
                variant={addTab === "pat" ? "primary" : "default"}
                data-github-tab="pat"
                disabled={deviceSession !== null || creating}
                onClick={() => setAddTab("pat")}
              >
                {t("github.patTab")}
              </ActionButton>
            </div>

            {deviceSession ? (
              <div data-github-device-panel="1">
                <p>
                  {t("github.device.waitingHint", {
                    interval: Math.max(1, deviceSession.interval || 1),
                    minutes: Math.max(1, Math.round(deviceSession.expiresIn / 60)),
                  })}
                </p>
                <div className="ch-github-user-code">
                  <span ref={userCodeRef} data-github-user-code="1">
                    {deviceSession.userCode}
                  </span>
                  <ActionButton
                    variant="primary"
                    data-github-action="copy-user-code"
                    onClick={() => void handleCopyUserCode(deviceSession.userCode)}
                  >
                    {copied ? t("github.device.copied") : t("github.device.copyCode")}
                  </ActionButton>
                </div>
                {copied && (
                  <p role="status" data-github-copy-ok="1">
                    {t("github.device.copiedMsg")}
                  </p>
                )}
                {copyError !== null && (
                  <p role="alert" data-github-copy-error="1">
                    {copyError}
                  </p>
                )}
                <a
                  href={deviceSession.verificationUri}
                  target="_blank"
                  rel="noopener noreferrer"
                  data-github-action="open-verification"
                >
                  {t("github.device.openGitHub")}
                </a>
                <p role="status">{t("github.device.waiting")}</p>
                <div className="ch-github-actions">
                  <ActionButton
                    data-github-action="cancel-device"
                    disabled={watching}
                    onClick={handleCancelDevice}
                  >
                    {t("github.device.cancelAuthorize")}
                  </ActionButton>
                </div>
              </div>
            ) : (
              <div data-github-add-form="1">
                <label>
                  <span>{t("github.label")}</span>
                  <input
                    type="text"
                    data-github-field="label"
                    placeholder={t("github.labelPlaceholder")}
                    value={addLabel}
                    disabled={watching || creating}
                    onChange={(event) => setAddLabel(event.target.value)}
                  />
                </label>

                {addTab === "pat" ? (
                  <label>
                    <span>{t("github.pat.token")}</span>
                    <input
                      type="password"
                      data-github-field="token"
                      placeholder={t("github.pat.tokenPlaceholder")}
                      value={addToken}
                      autoComplete="off"
                      disabled={watching || creating}
                      onChange={(event) => setAddToken(event.target.value)}
                    />
                    <span>{t("github.pat.tokenHint")}</span>
                  </label>
                ) : (
                  <p>{t("github.device.intro")}</p>
                )}

                <label>
                  <span>{t("github.gitUserName")}</span>
                  <input
                    type="text"
                    data-github-field="gitUserName"
                    placeholder={t("github.gitUserNamePlaceholder")}
                    value={addGitUserName}
                    disabled={watching || creating}
                    onChange={(event) => setAddGitUserName(event.target.value)}
                  />
                </label>
                <label>
                  <span>{t("github.gitUserEmail")}</span>
                  <input
                    type="text"
                    data-github-field="gitUserEmail"
                    placeholder={t("github.gitUserEmailPlaceholder")}
                    value={addGitUserEmail}
                    disabled={watching || creating}
                    onChange={(event) => setAddGitUserEmail(event.target.value)}
                  />
                </label>

                {formError !== null && (
                  <p role="alert" data-github-form-error="1">
                    {formError}
                  </p>
                )}

                <div className="ch-github-actions">
                  {addTab === "pat" ? (
                    <ActionButton
                      variant="primary"
                      data-github-action="create-pat"
                      disabled={watching || creating}
                      onClick={() => void handleCreatePat()}
                    >
                      {creating ? t("github.working") : t("github.pat.submit")}
                    </ActionButton>
                  ) : (
                    <ActionButton
                      variant="primary"
                      data-github-action="start-device"
                      disabled={watching || creating}
                      onClick={() => void handleStartDeviceFlow()}
                    >
                      {creating ? t("github.working") : t("github.device.start")}
                    </ActionButton>
                  )}
                  <ActionButton data-github-action="cancel-add" disabled={creating} onClick={closeAddModal}>
                    {t("github.cancel")}
                  </ActionButton>
                </div>
              </div>
            )}
        </CodingHubModal>
      )}

      {editing && (
        <CodingHubModal
          ariaLabel={t("github.editTitle")}
          onClose={closeEdit}
          busy={saving}
          className="ch-github-dialog-card"
          desktopMaxWidth="560px"
          backdropClassName="ch-github-backdrop"
          backdropProps={{ "data-github-backdrop": "edit" }}
          dialogProps={{ "data-github-dialog": "edit" }}
        >
            <div className="ch-github-dialog-header">
              <h4>{t("github.editTitle")}</h4>
              <ActionButton data-github-action="close-edit" disabled={saving} onClick={closeEdit}>
                {t("github.close")}
              </ActionButton>
            </div>
            <p>@{editing.login}</p>
            <label>
              <span>{t("github.label")}</span>
              <input
                type="text"
                data-github-field="editLabel"
                value={editLabel}
                disabled={watching || saving}
                onChange={(event) => setEditLabel(event.target.value)}
              />
            </label>
            <label>
              <span>{t("github.gitUserName")}</span>
              <input
                type="text"
                data-github-field="editGitUserName"
                placeholder={t("github.gitUserNamePlaceholder")}
                value={editGitUserName}
                disabled={watching || saving}
                onChange={(event) => setEditGitUserName(event.target.value)}
              />
            </label>
            <label>
              <span>{t("github.gitUserEmail")}</span>
              <input
                type="text"
                data-github-field="editGitUserEmail"
                placeholder={t("github.gitUserEmailPlaceholder")}
                value={editGitUserEmail}
                disabled={watching || saving}
                onChange={(event) => setEditGitUserEmail(event.target.value)}
              />
            </label>
            <label>
              <span>{t("github.editNewToken")}</span>
              <input
                type="password"
                data-github-field="editToken"
                value={editToken}
                autoComplete="off"
                disabled={watching || saving}
                onChange={(event) => setEditToken(event.target.value)}
              />
              <span>{t("github.editNewTokenHint")}</span>
            </label>
            {editError !== null && (
              <p role="alert" data-github-edit-error="1">
                {editError}
              </p>
            )}
            <div className="ch-github-actions">
              <ActionButton
                variant="primary"
                data-github-action="save-edit"
                disabled={watching || saving}
                onClick={() => void handleSaveEdit()}
              >
                {saving ? t("github.working") : t("github.save")}
              </ActionButton>
              <ActionButton data-github-action="cancel-edit" disabled={saving} onClick={closeEdit}>
                {t("github.cancel")}
              </ActionButton>
            </div>
        </CodingHubModal>
      )}

      {deleteTarget && (
        <CodingHubModal
          ariaLabel={t("github.deleteTitle")}
          onClose={() => {
            setDeleteTarget(null);
            setDeleteError(null);
          }}
          busy={deleting}
          className="ch-github-dialog-card"
          desktopMaxWidth="560px"
          backdropClassName="ch-github-backdrop"
          backdropProps={{ "data-github-backdrop": "delete" }}
          dialogProps={{ "data-github-dialog": "delete" }}
        >
            <div className="ch-github-dialog-header">
              <h4>{t("github.deleteTitle")}</h4>
              <ActionButton
                data-github-action="close-delete"
                disabled={deleting}
                onClick={() => {
                  setDeleteTarget(null);
                  setDeleteError(null);
                }}
              >
                {t("github.close")}
              </ActionButton>
            </div>
            <p data-github-delete-text="1">
              {t("github.deleteConfirmText", {
                label: deleteTarget.label,
                login: deleteTarget.login,
              })}
              {deleteTarget.isActive ? t("github.deleteActiveWarning") : ""}
            </p>
            {deleteError !== null && (
              <p role="alert" data-github-delete-error="1">
                {deleteError}
              </p>
            )}
            <div className="ch-github-actions">
              <ActionButton
                variant="danger"
                data-github-action="confirm-delete"
                data-github-account-id={deleteTarget.id}
                disabled={watching || deleting}
                onClick={() => void handleDelete()}
              >
                {deleting ? t("github.working") : t("github.confirmDelete")}
              </ActionButton>
              <ActionButton
                data-github-action="cancel-delete"
                disabled={deleting}
                onClick={() => {
                  setDeleteTarget(null);
                  setDeleteError(null);
                }}
              >
                {t("github.cancel")}
              </ActionButton>
            </div>
        </CodingHubModal>
      )}
    </section>
  );
}
