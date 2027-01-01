import { useCallback, useEffect, useRef, useState } from "react";

import { useT } from "../../lib/i18n.ts";
import { fetchSessionPreviews, type SessionPreviews } from "../settings/index.ts";
import { CodingHubModal } from "../ui/index.ts";
import {
  deletePanelSessions,
  fetchPanelSessions,
  fetchTrashedSessions,
  purgeTrashedSession,
  restoreTrashedSession,
  resumePanelSession,
} from "./api.ts";
import {
  canDeleteHistorySession,
  filterTrashedSessionsForWorkspace,
  formatShortLocalTime,
  groupHistorySessionsByAgent,
} from "./logic.ts";
import type {
  CodingHubWorkspace,
  DeleteSessionTarget,
  PanelDiscoveredSession,
  TrashedSessionEntry,
} from "./types.ts";

export interface SessionHistoryModalProps {
  open: boolean;
  workspace: CodingHubWorkspace | null;
  watching?: boolean;
  onClose: () => void;
  onResumed?: () => void;
}

export function SessionHistoryModal({
  open,
  workspace,
  watching = false,
  onClose,
  onResumed,
}: SessionHistoryModalProps) {
  const t = useT();
  const [tab, setTab] = useState<"history" | "trash">("history");
  const [sessions, setSessions] = useState<PanelDiscoveredSession[]>([]);
  const [trashed, setTrashed] = useState<TrashedSessionEntry[]>([]);
  const [previews, setPreviews] = useState<SessionPreviews>({});
  const [selected, setSelected] = useState<Set<string>>(new Set());
  const [confirmNativeResumeFor, setConfirmNativeResumeFor] = useState<PanelDiscoveredSession | null>(null);
  const [confirmDelete, setConfirmDelete] = useState(false);
  const [confirmPurgeFor, setConfirmPurgeFor] = useState<TrashedSessionEntry | null>(null);
  const [loading, setLoading] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const previewReqIdRef = useRef(0);

  const load = useCallback(async () => {
    if (!workspace) return;
    const reqId = ++previewReqIdRef.current;
    setLoading(true);
    setError(null);
    setConfirmNativeResumeFor(null);
    setPreviews({});
    const [res, trashRes] = await Promise.all([
      fetchPanelSessions(200),
      fetchTrashedSessions(),
    ]);
    setLoading(false);
    if (trashRes.ok && Array.isArray(trashRes.data)) {
      setTrashed(trashRes.data);
    } else {
      setTrashed([]);
    }
    if (!res.ok || !Array.isArray(res.data)) {
      setError(res.error || t("session.history.loadFailed"));
      return;
    }
    setSessions(res.data);
    const matched = groupHistorySessionsByAgent(res.data, workspace.dir).flatMap((g) => g.items);
    if (matched.length > 0) {
      const map = await fetchSessionPreviews(
        matched.map((item) => ({ agent: item.agent, sessionId: item.sessionId })),
      );
      if (previewReqIdRef.current === reqId) {
        setPreviews(map);
      }
    }
  }, [workspace, t]);

  useEffect(() => {
    if (!open || !workspace) return;
    setTab("history");
    setSelected(new Set());
    setConfirmNativeResumeFor(null);
    setConfirmDelete(false);
    setConfirmPurgeFor(null);
    void load();
  }, [open, workspace, load]);

  if (!open || !workspace) return null;

  const grouped = groupHistorySessionsByAgent(sessions, workspace.dir);
  const workspaceTrashed = filterTrashedSessionsForWorkspace(trashed, workspace.dir);
  const keyOf = (s: PanelDiscoveredSession) => `${s.agent}::${s.sessionId}`;

  const toggleSelect = (s: PanelDiscoveredSession) => {
    if (!canDeleteHistorySession(s)) return;
    const key = keyOf(s);
    setSelected((prev) => {
      const next = new Set(prev);
      if (next.has(key)) next.delete(key);
      else next.add(key);
      if (next.size === 0) setConfirmDelete(false);
      return next;
    });
  };

  const handleResume = async (s: PanelDiscoveredSession) => {
    if (s.resumable === false) return;
    setBusy(true);
    setError(null);
    const res = await resumePanelSession({
      agent: s.agent,
      sessionId: s.sessionId,
      cwd: s.cwd || workspace.dir,
    });
    setBusy(false);
    if (!res.ok) {
      setError(res.error || t("session.history.resumeFailed"));
      return;
    }
    setConfirmNativeResumeFor(null);
    onResumed?.();
    onClose();
  };

  const requestResume = (s: PanelDiscoveredSession) => {
    if (s.resumable === false) return;
    setError(null);
    if (s.resumeUsesNativeAccount === true) {
      setConfirmNativeResumeFor(s);
      return;
    }
    void handleResume(s);
  };

  const executeDelete = async () => {
    const items: DeleteSessionTarget[] = [];
    for (const group of grouped) {
      for (const s of group.items) {
        if (selected.has(keyOf(s)) && canDeleteHistorySession(s)) {
          items.push({ agent: s.agent, sessionId: s.sessionId });
        }
      }
    }
    if (items.length === 0) return;
    setBusy(true);
    setError(null);
    const res = await deletePanelSessions(items);
    setBusy(false);
    if (!res.ok) {
      setError(res.error || t("session.history.deleteFailed"));
      return;
    }
    setConfirmDelete(false);
    setSelected(new Set());
    await load();
  };

  const handleRestoreTrash = async (entry: TrashedSessionEntry) => {
    setBusy(true);
    setError(null);
    const res = await restoreTrashedSession({
      agent: entry.agent,
      sessionId: entry.sessionId,
      trashId: entry.trashId,
    });
    setBusy(false);
    if (!res.ok) {
      setError(res.error || t("session.history.trashRestoreFailed"));
      return;
    }
    setConfirmPurgeFor(null);
    await load();
  };

  const executePurgeTrash = async () => {
    if (!confirmPurgeFor) return;
    setBusy(true);
    setError(null);
    const res = await purgeTrashedSession({
      agent: confirmPurgeFor.agent,
      sessionId: confirmPurgeFor.sessionId,
      trashId: confirmPurgeFor.trashId,
    });
    setBusy(false);
    if (!res.ok) {
      setError(res.error || t("session.history.trashPurgeFailed"));
      return;
    }
    setConfirmPurgeFor(null);
    await load();
  };

  return (
    <CodingHubModal
      busy={busy}
      onClose={onClose}
      className="ch-modal"
      desktopMaxWidth="560px"
      ariaLabel={t("session.history.title", { name: workspace.name })}
    >
        <div className="ch-modal-head">
          <h2 className="ch-modal-title">{t("session.history.title", { name: workspace.name })}</h2>
          <button type="button" className="btn btn-ghost" disabled={busy} onClick={onClose}>✕</button>
        </div>

        <div className="ch-history-tabs" role="tablist">
          <button
            type="button"
            role="tab"
            aria-selected={tab === "history"}
            className={`ch-history-tab${tab === "history" ? " is-active" : ""}`}
            data-history-tab="history"
            onClick={() => { setTab("history"); setConfirmPurgeFor(null); setError(null); }}
          >
            {t("session.history.tabHistory")}
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={tab === "trash"}
            className={`ch-history-tab${tab === "trash" ? " is-active" : ""}`}
            data-history-tab="trash"
            onClick={() => { setTab("trash"); setConfirmDelete(false); setConfirmNativeResumeFor(null); setError(null); }}
          >
            {t("session.history.tabTrash", { count: String(workspaceTrashed.length) })}
          </button>
        </div>

        <p className="ch-history-risk-hint" data-history-risk-hint="1">
          {t("session.history.runningHint")}
        </p>

        {loading ? (
          <div className="ch-sb-empty">{t("workspace.loading")}</div>
        ) : tab === "trash" ? (
          workspaceTrashed.length === 0 ? (
            <div className="ch-sb-empty">{t("session.history.trashEmpty")}</div>
          ) : (
            <div className="ch-modal-list" style={{ maxHeight: 360 }}>
              {workspaceTrashed.map((entry) => (
                <div className="ch-sb-ws-row ch-history-row" key={entry.trashId || `${entry.agent}::${entry.sessionId}`} data-trash-session={entry.sessionId}>
                  <div className="ch-history-content">
                    <div className="ch-sb-pane-main ch-history-item-main">
                      <span className="ch-sb-pane-title">
                        <span className="ch-sb-badge" style={{ marginRight: 6 }}>{entry.agent}</span>
                        {entry.status === "pending" && (
                          <span className="ch-sb-badge" style={{ marginRight: 6 }} data-trash-pending-badge="1">
                            {t("session.history.trashPendingBadge")}
                          </span>
                        )}
                        {entry.title || entry.sessionId}
                      </span>
                      <span className="ch-sb-pane-sub">
                        {t("session.history.trashDeletedAt", { time: formatShortLocalTime(entry.deletedAt) })}
                        {entry.expiresAt ? ` · ${t("session.history.trashExpiresAt", { time: formatShortLocalTime(entry.expiresAt) })}` : ""}
                        {entry.errorDetail ? ` · ${entry.errorDetail}` : ""}
                      </span>
                    </div>
                  </div>
                  <div className="ch-history-actions">
                    <button
                      type="button"
                      className="btn"
                      data-trash-restore={entry.sessionId}
                      disabled={busy || watching}
                      onClick={() => void handleRestoreTrash(entry)}
                    >
                      {t("session.history.trashRestore")}
                    </button>
                    <button
                      type="button"
                      className="btn"
                      data-trash-purge={entry.sessionId}
                      disabled={busy || watching}
                      onClick={() => setConfirmPurgeFor(entry)}
                    >
                      {t("session.history.trashPurge")}
                    </button>
                  </div>
                </div>
              ))}
            </div>
          )
        ) : grouped.length === 0 ? (
          <div className="ch-sb-empty">{t("session.history.empty")}</div>
        ) : (
          <div className="ch-modal-list" style={{ maxHeight: 360 }}>
            {grouped.map((group) => (
              <div key={group.agent} className="ch-sb-section">
                <div className="ch-sb-section-head">
                  <span>{group.agent}</span>
                  <span>{group.items.length}</span>
                </div>
                {group.items.map((item) => {
                  const deletable = canDeleteHistorySession(item);
                  const k = keyOf(item);
                  const pv = previews[k] ?? previews[`${item.agent}:${item.sessionId}`] ?? previews[item.sessionId];
                  const firstLine = pv?.firstLine || item.firstLine || "";
                  const lastLine = pv?.lastLine || item.lastLine || "";
                  return (
                    <div className="ch-sb-ws-row ch-history-row" key={k} data-history-session={item.sessionId}>
                      <div className="ch-history-content">
                        <label className="ch-history-check-hit" data-history-check-hit={item.sessionId}>
                          <input
                            type="checkbox"
                            disabled={!deletable || watching}
                            checked={selected.has(k)}
                            onChange={() => toggleSelect(item)}
                          />
                        </label>
                        <div className="ch-sb-pane-main ch-history-item-main">
                          <span className="ch-sb-pane-title">{item.title || item.sessionId}</span>
                          {firstLine ? (
                            <span className="ch-history-preview-line" data-history-first-line="1">{firstLine}</span>
                          ) : null}
                          {lastLine ? (
                            <span className="ch-history-preview-line" data-history-last-line="1">{lastLine}</span>
                          ) : null}
                          <span className="ch-sb-pane-sub" data-history-time="1">{formatShortLocalTime(item.updatedAt)}</span>
                        </div>
                      </div>
                      <div className="ch-history-actions">
                        {item.resumable === false ? (
                          <span
                            className="btn ch-history-unresumable"
                            data-history-unresumable="1"
                            aria-disabled="true"
                            title={item.unresumableReason || t("session.history.unresumable")}
                          >
                            {t("session.history.unresumable")}
                          </span>
                        ) : (
                          <button
                            type="button"
                            className="btn"
                            data-history-resume={item.sessionId}
                            disabled={busy || watching}
                            onClick={() => requestResume(item)}
                          >
                            {t("session.history.resume")}
                          </button>
                        )}
                      </div>
                    </div>
                  );
                })}
              </div>
            ))}
          </div>
        )}

        {tab === "history" && confirmNativeResumeFor && (
          <div className="ch-modal-warn ch-history-native-confirm" data-history-native-confirm="1">
            <div className="ch-history-native-confirm-text">
              <strong>{t("session.history.nativeConfirmTitle")}</strong>
              <span>{t("session.history.nativeConfirmBody")}</span>
            </div>
            <button
              type="button"
              className="btn btn-primary"
              data-history-native-confirm-btn="1"
              disabled={busy}
              onClick={() => void handleResume(confirmNativeResumeFor)}
            >
              {t("session.history.nativeConfirmBtn")}
            </button>
            <button
              type="button"
              className="btn"
              data-history-native-cancel-btn="1"
              disabled={busy}
              onClick={() => setConfirmNativeResumeFor(null)}
            >
              {t("workspace.action.cancel")}
            </button>
          </div>
        )}

        {tab === "history" && confirmDelete && (
          <div className="ch-modal-warn">
            <span>{t("session.history.deleteConfirm", { count: String(selected.size) })}</span>{" "}
            <button type="button" className="btn btn-primary" disabled={busy} onClick={() => void executeDelete()}>
              {t("session.history.confirmDeleteBtn")}
            </button>{" "}
            <button type="button" className="btn" disabled={busy} onClick={() => setConfirmDelete(false)}>
              {t("workspace.action.cancel")}
            </button>
          </div>
        )}

        {tab === "trash" && confirmPurgeFor && (
          <div className="ch-modal-warn" data-trash-purge-confirm="1">
            <span>{t("session.history.trashPurgeConfirm", { title: confirmPurgeFor.title || confirmPurgeFor.sessionId })}</span>{" "}
            <button
              type="button"
              className="btn btn-primary"
              data-trash-purge-confirm-btn="1"
              disabled={busy || watching}
              onClick={() => void executePurgeTrash()}
            >
              {t("session.history.trashConfirmPurgeBtn")}
            </button>{" "}
            <button type="button" className="btn" disabled={busy} onClick={() => setConfirmPurgeFor(null)}>
              {t("workspace.action.cancel")}
            </button>
          </div>
        )}

        {error && <p className="ch-modal-err" role="alert">{error}</p>}

        <div className="ch-modal-foot">
          {tab === "history" && (
            <button
              type="button"
              className="btn"
              data-history-delete-btn="1"
              disabled={selected.size === 0 || busy || watching}
              onClick={() => setConfirmDelete(true)}
            >
              {t("session.history.deleteSelected", { count: String(selected.size) })}
            </button>
          )}
          <button type="button" className="btn" disabled={busy} onClick={onClose}>
            {t("workspace.action.close")}
          </button>
        </div>
    </CodingHubModal>
  );
}
