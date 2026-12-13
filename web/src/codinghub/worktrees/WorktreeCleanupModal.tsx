import { useCallback, useEffect, useState } from "react";
import "./worktrees.css";

import { CodingHubModal } from "../ui/index.ts";

import { useT } from "../../lib/i18n.ts";
import {
  fetchWorktrees,
  runSubcliGc,
  type OrphanWorktree,
  type WorktreeJob,
  type WorktreesSnapshot,
} from "./api.ts";

export interface WorkspaceEntry {
  id: string;
  dir: string;
  name: string;
  kind: "chat" | "project";
}

export interface WorktreeCleanupModalProps {
  workspace: WorkspaceEntry;
  onClose(): void;
  watching?: boolean;
}

function formatBytesShort(bytes: unknown): string {
  const n = Number(bytes);
  if (!Number.isFinite(n) || n <= 0) return "0 B";
  if (n < 1024) return `${Math.round(n)} B`;
  const units = ["KiB", "MiB", "GiB", "TiB"];
  let val = n / 1024;
  let idx = 0;
  while (val >= 1024 && idx < units.length - 1) {
    val /= 1024;
    idx += 1;
  }
  return `${val >= 100 ? val.toFixed(0) : val.toFixed(val >= 10 ? 1 : 2)} ${units[idx]}`;
}

