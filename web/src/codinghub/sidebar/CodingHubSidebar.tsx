import "./sidebar.css";

import { useCallback, useEffect, useId, useMemo, useRef, useState } from "react";
import { ChevronDown, ChevronRight, FolderPlus, Search } from "lucide-react";

import type { Machine } from "../../../shared/machines.ts";
import type { HerdrPane } from "../../../shared/protocol.ts";
import { AgentMark } from "../../components/AgentMark.tsx";
import { AGENT_SVG_MARKS } from "../../components/agentSvgMarks.ts";
import { NewSessionDialog } from "../../components/NewSessionDialog.tsx";
import type { AppActions } from "../../lib/actions.ts";
import { copyText } from "../../lib/clipboard.ts";
import { useT } from "../../lib/i18n.ts";
import { MachineContext } from "../../lib/machineContext.tsx";
import { showPaneStatusNotification } from "../../lib/notifications.ts";
import { LaunchSessionModal } from "../session/LaunchSessionModal.tsx";
import { LoginToast } from "../login/LoginToast.tsx";
import { loginPoller } from "../login/loginPoller.ts";
import { useCodingHubStatus } from "../status/context.tsx";
import {
  isSeatNotConnectedSignal,
  pluginChatActionErrorDetail,
  triggerPluginChatAction,
} from "./api.ts";
import {
  assignPanesToWorkspaces,
  computeManagedGroupDotColor,
  computeWorkspacePendingCount,
  isShellSession,
  lookupCoreSeatStateEntry,
  resolveManagedSessionDot,
  resolveMemberForPane,
  resolveSpecialSeatState,
  sortWorkspaces,
} from "./logic.ts";
import { buildSeatDecisionState, buildSharedSeatBadges, makeSeatDismissKey, postDismissDecision, refreshSharedWorkspaces, useDismissedDecision, useLivePluginFeeds, useSharedWorkspaces, useSyncDecisionClear } from "../slots/activeSessionBadges.ts";
import { SeatBadgeGroup } from "./SeatBadgeGroup.tsx";
import { NewWorkspaceModal } from "./NewWorkspaceModal.tsx";
import { prefixSvgIds, usePluginChatSelection } from "./PluginChatView.tsx";
import { SessionHistoryModal } from "./SessionHistoryModal.tsx";
import { SessionRow } from "./SessionRow.tsx";
import { isSafeInlineSvg } from "./svgGuard.ts";
import { TeamConfigModal } from "./TeamConfigModal.tsx";
import type { CodingHubWorkspace, PluginChatFeedInfo, PluginChatSeat, PluginChatSeatCopyAction, SelectedPluginSeat } from "./types.ts";
import { WorkspaceMenu } from "./WorkspaceMenu.tsx";

export { isSafeInlineSvg, prefixSvgIds };

export interface CodingHubSidebarProps {
  machines: readonly Machine[];
  selectedMachineId: string;
  selectedPaneId: string | null;
  actions: AppActions;
  watching?: boolean;
  filterQuery?: string;
  onSelect: (machineId: string, paneId: string | null) => void;
  selectedPluginSeat?: SelectedPluginSeat | null;
  onSelectPluginSeat?: (next: SelectedPluginSeat | null) => void;
}


interface PluginSeatRowProps {
  feed: PluginChatFeedInfo;
  seat: PluginChatSeat;
  selected: boolean;
  dir?: string;
  position?: string;
  memberEngine?: string;
  onOpen: (feed: PluginChatFeedInfo, seat: PluginChatSeat) => void;
}

const HAND_PORTED_AGENT_MARKS = new Set(["claude", "codex", "cursor"]);

export function resolvePluginSeatAgent(seat: PluginChatSeat, memberEngine?: string): string | null {
  const candidates = [seat.engine, seat.engineLabel, memberEngine];
  for (const raw of candidates) {
    const norm = raw?.trim().toLowerCase() ?? "";
    if (!norm) continue;
    if (norm.includes("gemini")) return "gemini";
    if (HAND_PORTED_AGENT_MARKS.has(norm) || Object.hasOwn(AGENT_SVG_MARKS, norm)) return norm;
  }
  return null;
}

