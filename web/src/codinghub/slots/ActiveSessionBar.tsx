import { useId, useLayoutEffect, useRef, useState, type MouseEvent, type ReactNode } from "react";
import { Cloud, Ellipsis, Pencil, Terminal, X } from "lucide-react";
import type { HerdrTab } from "../../../shared/protocol.ts";
import { MAX_LABEL_CHARS } from "../../../shared/labels.ts";
import { AgentMark } from "../../components/AgentMark.tsx";
import { ConfirmDialog } from "../../components/ConfirmDialog.tsx";
import { RowMenu, type RowMenuItem } from "../../components/RowMenu.tsx";
import { displayPaneTitle } from "../../components/Sidebar.tsx";
import { TabStrip, type TabStripProps } from "../../components/TabStrip.tsx";
import { ApiError } from "../../lib/api.ts";
import { focusWorkspaceListToggle } from "../../lib/focus.ts";
import { useT } from "../../lib/i18n.ts";
import { useAppLayout, useMachineApi, useMachineId } from "../../lib/machineContext.tsx";
import { usePaneLocked } from "../../lib/paneLocks.ts";
import { useSidebarActivity } from "../../lib/sidebarActivity.tsx";
import { knownStatus, paneStatus, type KnownStatus } from "../../lib/status.ts";
import { customTabLabel, tabLabel } from "../../lib/tabName.ts";
import { HIDE_UPSTREAM } from "../config.ts";
import { assignPanesToWorkspaces, extractRotateRoleLabel, findActiveRotateForPane, isShellSession, lookupCoreSeatStateEntry, resolveManagedSessionDot, resolveMemberForPane, resolveSpecialSeatState, type CoreSeatStateLike, type SessionDotColor } from "../sidebar/logic.ts";
import { isSafeInlineSvg, prefixSvgIds, resolvePluginSeatAgent, resolvePluginSeatPosition } from "../sidebar/CodingHubSidebar.tsx";
import { usePluginChatSelection } from "../sidebar/PluginChatView.tsx";
import { SeatBadgeGroup } from "../sidebar/SeatBadgeGroup.tsx";
import { SessionStatusDot } from "../sidebar/SessionRow.tsx";
import type { PluginChatSeat, SpecialSeatState } from "../sidebar/types.ts";
import { useCodingHubStatus } from "../status/context.tsx";
import { buildSeatDecisionState, buildSharedSeatBadges, makeSeatDismissKey, postDismissDecision, useDismissedDecision, useLivePluginFeeds, useSharedWorkspaces, useSyncDecisionClear } from "./activeSessionBadges.ts";

export interface ActivePluginSeatInfo { id?: string | null; position?: string | null; dir?: string | null; label: string; status?: string | null; needsAttention?: boolean; needsDecision?: boolean; decisionQuestion?: string | null; decisionCount?: number; agent?: string | null; iconSvg?: string | null; }
export interface ActiveSessionBarProps extends TabStripProps { pluginSeat?: ActivePluginSeatInfo | null; seatName?: string | null; fallbackName?: string | null; specialState?: SpecialSeatState; }
export const stripRandomSuffix = (name: string): string => name.replace(/-r[0-9a-f]{6}$/i, "");
export const resolveSessionDisplayName = (opts: { seatName?: string | null; fallbackName?: string | null }): string => stripRandomSuffix((typeof opts.seatName === "string" ? opts.seatName.trim() : "") || (typeof opts.fallbackName === "string" ? opts.fallbackName.trim() : ""));
export function resolveActiveSessionStatus(opts: { shellMode: boolean; coreEntry: CoreSeatStateLike | null; isPluginSeat?: boolean; pluginStatus?: string | null }): { color: SessionDotColor; hoverReason: string | null } {
  if (opts.isPluginSeat) { const raw = (opts.pluginStatus ?? "").trim().toLowerCase(); return { color: raw === "online" || raw === "running" ? "green" : "gray", hoverReason: raw || "offline" }; }
  return opts.shellMode ? { color: "gray", hoverReason: null } : resolveManagedSessionDot(opts.coreEntry);
}

