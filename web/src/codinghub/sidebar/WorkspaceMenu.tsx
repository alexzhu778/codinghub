import { useEffect, useRef, useState } from "react";

import { useT } from "../../lib/i18n.ts";
import { copyText } from "../../lib/clipboard.ts";
import { SchedulesModal } from "../schedules/index.ts";
import { CodingHubModal } from "../ui/index.ts";
import { WorktreeCleanupModal } from "../worktrees/index.ts";
import {
  deleteWorkspace,
  patchWorkspace,
  preflightWorkspace,
  switchWorkspaceKind,
} from "./api.ts";
import type { CodingHubWorkspace } from "./types.ts";

export interface WorkspaceMenuProps {
  workspace: CodingHubWorkspace;
  watching?: boolean;
  onNewSession: (workspace: CodingHubWorkspace) => void;
  onOpenHistory: (workspace: CodingHubWorkspace) => void;
  onOpenTeamConfig: (workspace: CodingHubWorkspace) => void;
  onChanged: () => void;
}

type ModalAction =
  | null
  | { kind: "rename"; draft: string }
  | { kind: "remove" }
  | { kind: "downgrade"; swapOnly: boolean; agentsMdSigned: boolean }
  | {
      kind: "upgrade";
      entries: string[];
      entryCount: number;
      needsBak: boolean;
      hasProjectStructure: boolean;
      swapOnly: boolean;
      agentsMdSigned: boolean;
      reuseProject: boolean;
    };