export function resolvePluginSeatPosition(seat: PluginChatSeat, memberPosition?: string): string | null {
  const direct = seat.position?.trim() || memberPosition?.trim();
  return direct || null;
}

export function PluginSeatRow({ feed, seat, selected, dir, position, memberEngine, onOpen }: PluginSeatRowProps) {
  const t = useT();
  const prefix = useId().replace(/[^\w-]/g, "");
  const [menuOpen, setMenuOpen] = useState(false);
  const [routeMenuOpen, setRouteMenuOpen] = useState(false);
  const [hoverVisible, setHoverVisible] = useState(false);
  const [copyState, setCopyState] = useState<"idle" | "copied" | "failed">("idle");
  const [copiedActionNotice, setCopiedActionNotice] = useState<string | null>(null);
  const [busyAction, setBusyAction] = useState<string | null>(null);
  const [dismissBusy, setDismissBusy] = useState(false);
  const rowRef = useRef<HTMLDivElement | null>(null);
  const menuWrapRef = useRef<HTMLDivElement | null>(null);
  const hoverTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const copyTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const actionCopyTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const prevNeedsDecisionRef = useRef(false);
  const rowKey = `${feed.name}:${seat.id}`;
  const iconSvg = seat.iconSvg?.trim() ?? "";
  const online = seat.status === "online" || seat.status === "running";
  const iconHtml = isSafeInlineSvg(iconSvg) ? prefixSvgIds(iconSvg, prefix) : null;
  const resolvedAgent = iconHtml === null ? resolvePluginSeatAgent(seat, memberEngine) : null;
  const resolvedPosition = resolvePluginSeatPosition(seat, position);
  const displayLabel = resolvedPosition && !seat.label.startsWith(`[${resolvedPosition}]`)
    ? `[${resolvedPosition}] ${seat.label}`
    : seat.label;
  const needsAttention = seat.needsAttention === true || (seat.pendingActionsCount ?? 0) > 0;
  const seatKey = makeSeatDismissKey("plugin", dir ?? "", seat.id || seat.label);
  const dismissedDecisionKey = useDismissedDecision(seatKey);
  const rawNeedsDecision = seat.needsDecision === true;
  const { decisionCount, currentDecisionKey, needsDecision, decisionQuestion } = buildSeatDecisionState({
    rawNeedsDecision, decisionCount: (seat as { decisionCount?: unknown }).decisionCount, decisionQuestion: seat.decisionQuestion, dismissedKey: dismissedDecisionKey,
  });
  const liveRoutes = Array.isArray(seat.liveRoutes) ? seat.liveRoutes : [];
  const copyActions = Array.isArray(seat.copyActions)
    ? seat.copyActions.filter((a) => a && typeof a.id === "string" && a.id && typeof a.label === "string" && a.label && typeof a.text === "string" && a.text)
    : [];
  const engineDisplay = seat.engineLabel || seat.engine || "—";
  const profileIdDisplay = typeof seat.profileId === "number" ? String(seat.profileId) : t("sidebar.pluginSeatUnbound");
  const accountDisplay = seat.account || t("sidebar.pluginSeatUnbound");

  useEffect(() => {
    return () => {
      if (hoverTimerRef.current !== null) clearTimeout(hoverTimerRef.current);
      if (copyTimerRef.current !== null) clearTimeout(copyTimerRef.current);
      if (actionCopyTimerRef.current !== null) clearTimeout(actionCopyTimerRef.current);
    };
  }, []);

  // D-133：需要决策首次出现（false -> true）时弹 1 次系统通知，持续为 true 期间不重复弹。
  useEffect(() => {
    const prev = prevNeedsDecisionRef.current;
    prevNeedsDecisionRef.current = needsDecision;
    if (prev === false && needsDecision) {
      const notificationTitle = decisionQuestion
        ? `${seat.label} · ${t("sidebar.needsDecision")}: ${decisionQuestion}`
        : `${seat.label} · ${t("sidebar.needsDecision")}`;
      void showPaneStatusNotification(
        `plugin:${feed.name}:${dir ?? ""}:${seat.id}`,
        notificationTitle,
        "blocked",
        () => onOpen(feed, seat),
      );
    }
  }, [needsDecision, decisionQuestion, seat.label, feed, seat, dir, onOpen, t]);

  useEffect(() => {
    if (!menuOpen) {
      setRouteMenuOpen(false);
      return;
    }
    setHoverVisible(false);
    const onDocDown = (e: MouseEvent) => {
      if (menuWrapRef.current && !menuWrapRef.current.contains(e.target as Node)) {
        setMenuOpen(false);
      }
    };
    document.addEventListener("mousedown", onDocDown);
    return () => document.removeEventListener("mousedown", onDocDown);
  }, [menuOpen]);

  const handleHoverEnter = () => {
    if (menuOpen) return;
    if (hoverTimerRef.current !== null) {
      clearTimeout(hoverTimerRef.current);
      hoverTimerRef.current = null;
    }
    setHoverVisible(true);
  };

  const handleHoverLeave = () => {
    if (hoverTimerRef.current !== null) clearTimeout(hoverTimerRef.current);
    hoverTimerRef.current = setTimeout(() => {
      setHoverVisible(false);
      hoverTimerRef.current = null;
    }, 120);
  };

  const handleCopySessionId = () => {
    const scheduleReset = () => {
      if (copyTimerRef.current !== null) clearTimeout(copyTimerRef.current);
      copyTimerRef.current = setTimeout(() => {
        setCopyState("idle");
        copyTimerRef.current = null;
      }, 2000);
    };
    void copyText(seat.id, null)
      .then((ok) => {
        setCopyState(ok ? "copied" : "failed");
        scheduleReset();
      })
      .catch(() => {
        setCopyState("failed");
        scheduleReset();
      });
  };

  const showActionNotice = (msg: string, ms = 2000) => {
    setCopiedActionNotice(msg);
    if (actionCopyTimerRef.current !== null) clearTimeout(actionCopyTimerRef.current);
    actionCopyTimerRef.current = setTimeout(() => {
      setCopiedActionNotice(null);
      actionCopyTimerRef.current = null;
    }, ms);
  };

  const describeSeatActionFailure = (source: unknown, mode: "prompt" | "seat"): string => {
    if (isSeatNotConnectedSignal(source)) {
      const mapped = t("sidebar.pluginSeatNotConnected");
      const detail = pluginChatActionErrorDetail(source);
      const detailIsCodeOnly = detail.toUpperCase() === "SEAT_NOT_CONNECTED";
      return detail && !detailIsCodeOnly && !mapped.includes(detail)
        ? `${mapped} (${detail})`
        : mapped;
    }
    const detail = pluginChatActionErrorDetail(source);
    if (mode === "prompt") {
      return detail
        ? t("sidebar.pluginSeatPromptSendFailedWithReason", { error: detail })
        : t("sidebar.pluginSeatPromptSendFailed");
    }
    return detail
      ? t("pluginChat.actionFailed", { error: detail })
      : t("sidebar.pluginSeatActionFailed");
  };

  const handleCopyAction = async (action: PluginChatSeatCopyAction) => {
    setMenuOpen(false);
    setRouteMenuOpen(false);
    let copied = false;
    try {
      if (typeof navigator !== "undefined" && navigator.clipboard && typeof navigator.clipboard.writeText === "function") {
        await navigator.clipboard.writeText(action.text);
        copied = true;
      }
    } catch {
      copied = false;
    }
    if (!copied && typeof document !== "undefined" && typeof document.execCommand === "function") {
      try {
        const ta = document.createElement("textarea");
        ta.value = action.text;
        ta.setAttribute("readonly", "1");
        ta.style.position = "fixed";
        ta.style.opacity = "0";
        document.body.appendChild(ta);
        ta.select();
        copied = document.execCommand("copy");
        document.body.removeChild(ta);
      } catch {
        copied = false;
      }
    }
    if (copied) {
      showActionNotice(t("sidebar.copied"));
    }
  };

  const handleSendPromptAction = async (action: PluginChatSeatCopyAction) => {
    setMenuOpen(false);
    setRouteMenuOpen(false);
    if (busyAction !== null || !seat.capabilities.canSend) return;
    setBusyAction(`prompt:${action.id}`);
    try {
      const res = await triggerPluginChatAction(feed.name, {
        action: "send_message",
        seatId: seat.id,
        text: action.text,
        ...(dir ? { dir } : {}),
      });
      if (res.ok && res.sent !== false) {
        showActionNotice(t("sidebar.pluginSeatPromptSent"), 2000);
      } else {
        showActionNotice(describeSeatActionFailure(res, "prompt"), 4000);
      }
    } catch (err) {
      showActionNotice(describeSeatActionFailure(err, "prompt"), 4000);
    } finally {
      setBusyAction(null);
    }
  };

  useSyncDecisionClear(seatKey, rawNeedsDecision);
  const handleDismissDecision = async () => {
    if (dismissBusy || !currentDecisionKey) return;
    setDismissBusy(true);
    try { await postDismissDecision({ seatKey, decisionKey: currentDecisionKey, projectRoot: dir ?? "", seat: resolvedPosition ?? seat.id }); }
    finally { setDismissBusy(false); }
  };

  const handleSeatAction = async (
    action: "reload_tab" | "reopen_tab" | "close_tab" | "refresh" | "switch_route",
    profileId?: number,
  ) => {
    setMenuOpen(false);
    setRouteMenuOpen(false);
    if (busyAction !== null) return;
    setBusyAction(action);
    try {
      const res = await triggerPluginChatAction(feed.name, {
        action,
        seatId: seat.id,
        ...(action === "switch_route" && typeof profileId === "number" ? { profileId } : {}),
        ...(dir ? { dir } : {}),
      });
      if (!res.ok) {
        showActionNotice(describeSeatActionFailure(res, "seat"), 4000);
      }
    } catch (err) {
      showActionNotice(describeSeatActionFailure(err, "seat"), 4000);
    } finally {
      setBusyAction(null);
    }
  };

  const badgeItems = buildSharedSeatBadges({ t, needsPermission: needsAttention, needsDecision, decisionCount, decisionQuestion, dismissDisabled: dismissBusy, onDismissDecision: () => void handleDismissDecision() });
  const splitSeatLabel = Boolean(resolvedPosition && !seat.label.startsWith("["));

  return (
    <div
      ref={rowRef}
      className={`ch-sb-plugin-seat-row${selected ? " is-selected" : ""}${menuOpen ? " is-menu-open" : ""}`}
      data-plugin-seat-row={rowKey}
      data-plugin-seat-status={seat.status}
      data-has-badges={badgeItems.length > 0 ? "1" : "0"}
      onClick={() => onOpen(feed, seat)}
      onMouseEnter={handleHoverEnter}
      onMouseOver={handleHoverEnter}
      onMouseLeave={handleHoverLeave}
      onMouseOut={(e) => {
        const rt = e.relatedTarget as Node | null;
        if (rt && rowRef.current?.contains(rt)) return;
        handleHoverLeave();
      }}
    >
      <button
        type="button"
        className="ch-sb-plugin-seat-main"
        aria-label={t("sidebar.pluginSeatAria", { label: seat.label })}
        onClick={(e) => {
          e.stopPropagation();
          onOpen(feed, seat);
        }}
      >
        {iconHtml !== null ? (
          <span
            className="ch-sb-plugin-seat-icon"
            data-plugin-seat-icon="1"
            style={{ width: 15, height: 15 }}
            aria-hidden="true"
            dangerouslySetInnerHTML={{ __html: iconHtml }}
          />
        ) : resolvedAgent !== null ? (
          <span
            className="ch-sb-plugin-seat-icon"
            data-plugin-seat-icon="agent"
            data-plugin-seat-agent={resolvedAgent}
            style={{ width: 15, height: 15 }}
            aria-hidden="true"
          >
            <AgentMark agent={resolvedAgent} size={15} />
          </span>
        ) : (
          <span
            className="ch-sb-plugin-seat-icon"
            data-plugin-seat-icon="fallback"
            style={{ width: 15, height: 15 }}
            aria-hidden="true"
          >
            <svg viewBox="0 0 24 24" width={15} height={15} fill="none" stroke="currentColor" strokeWidth={1.8} strokeLinecap="round" strokeLinejoin="round">
              <rect x="3" y="4" width="18" height="16" rx="2" />
              <path d="M3 9h18" />
            </svg>
          </span>
        )}
        <span className="ch-sb-plugin-seat-label">
          {splitSeatLabel ? (
            <>
              <span className="ch-sb-seat-pos">{`[${resolvedPosition}] `}</span>
              <span className="ch-sb-seat-name">{seat.label}</span>
            </>
          ) : (
            displayLabel
          )}
        </span>
      </button>

      <div className="ch-sb-plugin-seat-tail">
        <span className="ch-sb-plugin-seat-tail-default">
          {badgeItems.length > 0 && <SeatBadgeGroup items={badgeItems} rowRef={rowRef} />}
          <span className={`ch-sb-plugin-seat-dot ${online ? "is-online" : "is-offline"}`} aria-hidden="true" />
        </span>
        <div
          className="ch-sb-menu-wrap ch-sb-plugin-seat-tail-hover"
          ref={menuWrapRef}
          onClick={(e) => e.stopPropagation()}
        >
          <button
            type="button"
            className="ch-sb-icon-btn"
            data-plugin-seat-menu-btn={rowKey}
            aria-label={t("sidebar.pluginSeatMenuAria", { label: seat.label })}
            aria-expanded={menuOpen}
            disabled={busyAction !== null}
            onClick={(e) => {
              e.stopPropagation();
              setMenuOpen((v) => !v);
            }}
          >
            …
          </button>
          {menuOpen && (
            <div className="ch-sb-menu" role="menu" data-plugin-seat-menu={rowKey}>
              <button
                type="button"
                role="menuitem"
                className="ch-sb-menu-item"
                data-plugin-seat-action="reload_tab"
                disabled={busyAction !== null}
                onClick={() => void handleSeatAction("reload_tab")}
              >
                {t("sidebar.pluginSeatReloadTab")}
              </button>
              <button
                type="button"
                role="menuitem"
                className="ch-sb-menu-item"
                data-plugin-seat-action="reopen_tab"
                disabled={busyAction !== null}
                onClick={() => void handleSeatAction("reopen_tab")}
              >
                {t("sidebar.pluginSeatReopenTab")}
              </button>
              <button
                type="button"
                role="menuitem"
                className="ch-sb-menu-item"
                data-plugin-seat-action="close_tab"
                disabled={busyAction !== null}
                onClick={() => void handleSeatAction("close_tab")}
              >
                {t("sidebar.pluginSeatCloseTab")}
              </button>
              {needsDecision && (
                <button
                  type="button"
                  role="menuitem"
                  className="ch-sb-menu-item"
                  data-plugin-seat-action="dismiss-decision"
                  disabled={dismissBusy}
                  onClick={() => {
                    setMenuOpen(false);
                    void handleDismissDecision();
                  }}
                >
                  {`${t("sidebar.needsDecision")} ×`}
                </button>
              )}
              <button
                type="button"
                role="menuitem"
                className="ch-sb-menu-item"
                data-plugin-seat-action="refresh"
                disabled={busyAction !== null}
                onClick={() => void handleSeatAction("refresh")}
              >
                {t("sidebar.pluginSeatResync")}
              </button>
              <div className="ch-sb-menu-sep" role="separator" />
              <button
                type="button"
                role="menuitem"
                className="ch-sb-menu-item"
                data-plugin-seat-route-toggle="1"
                aria-expanded={routeMenuOpen}
                disabled={busyAction !== null}
                onClick={() => setRouteMenuOpen((v) => !v)}
              >
                {t("sidebar.pluginSeatSwitchRoute")}
              </button>
              {routeMenuOpen && (
                <div className="ch-sb-plugin-route-list" data-plugin-seat-route-list="1">
                  {liveRoutes.length === 0 ? (
                    <span className="ch-sb-plugin-route-empty" data-plugin-seat-route-empty="1">
                      {t("sidebar.pluginSeatSwitchRouteEmpty")}
                    </span>
                  ) : (
                    liveRoutes.map((route) => {
                      const isCurrent = seat.profileId === route.profileId;
                      const label = route.account
                        ? `Profile #${route.profileId} · ${route.account}`
                        : `Profile #${route.profileId}`;
                      return (
                        <button
                          key={route.profileId}
                          type="button"
                          role="menuitem"
                          className={`ch-sb-menu-item ch-sb-plugin-route-item${isCurrent ? " is-current" : ""}`}
                          data-plugin-seat-route-option={String(route.profileId)}
                          disabled={busyAction !== null}
                          onClick={() => void handleSeatAction("switch_route", route.profileId)}
                        >
                          <span>{isCurrent ? "✓ " : ""}{label}</span>
                        </button>
                      );
                    })
                  )}
                </div>
              )}
              {copyActions.length > 0 && (
                <>
                  <div className="ch-sb-menu-sep" role="separator" />
                  {copyActions.map((action) =>
                    action.mode === "send" ? (
                      <button
                        key={action.id}
                        type="button"
                        role="menuitem"
                        className="ch-sb-menu-item"
                        data-plugin-seat-send-action={action.id}
                        disabled={busyAction !== null || !seat.capabilities.canSend}
                        onClick={() => void handleSendPromptAction(action)}
                      >
                        {action.label}
                      </button>
                    ) : (
                      <button
                        key={action.id}
                        type="button"
                        role="menuitem"
                        className="ch-sb-menu-item"
                        data-plugin-seat-copy-action={action.id}
                        disabled={busyAction !== null}
                        onClick={() => void handleCopyAction(action)}
                      >
                        {action.label}
                      </button>
                    ),
                  )}
                </>
              )}
            </div>
          )}
          {copiedActionNotice && (
            <span className="ch-sb-plugin-seat-copied-hint" role="status" data-plugin-seat-copied-toast="1">
              {copiedActionNotice}
            </span>
          )}
        </div>
      </div>

      {hoverVisible && !menuOpen && (
        <div
          className="ch-sb-hover-card ch-sb-plugin-seat-hover-card"
          role="tooltip"
          data-plugin-seat-hover-card="1"
          onClick={(e) => e.stopPropagation()}
          onMouseEnter={handleHoverEnter}
          onMouseLeave={handleHoverLeave}
        >
          <div className="ch-sb-hover-title">{t("sidebar.pluginSeatHoverTitle")}</div>
          <span className="ch-sb-plugin-seat-hover-row">
            {t("sidebar.pluginSeatHoverEngine")}: <strong data-plugin-seat-hover-engine="1">{engineDisplay}</strong>
          </span>
          <span className="ch-sb-plugin-seat-hover-row">
            {t("sidebar.pluginSeatHoverProfileId")}: <strong data-plugin-seat-hover-profile="1">{profileIdDisplay}</strong>
          </span>
          <span className="ch-sb-plugin-seat-hover-row">
            {t("sidebar.pluginSeatHoverEmail")}: <strong data-plugin-seat-hover-account="1">{accountDisplay}</strong>
          </span>
          <span className="ch-sb-plugin-seat-hover-row ch-sb-plugin-seat-hover-sid">
            <span>
              {t("sidebar.pluginSeatHoverSessionId")}: <code data-plugin-seat-hover-session-id="1">{seat.id}</code>
            </span>
            <button
              type="button"
              className="ch-sb-plugin-seat-copy-btn"
              data-plugin-seat-copy-id="1"
              onClick={(e) => {
                e.stopPropagation();
                handleCopySessionId();
              }}
            >
              {copyState === "copied"
                ? t("sidebar.pluginSeatCopiedSessionId")
                : copyState === "failed"
                  ? t("sidebar.pluginSeatCopyFailed")
                  : t("sidebar.pluginSeatCopySessionId")}
            </button>
          </span>
        </div>
      )}
    </div>
  );
}