export function ActiveSessionBar(props: ActiveSessionBarProps) {
  const { snapshot, workspace, selectedPane, onSelectPane, paneActions, renameRequest = null, onRenameHandled, closeRequest = null, onCloseHandled, end, closable = true, pluginSeat: pluginSeatProp, seatName: seatNameProp, fallbackName: fallbackNameProp, specialState: specialStateProp } = props;
  const t = useT(), iconPrefix = useId().replace(/[^\w-]/g, "");
  const machineId = useMachineId();
  const activity = useSidebarActivity();
  const paneLocked = usePaneLocked(machineId);
  const { closeTab, renameTab } = useMachineApi();
  const { rename: renameOffered } = useAppLayout();
  const { coreSeatStates, overThresholds, activeRotates, alerts } = useCodingHubStatus();
  const { selectedSeat } = usePluginChatSelection();
  const barRef = useRef<HTMLDivElement | null>(null);
  const closingRef = useRef(new Set<string>());
  const latestRef = useRef({ machineId, workspaceId: workspace.workspace_id, paneId: selectedPane.pane_id });
  latestRef.current = { machineId, workspaceId: workspace.workspace_id, paneId: selectedPane.pane_id };
  const { workspaces: chWorkspaces } = useSharedWorkspaces();
  const [menuAnchor, setMenuAnchor] = useState<HTMLElement | null>(null), [editing, setEditing] = useState<string | null>(null);
  const [confirm, setConfirm] = useState<{ tab: HerdrTab; title: string; body: string; confirmActiveSeat?: boolean } | null>(null), [error, setError] = useState<string | null>(null), [dismissBusy, setDismissBusy] = useState(false);
  const watchDirs = !end && pluginSeatProp === undefined && selectedSeat?.dir ? [selectedSeat.dir] : [], liveFeedsByDir = useLivePluginFeeds(watchDirs);
  const liveSeat: PluginChatSeat | null = selectedSeat ? (selectedSeat.dir ? (liveFeedsByDir[selectedSeat.dir] ?? []).find((f) => f.name === selectedSeat.pluginName)?.seats.find((s) => s.id === selectedSeat.seat.id) : null) ?? selectedSeat.seat : null;
  const pluginSeat: ActivePluginSeatInfo | null = pluginSeatProp !== undefined ? pluginSeatProp : !end && selectedSeat && liveSeat ? { id: liveSeat.id, position: liveSeat.position ?? null, dir: selectedSeat.dir ?? null, label: liveSeat.label, status: liveSeat.status, needsAttention: liveSeat.needsAttention === true || (liveSeat.pendingActionsCount ?? 0) > 0, needsDecision: liveSeat.needsDecision === true, decisionQuestion: liveSeat.decisionQuestion ?? null, decisionCount: (liveSeat as { decisionCount?: number }).decisionCount, agent: liveSeat.engine ?? null, iconSvg: liveSeat.iconSvg ?? null } : null;
  const isPluginSeat = pluginSeat !== null, sessionKey = `${machineId}:${selectedPane.pane_id}:${isPluginSeat ? (pluginSeat.id || pluginSeat.label) : ""}`;
  useLayoutEffect(() => { setEditing(null); setMenuAnchor(null); setConfirm(null); setError(null); }, [sessionKey]);
  const chWs = isPluginSeat ? (pluginSeat.dir ? chWorkspaces.find((w) => w.dir === pluginSeat.dir) ?? null : null) : (() => { for (const [id, panes] of assignPanesToWorkspaces(chWorkspaces, [selectedPane])) if (panes.length > 0) return chWorkspaces.find((w) => w.id === id) ?? null; return null; })();
  const member = !isPluginSeat && chWs ? resolveMemberForPane(chWs, selectedPane) : null, pluginMember = isPluginSeat && chWs ? chWs.members?.find((m) => m.name === pluginSeat.id || m.name === pluginSeat.label) ?? null : null;
  const projectRoot = isPluginSeat ? (pluginSeat.dir ?? "") : (chWs?.dir ?? ""), tabs = snapshot.tabs.filter((tab) => tab.workspace_id === workspace.workspace_id), activeTab = tabs.find((tab) => tab.tab_id === selectedPane.tab_id) ?? null;
  const shellMode = !isPluginSeat && isShellSession(selectedPane), paneExtra = selectedPane as typeof selectedPane & { address?: string | null; id?: string | null; paneId?: string | null; term?: string | null; name?: string | null };
  const paneKeys = [selectedPane.pane_id, selectedPane.terminal_id, selectedPane.label, paneExtra.address, paneExtra.id, paneExtra.paneId, paneExtra.term, paneExtra.name].filter((v): v is string => typeof v === "string" && v.trim() !== "" && v.trim() !== "—").map((v) => v.trim());
  const coreEntry = isPluginSeat || shellMode ? null : lookupCoreSeatStateEntry(coreSeatStates?.byTerminal, paneKeys), dotInfo = resolveActiveSessionStatus({ shellMode, coreEntry, isPluginSeat, pluginStatus: pluginSeat?.status });
  const roleLabel = extractRotateRoleLabel(selectedPane), seatRole = member?.name || roleLabel;
  const displayName = resolveSessionDisplayName({ seatName: isPluginSeat ? pluginSeat.label : (seatNameProp ?? (seatRole || null)), fallbackName: fallbackNameProp ?? (activeTab ? customTabLabel(activeTab, tabs.indexOf(activeTab) + 1) : null) ?? displayPaneTitle(selectedPane) });
  const activeRotate = isPluginSeat ? null : findActiveRotateForPane({ activeRotates, workspaceDir: projectRoot || undefined, pane: selectedPane });
  const specialState: SpecialSeatState = specialStateProp ?? (!isPluginSeat && chWs ? resolveSpecialSeatState({ workspace: chWs, member, pane: selectedPane, activeRotates, alerts }) : (activeRotate ? (activeRotate.lifecycle === "rotating_blocked" ? "rotating_blocked" : "rotating") : "none"));
  const isLocked = !activeTab || snapshot.panes.some((p) => p.tab_id === activeTab.tab_id && paneLocked(p.pane_id)), agent = isPluginSeat ? (pluginSeat.agent ?? null) : shellMode ? null : (selectedPane.display_agent || selectedPane.agent || null);
  const pluginIconSvg = isPluginSeat ? (pluginSeat.iconSvg?.trim() ?? "") : "", pluginIconHtml = pluginIconSvg && isSafeInlineSvg(pluginIconSvg) ? prefixSvgIds(pluginIconSvg, iconPrefix) : null;
  const pluginAgent = isPluginSeat && pluginIconHtml === null ? resolvePluginSeatAgent(liveSeat ?? { id: pluginSeat.id ?? "", label: pluginSeat.label, engine: pluginSeat.agent ?? undefined, status: pluginSeat.status ?? "offline", capabilities: { canSend: false } } as PluginChatSeat, pluginMember?.engine ?? undefined) : null;
  const needsPermission = isPluginSeat ? Boolean(pluginSeat.needsAttention) : (!shellMode && String(coreEntry?.state ?? "").trim().toLowerCase() === "blocked");
  const seatKey = isPluginSeat ? makeSeatDismissKey("plugin", projectRoot, pluginSeat.id || pluginSeat.label) : makeSeatDismissKey("local", projectRoot, member?.name || selectedPane.pane_id), dismissedKey = useDismissedDecision(seatKey);
  const rawNeedsDec = isPluginSeat ? Boolean(pluginSeat.needsDecision) : (!shellMode && coreEntry?.needsDecision === true);
  const { decisionCount, currentDecisionKey, needsDecision, decisionQuestion } = buildSeatDecisionState({ rawNeedsDecision: rawNeedsDec, decisionCount: isPluginSeat ? pluginSeat.decisionCount : (coreEntry as { decisionCount?: unknown } | null)?.decisionCount, decisionQuestion: isPluginSeat ? pluginSeat.decisionQuestion : coreEntry?.decisionQuestion, dismissedKey });
  useSyncDecisionClear(seatKey, rawNeedsDec);
  const keySet = new Set(paneKeys), overEntry = !isPluginSeat && Array.isArray(overThresholds) ? overThresholds.find((e) => e && ((e.address && keySet.has(e.address.trim())) || (e.hcTerm && keySet.has(e.hcTerm.trim())) || (e.dir && projectRoot && e.dir === projectRoot && e.role && seatRole && e.role === seatRole))) ?? null : null;
  const overTitle = overEntry ? (typeof overEntry.ratio === "number" && Number.isFinite(overEntry.ratio) ? `${t("session.state.contextOverThreshold")} (${Math.round(overEntry.ratio * 100)}%)` : t("session.state.contextOverThreshold")) : null;
  const pluginDismissSeat = isPluginSeat ? (resolvePluginSeatPosition(liveSeat ?? { id: pluginSeat.id ?? "", label: pluginSeat.label, position: pluginSeat.position ?? undefined, status: pluginSeat.status ?? "offline", capabilities: { canSend: false } } as PluginChatSeat, pluginMember?.position) ?? pluginSeat.id ?? pluginSeat.label) : "";
  const badgeItems = buildSharedSeatBadges({
    t, specialState, needsPermission, needsDecision, decisionCount, decisionQuestion, dismissDisabled: dismissBusy, overThresholdTitle: overTitle,
    onDismissDecision: () => { if (!currentDecisionKey || dismissBusy) return; setDismissBusy(true); void postDismissDecision({ seatKey, decisionKey: currentDecisionKey, projectRoot, seat: isPluginSeat ? pluginDismissSeat : (member?.name || roleLabel || displayName) }).finally(() => setDismissBusy(false)); },
  });

  const performClose = async (tab: HerdrTab, confirmActiveSeat = false) => {
    const cap = { machineId, ws: workspace.workspace_id, pane: selectedPane.pane_id }, key = JSON.stringify([cap.machineId, cap.ws, tab.tab_id]);
    if (closingRef.current.has(key)) return;
    closingRef.current.add(key);
    const idx = tabs.findIndex((e) => e.tab_id === tab.tab_id), beside = tabs[idx + 1] ?? tabs[idx - 1];
    try { await closeTab(tab.tab_id, confirmActiveSeat); } finally { closingRef.current.delete(key); }
    if (latestRef.current.machineId !== cap.machineId || latestRef.current.workspaceId !== cap.ws || latestRef.current.paneId !== cap.pane) return;
    if (!beside) { focusWorkspaceListToggle(); return; }
    const nextPane = snapshot.panes.find((p) => p.tab_id === beside.tab_id);
    if (nextPane) onSelectPane(nextPane.pane_id);
  };
  const requestClose = () => {
    if (isPluginSeat) { setError(t("topbar.pluginSeatCannotClose")); return; }
    if (!closable || !activeTab || isLocked) return;
    setError(null);
    const own = snapshot.panes.filter((p) => p.tab_id === activeTab.tab_id), [kPanes, kBusy, kLast] = ["{n} panes", "Closes {name}. An agent in it is still at work, and stops with the tab.", "Closes {name}. It is the last tab of {workspace}: the workspace closes with it, and the agents and shells in it stop."];
    const what = own.length === 1 && own[0] ? displayPaneTitle(own[0]) : t(kPanes, { n: own.length }), atWork = (s: KnownStatus) => s === "working" || s === "blocked" || s === "waiting", busy = own.some((p) => atWork(paneStatus(p)) || atWork(knownStatus(activity.status(machineId, p))));
    if (tabs.length > 1 && !busy) { void performClose(activeTab, false).catch((r: unknown) => r instanceof ApiError && r.status === 409 && r.code === "seat_active_confirm_required" ? setConfirm({ tab: activeTab, title: t("Close tab {name}?", { name: displayName }), body: r.detail, confirmActiveSeat: true }) : setError(t("Close failed: {reason}", { reason: r instanceof ApiError ? r.detail : String(r) }))); return; }
    setConfirm({ tab: activeTab, title: t("Close tab {name}?", { name: displayName }), body: tabs.length > 1 ? t(kBusy, { name: what }) : t(kLast, { name: what, workspace: workspace.label }) });
  };
  const beginRename = () => { if (isPluginSeat) { setError(t("topbar.pluginSeatCannotRename")); return; } if (closable && renameOffered && activeTab) setEditing(customTabLabel(activeTab, tabs.indexOf(activeTab) + 1) ?? displayName); };
  const saveRename = () => {
    if (!activeTab) return;
    const next = (editing ?? "").trim();
    if (!next) { setError(t("A tab needs a name.")); return; }
    setEditing(null);
    if (next !== tabLabel(activeTab, t, tabs.indexOf(activeTab) + 1)) void renameTab(activeTab.tab_id, next).catch((r: unknown) => setError(t("Rename failed: {reason}", { reason: r instanceof ApiError ? r.detail : String(r) })));
  };
  useLayoutEffect(() => { if (renameRequest !== null) { beginRename(); onRenameHandled?.(); } }, [renameRequest]);
  useLayoutEffect(() => { if (closeRequest !== null) { requestClose(); onCloseHandled?.(); } }, [closeRequest]);
  const menuItems: RowMenuItem[] = isPluginSeat ? [] : [...(paneActions?.(selectedPane.pane_id) ?? []), ...(renameOffered && closable ? [{ id: "rename-tab", label: t("Rename tab"), icon: Pencil, run: beginRename }] : []), ...(!isLocked && closable ? [{ id: "close-tab", label: t("Close tab"), icon: X, danger: true, run: requestClose }] : [])];
  return (
    <div ref={barRef} className="ch-topbar-session-bar" data-active-session-bar="1">
      <div className={`ch-topbar-chip${isPluginSeat ? " is-plugin-seat" : ""}`} data-session-chip={selectedPane.pane_id} data-plugin-seat={isPluginSeat ? "1" : "0"}>
        <span className="ch-topbar-chip-icon" aria-hidden="true">{isPluginSeat ? (pluginIconHtml !== null ? <span className="ch-sb-plugin-seat-icon" data-plugin-seat-icon="1" style={{ width: 14, height: 14 }} dangerouslySetInnerHTML={{ __html: pluginIconHtml }} /> : pluginAgent ? <AgentMark agent={pluginAgent} size={14} /> : <Cloud size={14} />) : agent ? <AgentMark agent={agent} size={14} /> : <Terminal size={14} />}</span>
        {editing !== null ? <input className="input tab-strip-rename ch-topbar-rename" aria-label={t("Tab name")} autoFocus maxLength={MAX_LABEL_CHARS} value={editing} onChange={(e) => setEditing(e.target.value)} onBlur={() => setEditing(null)} onKeyDown={(e) => { e.stopPropagation(); if (e.key === "Enter") saveRename(); if (e.key === "Escape") setEditing(null); }} /> : <span className="ch-topbar-chip-name" title={displayName}>{displayName}</span>}
        <SessionStatusDot color={dotInfo.color} hoverReason={dotInfo.hoverReason} />
        {menuItems.length > 0 && <button type="button" className="ch-topbar-chip-btn" data-chip-menu="1" aria-label={t("Actions for {tab}", { tab: displayName })} title={t("Actions for {tab}", { tab: displayName })} aria-haspopup="menu" aria-expanded={menuAnchor !== null} onClick={(e: MouseEvent<HTMLButtonElement>) => setMenuAnchor(menuAnchor ? null : e.currentTarget)}><Ellipsis aria-hidden="true" /></button>}
        {!isPluginSeat && closable && !isLocked && <button type="button" className="ch-topbar-chip-btn ch-topbar-chip-close" data-chip-close="1" aria-label={t("Close {tab}", { tab: displayName })} title={t("Close {tab}", { tab: displayName })} onClick={requestClose}><X aria-hidden="true" /></button>}
      </div>
      {badgeItems.length > 0 && <div className="ch-topbar-badges" data-topbar-badges="1"><SeatBadgeGroup items={badgeItems} rowRef={barRef} collapse={false} /></div>}
      {end !== undefined && <div className="tab-strip-end">{end}</div>}
      {error && <span className="tab-strip-error" role="alert">{error}</span>}
      {menuAnchor && <RowMenu anchor={menuAnchor} title={displayName} items={menuItems} align="start" onClose={() => setMenuAnchor(null)} />}
      {confirm && <ConfirmDialog title={confirm.title} body={confirm.body} confirmLabel={confirm.confirmActiveSeat ? t("Close anyway") : t("Close tab")} onConfirm={async () => { await performClose(confirm.tab, confirm.confirmActiveSeat === true); setConfirm(null); }} escalation={confirm.confirmActiveSeat ? undefined : { label: t("Close anyway"), code: "seat_active_confirm_required", run: async () => { await performClose(confirm.tab, true); setConfirm(null); } }} onClose={() => setConfirm(null)} />}
    </div>
  );
}
export const TopbarTabSlot = (props: TabStripProps): ReactNode => HIDE_UPSTREAM.tabStrip ? <ActiveSessionBar {...props} /> : <TabStrip {...props} />;
