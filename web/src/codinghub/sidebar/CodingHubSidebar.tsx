import "./sidebar.css";

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { ChevronDown, ChevronRight, FolderPlus, Search } from "lucide-react";

import type { Machine } from "../../../shared/machines.ts";
import type { HerdrPane } from "../../../shared/protocol.ts";
import { NewSessionDialog } from "../../components/NewSessionDialog.tsx";
import type { AppActions } from "../../lib/actions.ts";
import { useT } from "../../lib/i18n.ts";
import { MachineContext } from "../../lib/machineContext.tsx";
import { LaunchSessionModal } from "../session/LaunchSessionModal.tsx";
import { LoginToast } from "../login/LoginToast.tsx";
import { loginPoller } from "../login/loginPoller.ts";
import { useCodingHubStatus } from "../status/context.tsx";
import { fetchWorkspaces } from "./api.ts";
import {
  assignPanesToWorkspaces,
  computeGroupDotState,
  resolveMemberForPane,
  resolveSpecialSeatState,
  sortWorkspaces,
} from "./logic.ts";
import { NewWorkspaceModal } from "./NewWorkspaceModal.tsx";
import { SessionHistoryModal } from "./SessionHistoryModal.tsx";
import { SessionRow } from "./SessionRow.tsx";
import { TeamConfigModal } from "./TeamConfigModal.tsx";
import type { CodingHubWorkspace } from "./types.ts";
import { WorkspaceMenu } from "./WorkspaceMenu.tsx";

export interface CodingHubSidebarProps {
  machines: readonly Machine[];
  selectedMachineId: string;
  selectedPaneId: string | null;
  actions: AppActions;
  watching?: boolean;
  filterQuery?: string;
  onSelect: (machineId: string, paneId: string | null) => void;
}

const POLL_MS = 10_000;