function formatModified(value: unknown): string {
  if (!value) return "—";
  const raw = String(value).trim();
  const d = new Date(raw);
  if (Number.isNaN(d.getTime())) return raw;
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

function jobsOf(snapshot: WorktreesSnapshot | null): WorktreeJob[] {
  if (!snapshot) return [];
  if (Array.isArray(snapshot.jobs)) return snapshot.jobs;
  if (Array.isArray(snapshot.items)) return snapshot.items;
  return [];
}

function orphansOf(snapshot: WorktreesSnapshot | null): OrphanWorktree[] {
  if (!snapshot) return [];
  if (Array.isArray(snapshot.orphanWorktrees)) return snapshot.orphanWorktrees;
  if (Array.isArray(snapshot.orphans)) return snapshot.orphans;
  return [];
}

export function WorktreeCleanupModal({ workspace, onClose, watching = false }: WorktreeCleanupModalProps) {
  const t = useT();
  const dir = workspace.dir;
  const [snapshot, setSnapshot] = useState<WorktreesSnapshot | null>(null);
  const [loading, setLoading] = useState(true);
  const [message, setMessage] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [gcBusy, setGcBusy] = useState(false);
  const [gcConfirming, setGcConfirming] = useState(false);
  const [expanded, setExpanded] = useState<Set<string>>(new Set());

  const load = useCallback(async () => {
    setLoading(true);
    try {
      const result = await fetchWorktrees(dir);
      if (result.ok) {
        setSnapshot(result.body);
        setError(null);
      } else {
        const errText =
          typeof result.body.error === "string" && result.body.error !== ""
            ? result.body.error
            : `HTTP ${result.status}`;
        setError(t("worktrees.loadFailed", { err: errText }));
      }
    } catch (err) {
      setError(t("worktrees.loadFailed", { err: err instanceof Error ? err.message : String(err) }));
    } finally {
      setLoading(false);
    }
  }, [dir, t]);

  useEffect(() => {
    void load();
  }, [load]);

  const onGcConfirmed = async () => {
    if (watching || gcBusy) return;
    setGcBusy(true);
    setGcConfirming(false);
    try {
      const result = await runSubcliGc(dir);
      if (result.body.snapshot && result.body.snapshot.ok !== false) {
        setSnapshot(result.body.snapshot);
      }
      if (result.ok) {
        setError(null);
        setMessage(t("worktrees.gcDone", { days: result.body.days ?? 7 }));
        if (!result.body.snapshot) await load();
      } else {
        const errText =
          (typeof result.body.error === "string" && result.body.error !== "" ? result.body.error : "") ||
          (typeof result.body.stderr === "string" && result.body.stderr.trim() !== ""
            ? result.body.stderr.trim()
            : `exit ${result.body.exitCode ?? result.status}`);
        setMessage(null);
        setError(t("worktrees.gcFailed", { err: errText }));
      }
    } catch (err) {
      setMessage(null);
      setError(t("worktrees.gcFailed", { err: err instanceof Error ? err.message : String(err) }));
    } finally {
      setGcBusy(false);
    }
  };

  const toggleExpanded = (key: string) => {
    setExpanded((prev) => {
      const next = new Set(prev);
      if (next.has(key)) next.delete(key);
      else next.add(key);
      return next;
    });
  };

  const jobs = jobsOf(snapshot);
  const orphans = orphansOf(snapshot);
  const summary = snapshot?.summary ?? {
    totalJobs: 0,
    runningCount: 0,
    activeWorktreeCount: 0,
    orphanWorktreeCount: 0,
    protectedCount: 0,
  };
  const storage = snapshot?.storage ?? { worktreesBytes: 0, cargoTargetBytes: 0, totalBytes: 0 };

  const metrics: Array<[string, string]> = [
    [t("worktrees.summaryRunning"), String(summary.runningCount ?? 0)],
    [t("worktrees.summaryActive"), String(summary.activeWorktreeCount ?? 0)],
    [t("worktrees.summaryOrphan"), String(summary.orphanWorktreeCount ?? orphans.length)],
    [t("worktrees.summaryProtected"), String(summary.protectedCount ?? 0)],
    [t("worktrees.summaryWorktreesSize"), formatBytesShort(storage.worktreesBytes)],
    [t("worktrees.summaryCargoSize"), formatBytesShort(storage.cargoTargetBytes)],
    [t("worktrees.summaryTotalSize"), formatBytesShort(storage.totalBytes)],
  ];

  return (
    <CodingHubModal
      onClose={onClose}
      busy={gcBusy}
      ariaLabel={t("worktrees.title")}
      desktopMaxWidth="720px"
      backdropProps={{ "data-ch-worktrees-backdrop": "1" }}
      dialogProps={{
        "data-ch-worktrees-dialog": "1",
        style: { borderRadius: 10, padding: 18 },
      }}
    >
        <header style={{ display: "flex", justifyContent: "space-between", alignItems: "center", gap: 8, flexWrap: "wrap" }}>
          <h2 style={{ margin: 0 }}>{t("worktrees.title")}</h2>
          <div style={{ display: "flex", gap: 6, flexWrap: "wrap" }}>
            <button type="button" data-wt-action="refresh" disabled={loading || gcBusy} onClick={() => void load()}>
              {t("worktrees.refresh")}
            </button>
            {!watching && !gcConfirming && (
              <button
                type="button"
                data-wt-action="gc"
                disabled={loading || gcBusy}
                onClick={() => setGcConfirming(true)}
              >
                {gcBusy ? t("worktrees.gcBusy") : t("worktrees.gc")}
              </button>
            )}
            <button type="button" data-wt-action="close" onClick={onClose}>
              {t("worktrees.close")}
            </button>
          </div>
        </header>

        {message !== null && <p role="status">{message}</p>}
        {error !== null && <p role="alert">{error}</p>}

        {gcConfirming && !watching && (
          <div data-wt-gc-confirm="1" role="alert">
            <span>{t("worktrees.gcConfirmPrompt")}</span>
            <button
              type="button"
              data-wt-action="gc-confirm"
              disabled={gcBusy}
              onClick={() => void onGcConfirmed()}
            >
              {t("worktrees.gcConfirm")}
            </button>
            <button
              type="button"
              data-wt-action="gc-cancel"
              disabled={gcBusy}
              onClick={() => setGcConfirming(false)}
            >
              {t("worktrees.cancel")}
            </button>
          </div>
        )}

        <div data-wt-summary="1" style={{ display: "flex", gap: 10, flexWrap: "wrap" }}>
          {metrics.map(([label, value]) => (
            <div key={label} data-wt-stat={label}>
              <span>{label}</span>
              <strong>{value}</strong>
            </div>
          ))}
        </div>

        <div data-wt-list="1">
          {loading && !snapshot ? (
            <p>{t("worktrees.loading")}</p>
          ) : jobs.length === 0 && orphans.length === 0 ? (
            <p>{t("worktrees.empty")}</p>
          ) : (
            <>
              {jobs.length > 0 && (
                <>
                  <h3>{t("worktrees.jobsTitle", { n: jobs.length })}</h3>
                  {jobs.map((item, index) => {
                    const jobKey = String(item.job || `job-${index}`);
                    const changedFiles = Array.isArray(item.changedFiles) ? item.changedFiles : [];
                    const isOpen = expanded.has(jobKey);
                    const hasDetails = Boolean(item.diffStat) || changedFiles.length > 0;
                    return (
                      <article key={jobKey} data-wt-job={jobKey}>
                        <div style={{ display: "flex", gap: 6, flexWrap: "wrap", alignItems: "center" }}>
                          <span>{item.job || "—"}</span>
                          {item.status ? <span data-wt-status={item.status}>{item.status}</span> : null}
                          {item.role ? <span>{item.role}</span> : null}
                          {item.protected ? <span>{t("worktrees.protectedBadge")}</span> : null}
                          {item.title ? <span>{item.title}</span> : null}
                        </div>
                        <p>
                          {item.branch ? (
                            <span>
                              {t("worktrees.fieldBranch")}: <code>{item.branch}</code>{" "}
                            </span>
                          ) : null}
                          {Number.isInteger(item.worktreePort) && Number(item.worktreePort) > 0 ? (
                            <span>
                              {t("worktrees.fieldPort")}: <code>:{item.worktreePort}</code>{" "}
                            </span>
                          ) : null}
                          <span>
                            {t("worktrees.fieldSize")}:{" "}
                            {item.worktreeExists ? formatBytesShort(item.worktreeBytes) : t("worktrees.cleaned")}
                          </span>
                          {changedFiles.length > 0 ? (
                            <span> {t("worktrees.changedFiles", { n: changedFiles.length })}</span>
                          ) : null}
                        </p>
                        {hasDetails && (
                          <div>
                            <button
                              type="button"
                              data-wt-action="toggle-details"
                              data-wt-job={jobKey}
                              aria-expanded={isOpen}
                              onClick={() => toggleExpanded(jobKey)}
                            >
                              {isOpen ? t("worktrees.hideDetails") : t("worktrees.viewDetails")}
                            </button>
                            {isOpen && (
                              <div data-wt-details={jobKey}>
                                <pre>{item.diffStat || t("worktrees.noDiff")}</pre>
                                {changedFiles.length > 0 && (
                                  <ul>
                                    {changedFiles.map((file) => (
                                      <li key={String(file)}>
                                        <code>{String(file)}</code>
                                      </li>
                                    ))}
                                  </ul>
                                )}
                              </div>
                            )}
                          </div>
                        )}
                      </article>
                    );
                  })}
                </>
              )}

              {orphans.length > 0 && (
                <>
                  <h3>{t("worktrees.orphansTitle", { n: orphans.length })}</h3>
                  {orphans.map((orphan) => (
                    <article key={String(orphan.name)} data-orphan-worktree={String(orphan.name || "")}>
                      <div style={{ display: "flex", gap: 6, flexWrap: "wrap", alignItems: "center" }}>
                        <span>{orphan.name || "—"}</span>
                        <span>{t("worktrees.orphanBadge")}</span>
                      </div>
                      <p>
                        <span>
                          {t("worktrees.fieldSize")}: {formatBytesShort(orphan.bytes)}
                        </span>
                        {orphan.mtime ? (
                          <span>
                            {" "}
                            {t("worktrees.fieldModified")}: {formatModified(orphan.mtime)}
                          </span>
                        ) : null}
                      </p>
                    </article>
                  ))}
                </>
              )}
            </>
          )}
        </div>
    </CodingHubModal>
  );
}