export function CodingHubSidebar({
  machines,
  selectedMachineId,
  selectedPaneId,
  actions,
  watching = false,
  filterQuery = "",
  onSelect,
  selectedPluginSeat: selectedPluginSeatProp,
  onSelectPluginSeat: onSelectPluginSeatProp,
}: CodingHubSidebarProps) {
  const t = useT();
  const { activeRotates, alerts, coreSeatStates } = useCodingHubStatus();
  const { workspaces, loading } = useSharedWorkspaces();
  const [searchText, setSearchText] = useState("");
  const [navOpen, setNavOpen] = useState(false);
  const [collapsedIds, setCollapsedIds] = useState<Set<string>>(() => new Set());
  const [highlightedWsId, setHighlightedWsId] = useState<string | null>(null);
  const [newWsOpen, setNewWsOpen] = useState(false);
  const [teamWs, setTeamWs] = useState<CodingHubWorkspace | null>(null);
  const [historyWs, setHistoryWs] = useState<CodingHubWorkspace | null>(null);
  const [newSessionWs, setNewSessionWs] = useState<CodingHubWorkspace | null>(null);
  const [ovisFallbackDir, setOvisFallbackDir] = useState<string | null>(null);
  const pluginChatCtx = usePluginChatSelection();
  const activePluginSeat = selectedPluginSeatProp !== undefined ? selectedPluginSeatProp : pluginChatCtx.selectedSeat;
  const selectPluginSeat = onSelectPluginSeatProp ?? pluginChatCtx.selectSeat;

  const navWrapRef = useRef<HTMLDivElement | null>(null);
  const groupRefs = useRef<Map<string, HTMLDivElement>>(new Map());
  const highlightTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  const loadWorkspaces = refreshSharedWorkspaces;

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

  const activeWorkspaceDir = useMemo(() => {
    if (selectedPaneId) {
      const pane = allPanes.find((item) => item.pane_id === selectedPaneId || item.terminal_id === selectedPaneId);
      if (pane) {
        const paneGroups = assignPanesToWorkspaces(orderedWorkspaces, [pane]);
        for (const [wsId, panes] of paneGroups) {
          if (panes.length === 0) continue;
          const ws = orderedWorkspaces.find((item) => item.id === wsId);
          if (ws?.dir) return ws.dir;
        }
      }
    }
    return orderedWorkspaces.find((ws) => ws.kind === "project")?.dir ?? orderedWorkspaces[0]?.dir;
  }, [selectedPaneId, allPanes, orderedWorkspaces]);

  const projectDirs = useMemo(
    () => [...new Set(orderedWorkspaces.map((ws) => ws.dir).filter((d) => typeof d === "string" && d.trim() !== ""))],
    [orderedWorkspaces],
  );
  const chatFeedsByDir = useLivePluginFeeds(projectDirs);

  const prevPluginAttentionRef = useRef<Set<string>>(new Set());

  const openPluginSeat = useCallback(
    (feed: PluginChatFeedInfo, seat: PluginChatSeat, dir?: string) => {
      const seatDir = dir && dir.trim() !== "" ? dir : activeWorkspaceDir;
      selectPluginSeat({
        pluginName: feed.name,
        feedTitle: feed.title,
        feedReady: feed.ready,
        feedConnected: feed.connected,
        ...(typeof feed.bridgeRunning === "boolean" ? { bridgeRunning: feed.bridgeRunning } : {}),
        ...(typeof feed.extensionConnected === "boolean" ? { extensionConnected: feed.extensionConnected } : {}),
        feedHint: feed.hint,
        seat,
        ...(seatDir ? { dir: seatDir } : {}),
      });
    },
    [selectPluginSeat, activeWorkspaceDir],
  );

  useEffect(() => {
    const nextAttention = new Set<string>();
    for (const dir of projectDirs) {
      for (const feed of chatFeedsByDir[dir] ?? []) {
        for (const seat of feed.seats) {
          const key = `plugin:${feed.name}:${dir}:${seat.id}`;
          const curr = seat.needsAttention === true || (seat.pendingActionsCount ?? 0) > 0;
          if (curr) {
            nextAttention.add(key);
            if (!prevPluginAttentionRef.current.has(key)) {
              void showPaneStatusNotification(key, seat.label, "blocked", () => openPluginSeat(feed, seat, dir));
            }
          }
        }
      }
    }
    prevPluginAttentionRef.current = nextAttention;
  }, [chatFeedsByDir, projectDirs, openPluginSeat]);

  const handleSelectLocalPane = useCallback(
    (machineId: string, paneId: string | null) => {
      selectPluginSeat(null);
      onSelect(machineId, paneId);
    },
    [selectPluginSeat, onSelect],
  );

  // I-402：席位行挂到其所属项目分区（按 dir 取该项目自己的 feeds），选中切换不影响挂载。
  const renderSeatRows = (ws?: CodingHubWorkspace) => {
    if (!ws || !ws.dir) return null;
    const feeds = (chatFeedsByDir[ws.dir] ?? []).filter((feed) => feed.seats.length > 0);
    return feeds.flatMap((feed) =>
      feed.seats.map((seat) => {
        const matchedMember = ws.members?.find((m) => m.name === seat.id || m.name === seat.label);
        return (
          <PluginSeatRow
            key={`${feed.name}:${seat.id}`}
            feed={feed}
            seat={seat}
            selected={activePluginSeat?.pluginName === feed.name && activePluginSeat?.seat.id === seat.id}
            dir={ws.dir}
            position={matchedMember?.position ?? undefined}
            memberEngine={matchedMember?.engine ?? undefined}
            onOpen={(f, s) => openPluginSeat(f, s, ws.dir)}
          />
        );
      }),
    );
  };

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
          <>
            <div className="ch-sb-empty">{t("sidebar.noWorkspaces")}</div>
            {renderSeatRows()}
          </>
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

            const nonShellStates = enriched
              .filter((item) => !isShellSession(item.pane))
              .map((item) => {
                const paneExtra = item.pane as HerdrPane & {
                  address?: string | null;
                  id?: string | null;
                  paneId?: string | null;
                  term?: string | null;
                };
                const coreEntry = lookupCoreSeatStateEntry(coreSeatStates?.byTerminal, [
                  item.pane.pane_id,
                  item.pane.terminal_id,
                  item.pane.label,
                  paneExtra.address,
                  paneExtra.id,
                  paneExtra.paneId,
                  paneExtra.term,
                  item.member?.terminal,
                  item.member?.hcTerm,
                ]);
                const coreStateNorm = typeof coreEntry?.state === "string" ? coreEntry.state.trim().toLowerCase() : "";
                const rawDec = (coreEntry as { decisionCount?: unknown } | null)?.decisionCount;
                return {
                  color: resolveManagedSessionDot(coreEntry).color,
                  specialState: item.specialState,
                  needsPermission: coreStateNorm === "blocked",
                  needsDecision: coreEntry?.needsDecision === true,
                  decisionCount: typeof rawDec === "number" && Number.isFinite(rawDec) && rawDec > 0 ? Math.floor(rawDec) : 1,
                };
              });
            const groupDot = computeManagedGroupDotColor(nonShellStates);
            const pluginSeats = (chatFeedsByDir[ws.dir] ?? []).flatMap((feed) =>
              feed.seats.map((seat) => {
                const rawDec = (seat as { decisionCount?: unknown }).decisionCount;
                return {
                  needsAttention: seat.needsAttention === true || (seat.pendingActionsCount ?? 0) > 0,
                  needsDecision: seat.needsDecision === true,
                  decisionCount: typeof rawDec === "number" && Number.isFinite(rawDec) && rawDec > 0 ? Math.floor(rawDec) : 1,
                };
              }),
            );
            const pendingCount = computeWorkspacePendingCount({ localItems: nonShellStates, pluginSeats });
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
                  {isCollapsed && pendingCount > 0 && (
                    <span className="ch-sb-collapsed-pending" data-workspace-pending={pendingCount}>
                      {t("sidebar.collapsedPending", { count: pendingCount })}
                    </span>
                  )}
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
                  <>
                    {enriched.length === 0 ? (
                      <div className="ch-sb-empty">{t("sidebar.noSessions")}</div>
                    ) : (
                      enriched.map(({ pane, member, specialState }) => (
                        <SessionRow
                          key={pane.pane_id}
                          pane={pane}
                          workspace={ws}
                          member={member}
                          specialState={specialState}
                          selected={activePluginSeat === null && selectedMachineId === localMachineId && selectedPaneId === pane.pane_id}
                          watching={watching}
                          onSelect={() => handleSelectLocalPane(localMachineId, pane.pane_id)}
                          onChanged={() => void loadWorkspaces()}
                        />
                      ))
                    )}
                    {renderSeatRows(ws)}
                  </>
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
            handleSelectLocalPane(localMachineId, paneAddress);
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
              handleSelectLocalPane(localMachineId, paneId);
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