export function CodingHubSidebar({
  machines,
  selectedMachineId,
  selectedPaneId,
  actions,
  watching = false,
  filterQuery = "",
  onSelect,
}: CodingHubSidebarProps) {
  const t = useT();
  const { activeRotates, alerts } = useCodingHubStatus();
  const [workspaces, setWorkspaces] = useState<CodingHubWorkspace[]>([]);
  const [loading, setLoading] = useState(true);
  const [searchText, setSearchText] = useState("");
  const [navOpen, setNavOpen] = useState(false);
  const [collapsedIds, setCollapsedIds] = useState<Set<string>>(() => new Set());
  const [highlightedWsId, setHighlightedWsId] = useState<string | null>(null);
  const [newWsOpen, setNewWsOpen] = useState(false);
  const [teamWs, setTeamWs] = useState<CodingHubWorkspace | null>(null);
  const [historyWs, setHistoryWs] = useState<CodingHubWorkspace | null>(null);
  const [newSessionWs, setNewSessionWs] = useState<CodingHubWorkspace | null>(null);
  const [ovisFallbackDir, setOvisFallbackDir] = useState<string | null>(null);

  const navWrapRef = useRef<HTMLDivElement | null>(null);
  const groupRefs = useRef<Map<string, HTMLDivElement>>(new Map());
  const highlightTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  const loadWorkspaces = useCallback(async () => {
    const res = await fetchWorkspaces();
    if (res.ok && res.data && Array.isArray(res.data.workspaces)) {
      setWorkspaces(res.data.workspaces);
    }
    setLoading(false);
  }, []);

  useEffect(() => {
    void loadWorkspaces();
    const timer = setInterval(() => void loadWorkspaces(), POLL_MS);
    return () => clearInterval(timer);
  }, [loadWorkspaces]);

  useEffect(() => {
    if (!navOpen) return;
    const onDocDown = (e: MouseEvent) => {
      if (navWrapRef.current && !navWrapRef.current.contains(e.target as Node)) {
        setNavOpen(false);
      }
    };
    document.addEventListener("mousedown", onDocDown);
    return () => document.removeEventListener("mousedown", onDocDown);
  }, [navOpen]);

  useEffect(() => {
    return () => {
      if (highlightTimerRef.current) clearTimeout(highlightTimerRef.current);
    };
  }, []);

  const localMachine = useMemo(
    () => machines.find((m) => m.kind === "local") ?? machines[0] ?? null,
    [machines],
  );
  const localMachineId = localMachine?.id ?? "local";
  const allPanes: HerdrPane[] = useMemo(
    () => localMachine?.snapshot?.panes ?? [],
    [localMachine],
  );
  const seenLoginPanesRef = useRef<Set<string>>(new Set());
  useEffect(() => {
    const snap = loginPoller.getSnapshot();
    if (snap.status !== "polling" || !snap.paneId) {
      seenLoginPanesRef.current.clear();
      return;
    }
    const present = allPanes.some((p) => p.pane_id === snap.paneId || p.terminal_id === snap.paneId);
    if (present) {
      seenLoginPanesRef.current.add(snap.paneId);
    } else if (seenLoginPanesRef.current.has(snap.paneId)) {
      seenLoginPanesRef.current.delete(snap.paneId);
      loginPoller.notifyPaneClosed(snap.paneId);
    }
  }, [allPanes]);

  const orderedWorkspaces = useMemo(() => sortWorkspaces(workspaces), [workspaces]);
  const groupedPanes = useMemo(
    () => assignPanesToWorkspaces(orderedWorkspaces, allPanes),
    [orderedWorkspaces, allPanes],
  );

  const query = (searchText || filterQuery).trim().toLowerCase();
  const matchesWorkspace = useCallback(
    (ws: CodingHubWorkspace) => {
      if (!query) return true;
      return ws.name.toLowerCase().includes(query) || ws.dir.toLowerCase().includes(query);
    },
    [query],
  );

  const matchesPane = useCallback(
    (ws: CodingHubWorkspace, pane: HerdrPane) => {
      if (!query) return true;
      if (matchesWorkspace(ws)) return true;
      const member = resolveMemberForPane(ws, pane);
      const hay = [
        member?.name,
        member?.position,
        pane.title,
        pane.terminal_title_stripped,
        pane.label,
        pane.agent,
        pane.display_agent,
        pane.cwd,
        pane.foreground_cwd,
      ]
        .filter(Boolean)
        .join(" ")
        .toLowerCase();
      return hay.includes(query);
    },
    [matchesWorkspace, query],
  );

  const toggleCollapsed = (wsId: string) => {
    setCollapsedIds((prev) => {
      const next = new Set(prev);
      if (next.has(wsId)) next.delete(wsId);
      else next.add(wsId);
      return next;
    });
  };

  const jumpToWorkspace = (wsId: string) => {
    setNavOpen(false);
    setCollapsedIds((prev) => {
      if (!prev.has(wsId)) return prev;
      const next = new Set(prev);
      next.delete(wsId);
      return next;
    });
    setHighlightedWsId(wsId);
    if (highlightTimerRef.current) clearTimeout(highlightTimerRef.current);
    highlightTimerRef.current = setTimeout(() => setHighlightedWsId(null), 1_800);
    const el = groupRefs.current.get(wsId);
    el?.scrollIntoView?.({ block: "nearest", behavior: "smooth" });
  };

  const handleNewSessionForWorkspace = useCallback(
    (ws: CodingHubWorkspace) => {
      setNewSessionWs(ws);
    },
    [],
  );

  return (
    <div className="ch-sb-root" data-codinghub-sidebar="1">
      {/* 顶部固定搜索框（随中英文切换） */}
      <div className="ch-sb-search-box" role="search">
        <Search size={14} className="ch-sb-search-icon" aria-hidden="true" />
        <input
          type="search"
          className="ch-sb-search-input"
          data-sidebar-search="1"
          aria-label={t("sidebar.searchPlaceholder")}
          placeholder={t("sidebar.searchPlaceholder")}
          value={searchText}
          onChange={(e) => setSearchText(e.target.value)}
        />
      </div>

      {/* D · 「工作区」标题块（点击下拉导航）+ 右侧「文件夹 + 号」新建工作区按钮 */}
      <div className="ch-sb-nav-header" ref={navWrapRef}>
        <button
          type="button"
          className="ch-sb-nav-trigger"
          data-workspace-nav-trigger="1"
          aria-expanded={navOpen}
          aria-haspopup="listbox"
          title={t("sidebar.jumpWorkspace")}
          onClick={() => setNavOpen((v) => !v)}
        >
          <span>{t("sidebar.workspacesTitle")}</span>
          <span aria-hidden="true">▾</span>
        </button>

        <button
          type="button"
          className="ch-sb-icon-btn"
          data-new-workspace-btn="1"
          disabled={watching}
          aria-label={t("sidebar.newWorkspace")}
          title={t("sidebar.newWorkspace")}
          onClick={() => setNewWsOpen(true)}
        >
          <FolderPlus size={15} aria-hidden="true" />
        </button>

        {navOpen && (
          <div className="ch-sb-nav-dropdown" role="listbox" data-workspace-nav-dropdown="1">
            {orderedWorkspaces.length === 0 ? (
              <div className="ch-sb-empty">{t("sidebar.noWorkspaces")}</div>
            ) : (
              orderedWorkspaces.map((ws) => (
                <button
                  key={ws.id}
                  type="button"
                  role="option"
                  className="ch-sb-menu-item"
                  data-workspace-nav-item={ws.id}
                  onClick={() => jumpToWorkspace(ws.id)}
                >
                  <span className="ch-sb-ws-name">{ws.pinned ? "📌 " : ""}{ws.name}</span>
                  {ws.kind === "project" && (
                    <span className="ch-sb-badge is-project">{t("workspace.kind.project")}</span>
                  )}
                </button>
              ))
            )}
          </div>
        )}
      </div>

      {/* D · 单一可折叠工作区列表，会话挂在各自工作区下 */}
      <section className="ch-sb-section" aria-label={t("sidebar.workspacesTitle")}>
        {loading && orderedWorkspaces.length === 0 ? (
          <div className="ch-sb-empty">{t("workspace.loading")}</div>
        ) : orderedWorkspaces.length === 0 ? (
          <div className="ch-sb-empty">{t("sidebar.noWorkspaces")}</div>
        ) : (
          orderedWorkspaces.map((ws) => {
            const rawPanes = groupedPanes.get(ws.id) ?? [];
            const visiblePanes = rawPanes.filter((pane) => matchesPane(ws, pane));
            if (query && visiblePanes.length === 0 && !matchesWorkspace(ws)) return null;

            const enriched = visiblePanes.map((pane) => {
              const member = resolveMemberForPane(ws, pane);
              const specialState = resolveSpecialSeatState({
                workspace: ws,
                member,
                pane,
                activeRotates,
                alerts,
              });
              return { pane, member, specialState };
            });

            const groupDot = computeGroupDotState(
              enriched.map((item) => ({
                agentStatus: item.pane.agent_status,
                specialState: item.specialState,
              })),
            );
            const isCollapsed = collapsedIds.has(ws.id) && !query;
            const isHighlighted = highlightedWsId === ws.id;

            return (
              <div
                key={ws.id}
                ref={(el) => {
                  if (el) groupRefs.current.set(ws.id, el);
                  else groupRefs.current.delete(ws.id);
                }}
                className="ch-sb-section"
                data-workspace-row={ws.id}
                data-session-group={ws.id}
              >
                <div className={`ch-sb-group-head${isHighlighted ? " is-highlighted" : ""}`} data-workspace-highlighted={isHighlighted ? "1" : "0"}>
                  <button
                    type="button"
                    className="ch-sb-group-toggle"
                    aria-expanded={!isCollapsed}
                    onClick={() => toggleCollapsed(ws.id)}
                  >
                    {isCollapsed ? <ChevronRight size={13} aria-hidden="true" /> : <ChevronDown size={13} aria-hidden="true" />}
                    <span className="ch-sb-group-title" title={ws.dir}>
                      {ws.pinned ? "📌 " : ""}{ws.name}
                    </span>
                    {ws.kind === "project" && (
                      <span className="ch-sb-badge is-project">{t("workspace.kind.project")}</span>
                    )}
                  </button>
                  <span className={`ch-sb-dot is-${groupDot}`} data-group-dot={groupDot} aria-hidden="true" />
                  <span className="ch-sb-group-count" data-group-count={enriched.length}>{enriched.length}</span>
                  <div className="ch-sb-hover-actions">
                    <button
                      type="button"
                      className="ch-sb-icon-btn ch-sb-hover-only"
                      disabled={watching}
                      aria-label={t("workspace.menu.newSession")}
                      title={t("workspace.menu.newSession")}
                      onClick={() => handleNewSessionForWorkspace(ws)}
                    >
                      ＋
                    </button>
                    {ws.kind === "project" && (
                      <button
                        type="button"
                        className="ch-sb-icon-btn ch-sb-hover-only"
                        disabled={watching}
                        aria-label={t("workspace.menu.teamConfig")}
                        title={t("workspace.menu.teamConfig")}
                        onClick={() => setTeamWs(ws)}
                      >
                        ⚙
                      </button>
                    )}
                    <WorkspaceMenu
                      workspace={ws}
                      watching={watching}
                      onNewSession={handleNewSessionForWorkspace}
                      onOpenHistory={setHistoryWs}
                      onOpenTeamConfig={setTeamWs}
                      onChanged={() => void loadWorkspaces()}
                    />
                  </div>
                </div>

                {!isCollapsed && (
                  enriched.length === 0 ? (
                    <div className="ch-sb-empty">{t("sidebar.noSessions")}</div>
                  ) : (
                    enriched.map(({ pane, member, specialState }) => (
                      <SessionRow
                        key={pane.pane_id}
                        pane={pane}
                        workspace={ws}
                        member={member}
                        specialState={specialState}
                        selected={selectedMachineId === localMachineId && selectedPaneId === pane.pane_id}
                        watching={watching}
                        onSelect={() => onSelect(localMachineId, pane.pane_id)}
                        onChanged={() => void loadWorkspaces()}
                      />
                    ))
                  )
                )}
              </div>
            );
          })
        )}
      </section>

      <NewWorkspaceModal
        open={newWsOpen}
        existingWorkspaces={orderedWorkspaces}
        onClose={() => setNewWsOpen(false)}
        onCreated={() => void loadWorkspaces()}
      />

      <TeamConfigModal
        open={teamWs !== null}
        workspace={teamWs}
        livePanes={teamWs ? (groupedPanes.get(teamWs.id) ?? []) : []}
        onClose={() => setTeamWs(null)}
        onSaved={() => void loadWorkspaces()}
      />

      <SessionHistoryModal
        open={historyWs !== null}
        workspace={historyWs}
        watching={watching}
        onClose={() => setHistoryWs(null)}
        onResumed={() => void loadWorkspaces()}
      />

      <LaunchSessionModal
        open={newSessionWs !== null}
        workspace={newSessionWs}
        watching={watching}
        onClose={() => setNewSessionWs(null)}
        onLaunched={(paneAddress, agentStarted) => {
          setNewSessionWs(null);
          if (paneAddress) {
            if (agentStarted) actions.agentStarted(localMachineId, paneAddress);
            onSelect(localMachineId, paneAddress);
          }
          void loadWorkspaces();
        }}
        onFallbackOvisLaunch={(payload) => {
          setNewSessionWs(null);
          setOvisFallbackDir(payload.cwd);
        }}
      />

      {ovisFallbackDir !== null && (
        <MachineContext.Provider value={localMachineId}>
          <NewSessionDialog
            open={true}
            machineName={localMachine?.name ?? localMachineId}
            defaultCwd={ovisFallbackDir}
            directory={ovisFallbackDir}
            lockDirectory={true}
            watching={watching}
            onClose={() => setOvisFallbackDir(null)}
            onCreated={(paneId, agentStarted) => {
              setOvisFallbackDir(null);
              if (agentStarted) actions.agentStarted(localMachineId, paneId);
              onSelect(localMachineId, paneId);
              void loadWorkspaces();
            }}
          />
        </MachineContext.Provider>
      )}
      <LoginToast
        onClosePane={(paneId) => {
          if (paneId) onSelect(localMachineId, paneId);
          actions.closePane?.();
        }}
      />
    </div>
  );
}