export function WorkspaceMenu({
  workspace,
  watching = false,
  onNewSession,
  onOpenHistory,
  onOpenTeamConfig,
  onChanged,
}: WorkspaceMenuProps) {
  const t = useT();
  const [open, setOpen] = useState(false);
  const [modal, setModal] = useState<ModalAction>(null);
  const [subModal, setSubModal] = useState<"schedules" | "worktrees" | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const wrapRef = useRef<HTMLDivElement | null>(null);

  useEffect(() => {
    if (!open) return;
    const onDocDown = (e: MouseEvent) => {
      if (wrapRef.current && !wrapRef.current.contains(e.target as Node)) {
        setOpen(false);
      }
    };
    document.addEventListener("mousedown", onDocDown);
    return () => document.removeEventListener("mousedown", onDocDown);
  }, [open]);

  const togglePin = async () => {
    setOpen(false);
    const res = await patchWorkspace(workspace.id, { pinned: !workspace.pinned });
    if (res.ok) onChanged();
  };

  const handleCopyPath = async () => {
    setOpen(false);
    await copyText(workspace.dir, null);
  };

  const startDowngrade = async () => {
    setOpen(false);
    setError(null);
    setBusy(true);
    const pf = await preflightWorkspace({ dir: workspace.dir, kind: "chat" });
    setBusy(false);
    const swapOnly = pf.ok && pf.data ? Boolean(pf.data.swapOnly ?? pf.data.hasProjectStructure) : true;
    const agentsMdSigned = pf.ok && pf.data ? pf.data.agentsMdSigned === true : false;
    setModal({ kind: "downgrade", swapOnly, agentsMdSigned });
  };

  const startUpgrade = async () => {
    setOpen(false);
    setError(null);
    setBusy(true);
    const pf = await preflightWorkspace({ dir: workspace.dir, kind: "project" });
    setBusy(false);
    if (!pf.ok || !pf.data) {
      setError(pf.error || t("workspace.error.preflightFailed"));
      return;
    }
    const hasProjectStructure = pf.data.hasProjectStructure === true;
    const swapOnly = Boolean(pf.data.swapOnly ?? hasProjectStructure);
    const agentsMdSigned = pf.data.agentsMdSigned === true;
    const needsBak = !pf.data.empty && !hasProjectStructure && !swapOnly;
    setModal({
      kind: "upgrade",
      entries: pf.data.entries || [],
      entryCount: pf.data.entryCount || 0,
      needsBak,
      hasProjectStructure,
      swapOnly,
      agentsMdSigned,
      reuseProject: hasProjectStructure || swapOnly,
    });
  };

  const confirmRename = async () => {
    if (modal?.kind !== "rename") return;
    const next = modal.draft.trim();
    if (!next) return;
    setBusy(true);
    setError(null);
    const res = await patchWorkspace(workspace.id, { name: next });
    setBusy(false);
    if (!res.ok) {
      setError(res.error || t("workspace.error.actionFailed"));
      return;
    }
    setModal(null);
    onChanged();
  };

  const confirmRemove = async () => {
    setBusy(true);
    setError(null);
    const res = await deleteWorkspace(workspace.id);
    setBusy(false);
    if (!res.ok) {
      setError(res.error || t("workspace.error.actionFailed"));
      return;
    }
    setModal(null);
    onChanged();
  };

  const confirmDowngrade = async () => {
    setBusy(true);
    setError(null);
    const res = await switchWorkspaceKind(workspace.id, {
      kind: "chat",
      confirmBak: true,
      force: true,
    });
    setBusy(false);
    if (!res.ok) {
      setError(res.error || t("workspace.error.actionFailed"));
      return;
    }
    setModal(null);
    onChanged();
  };

  const confirmUpgrade = async () => {
    if (modal?.kind !== "upgrade") return;
    setBusy(true);
    setError(null);
    const useReuse = Boolean(modal.hasProjectStructure && modal.reuseProject);
    const res = await switchWorkspaceKind(workspace.id, {
      kind: "project",
      confirmBak: useReuse ? false : (modal.needsBak || modal.entryCount > 0),
      ...(useReuse ? { reuseProject: true } : {}),
    });
    setBusy(false);
    if (!res.ok) {
      setError(res.error || t("workspace.error.actionFailed"));
      return;
    }
    setModal(null);
    onChanged();
  };

  return (
    <div className="ch-sb-menu-wrap" ref={wrapRef}>
      <button
        type="button"
        className="ch-sb-icon-btn"
        aria-label={t("workspace.menu.label", { name: workspace.name })}
        aria-expanded={open}
        onClick={(e) => {
          e.stopPropagation();
          setOpen((v) => !v);
        }}
      >
        …
      </button>

      {open && (
        <div className="ch-sb-menu" role="menu" data-workspace-menu={workspace.id}>
          <button
            type="button"
            role="menuitem"
            className="ch-sb-menu-item"
            disabled={watching}
            onClick={() => { setOpen(false); onNewSession(workspace); }}
          >
            {t("workspace.menu.newSession")}
          </button>
          <button
            type="button"
            role="menuitem"
            className="ch-sb-menu-item"
            disabled={watching}
            onClick={() => { setOpen(false); setError(null); setModal({ kind: "rename", draft: workspace.name }); }}
          >
            {t("workspace.menu.rename")}
          </button>
          <button
            type="button"
            role="menuitem"
            className="ch-sb-menu-item"
            onClick={() => { setOpen(false); onOpenHistory(workspace); }}
          >
            {t("workspace.menu.history")}
          </button>
          <button
            type="button"
            role="menuitem"
            className="ch-sb-menu-item"
            disabled={watching}
            onClick={() => void togglePin()}
          >
            {workspace.pinned ? t("workspace.menu.unpin") : t("workspace.menu.pin")}
          </button>
          <button
            type="button"
            role="menuitem"
            className="ch-sb-menu-item"
            onClick={() => void handleCopyPath()}
          >
            {t("workspace.menu.copyPath")}
          </button>
          <div className="ch-sb-menu-sep" />
          {workspace.kind === "project" ? (
            <>
              <button
                type="button"
                role="menuitem"
                className="ch-sb-menu-item"
                disabled={watching}
                onClick={() => { setOpen(false); onOpenTeamConfig(workspace); }}
              >
                {t("workspace.menu.teamConfig")}
              </button>
              <button
                type="button"
                role="menuitem"
                className="ch-sb-menu-item"
                data-workspace-menu-schedules="1"
                onClick={() => { setOpen(false); setSubModal("schedules"); }}
              >
                {t("workspace.menu.schedules")}
              </button>
              <button
                type="button"
                role="menuitem"
                className="ch-sb-menu-item"
                data-workspace-menu-worktrees="1"
                onClick={() => { setOpen(false); setSubModal("worktrees"); }}
              >
                {t("workspace.menu.worktrees")}
              </button>
              <button
                type="button"
                role="menuitem"
                className="ch-sb-menu-item is-danger"
                disabled={watching || busy}
                onClick={() => void startDowngrade()}
              >
                {t("workspace.menu.downgrade")}
              </button>
            </>
          ) : (
            <button
              type="button"
              role="menuitem"
              className="ch-sb-menu-item"
              disabled={watching || busy}
              onClick={() => void startUpgrade()}
            >
              {t("workspace.menu.upgrade")}
            </button>
          )}
          <div className="ch-sb-menu-sep" />
          <button
            type="button"
            role="menuitem"
            className="ch-sb-menu-item is-danger"
            disabled={watching}
            onClick={() => { setOpen(false); setError(null); setModal({ kind: "remove" }); }}
          >
            {t("workspace.menu.remove")}
          </button>
        </div>
      )}

      {modal && (
        <CodingHubModal
          busy={busy}
          onClose={() => setModal(null)}
          className="ch-modal"
          desktopMaxWidth="560px"
        >
            {modal.kind === "rename" && (
              <>
                <h3 className="ch-modal-title">{t("workspace.menu.rename")}</h3>
                <input
                  className="input"
                  value={modal.draft}
                  onChange={(e) => setModal({ kind: "rename", draft: e.target.value })}
                />
                {error && <p className="ch-modal-err" role="alert">{error}</p>}
                <div className="ch-modal-foot">
                  <button type="button" className="btn" disabled={busy} onClick={() => setModal(null)}>
                    {t("workspace.action.cancel")}
                  </button>
                  <button type="button" className="btn btn-primary" disabled={busy} onClick={() => void confirmRename()}>
                    {t("workspace.action.save")}
                  </button>
                </div>
              </>
            )}

            {modal.kind === "remove" && (
              <>
                <h3 className="ch-modal-title">{t("workspace.remove.title", { name: workspace.name })}</h3>
                <p>{t("workspace.remove.body")}</p>
                {error && <p className="ch-modal-err" role="alert">{error}</p>}
                <div className="ch-modal-foot">
                  <button type="button" className="btn" disabled={busy} onClick={() => setModal(null)}>
                    {t("workspace.action.cancel")}
                  </button>
                  <button type="button" className="btn btn-primary" disabled={busy} onClick={() => void confirmRemove()}>
                    {t("workspace.remove.confirm")}
                  </button>
                </div>
              </>
            )}

            {modal.kind === "downgrade" && (
              <>
                <h3 className="ch-modal-title">{t("workspace.downgrade.title", { name: workspace.name })}</h3>
                <div className="ch-modal-warn" data-downgrade-swap={modal.swapOnly ? "1" : "0"}>
                  {modal.swapOnly
                    ? (modal.agentsMdSigned
                        ? t("workspace.swap.downgradeSigned")
                        : t("workspace.swap.downgradeUnsigned"))
                    : t("workspace.downgrade.warning")}
                </div>
                {error && <p className="ch-modal-err" role="alert">{error}</p>}
                <div className="ch-modal-foot">
                  <button type="button" className="btn" disabled={busy} onClick={() => setModal(null)}>
                    {t("workspace.action.cancel")}
                  </button>
                  <button type="button" className="btn btn-primary" disabled={busy} onClick={() => void confirmDowngrade()}>
                    {t("workspace.downgrade.forceConfirm")}
                  </button>
                </div>
              </>
            )}

            {modal.kind === "upgrade" && (
              <>
                <h3 className="ch-modal-title">{t("workspace.upgrade.title", { name: workspace.name })}</h3>
                {modal.hasProjectStructure || modal.swapOnly ? (
                  <div className="ch-modal-warn" data-upgrade-structure="1" data-upgrade-swap={modal.swapOnly ? "1" : "0"}>
                    <p>
                      {modal.agentsMdSigned
                        ? t("workspace.swap.projectNoticeSigned")
                        : t("workspace.swap.projectNoticeUnsigned")}
                    </p>
                    <div className="ch-modal-row">
                      <label>
                        <input
                          type="radio"
                          name="ch-upgrade-reuse"
                          checked={modal.reuseProject}
                          onChange={() => setModal({ ...modal, reuseProject: true })}
                        />{" "}
                        {t("workspace.new.reuseStructure")}
                      </label>
                      <label>
                        <input
                          type="radio"
                          name="ch-upgrade-reuse"
                          checked={!modal.reuseProject}
                          onChange={() => setModal({ ...modal, reuseProject: false })}
                        />{" "}
                        {t("workspace.new.backupAndRebuild")}
                      </label>
                    </div>
                    {!modal.reuseProject && modal.entries.length > 0 && (
                      <div className="ch-modal-list">
                        {modal.entries.map((entry) => <div key={entry}>{entry}</div>)}
                      </div>
                    )}
                  </div>
                ) : modal.needsBak ? (
                  <div className="ch-modal-warn">
                    <p>{t("workspace.new.bakConfirmPrompt", { count: String(modal.entryCount) })}</p>
                    {modal.entries.length > 0 && (
                      <div className="ch-modal-list">
                        {modal.entries.map((entry) => <div key={entry}>{entry}</div>)}
                      </div>
                    )}
                  </div>
                ) : (
                  <p>{t("workspace.upgrade.emptyPrompt")}</p>
                )}
                {error && <p className="ch-modal-err" role="alert">{error}</p>}
                <div className="ch-modal-foot">
                  <button type="button" className="btn" disabled={busy} onClick={() => setModal(null)}>
                    {t("workspace.action.cancel")}
                  </button>
                  <button type="button" className="btn btn-primary" disabled={busy} onClick={() => void confirmUpgrade()}>
                    {t("workspace.upgrade.confirm")}
                  </button>
                </div>
              </>
            )}
        </CodingHubModal>
      )}
      {subModal === "schedules" && (
        <SchedulesModal
          workspace={workspace}
          watching={watching}
          onClose={() => setSubModal(null)}
        />
      )}
      {subModal === "worktrees" && (
        <WorktreeCleanupModal
          workspace={workspace}
          watching={watching}
          onClose={() => setSubModal(null)}
        />
      )}
    </div>
  );
}
