import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from "react";
import {
  collectLockedTerms,
  OPTIMISTIC_LOCK_TTL_MS,
} from "./locks.ts";
import { ensureCodingHubStatusStyles } from "./styles.ts";
import type {
  ActivePtyLockEntry,
  ActiveRotateEntry,
  CodingHubStatusSnapshot,
  CoreSeatStatesSnapshot,
  MailPaneState,
  OverThresholdEntry,
  WatchdogAlertItem,
} from "./types.ts";

export interface CodingHubStatusContextValue extends CodingHubStatusSnapshot {
  setOptimisticLock: (term: string, ttlMs?: number) => void;
  clearOptimisticLock: (term?: string) => void;
  refreshMailState: () => Promise<void>;
  refreshRotates: () => Promise<void>;
  dismissAlert: (alertKey: string) => void;
  dismissedAlertKeys: ReadonlySet<string>;
}

const EMPTY_LOCKED = new Map();
const EMPTY_DISMISSED: ReadonlySet<string> = new Set();

const DEFAULT_VALUE: CodingHubStatusContextValue = {
  activeRotates: [],
  activePtyLocks: [],
  overThresholds: [],
  activeMailState: {},
  alerts: [],
  lockedTerms: EMPTY_LOCKED,
  coreSeatStates: null,
  setOptimisticLock: () => {},
  clearOptimisticLock: () => {},
  refreshMailState: async () => {},
  refreshRotates: async () => {},
  dismissAlert: () => {},
  dismissedAlertKeys: EMPTY_DISMISSED,
};

const SEAT_STATES_VISIBLE_POLL_MS = 2_000;
const SEAT_STATES_HIDDEN_POLL_MS = 10_000;
const SEAT_STATES_TIMEOUT_MS = 5_000;

const CodingHubStatusContext = createContext<CodingHubStatusContextValue>(DEFAULT_VALUE);

export function alertKeyOf(item: WatchdogAlertItem, index: number): string {
  return [item.project || item.dir || "", item.role || "", item.event || "", item.time || "", item.detail || item.message || String(index)].join("|");
}

export function CodingHubStatusProvider({ children }: { children: ReactNode }) {
  const [activeRotates, setActiveRotates] = useState<ActiveRotateEntry[]>([]);
  const [activePtyLocks, setActivePtyLocks] = useState<ActivePtyLockEntry[]>([]);
  const [overThresholds, setOverThresholds] = useState<OverThresholdEntry[]>([]);
  const [activeMailState, setActiveMailState] = useState<Record<string, MailPaneState>>({});
  const [alerts, setAlerts] = useState<WatchdogAlertItem[]>([]);
  const [coreSeatStates, setCoreSeatStates] = useState<CoreSeatStatesSnapshot | null>(null);
  const [optimisticRevision, setOptimisticRevision] = useState(0);
  const [dismissedAlertKeys, setDismissedAlertKeys] = useState<Set<string>>(() => new Set());
  const optimisticLocksRef = useRef<Map<string, number>>(new Map());
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    ensureCodingHubStatusStyles();
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const clearAllOnUnauthorized = useCallback(() => {
    if (!mountedRef.current) return;
    optimisticLocksRef.current.clear();
    setActiveRotates([]);
    setActivePtyLocks([]);
    setOverThresholds([]);
    setActiveMailState({});
    setAlerts([]);
    setCoreSeatStates(null);
    setOptimisticRevision((n) => n + 1);
  }, []);

  const refreshMailState = useCallback(async () => {
    try {
      const r = await fetch("/_portal/api/mail/state");
      if (!mountedRef.current) return;
      if (r.status === 401) {
        clearAllOnUnauthorized();
        return;
      }
      if (!r.ok) {
        setActiveMailState({});
        return;
      }
      const j = (await r.json()) as { panes?: Record<string, MailPaneState> };
      if (!mountedRef.current) return;
      setActiveMailState(j && j.panes && typeof j.panes === "object" ? j.panes : {});
    } catch {
      // Network error: preserve last known state
    }
  }, [clearAllOnUnauthorized]);

  const refreshRotates = useCallback(async () => {
    try {
      const r = await fetch("/_portal/api/rotate/active");
      if (!mountedRef.current) return;
      if (r.status === 401) {
        clearAllOnUnauthorized();
        return;
      }
      if (!r.ok) {
        setActiveRotates([]);
        setActivePtyLocks([]);
        setActiveMailState({});
        setOverThresholds([]);
        return;
      }
      const j = (await r.json()) as {
        active?: ActiveRotateEntry[];
        locks?: ActivePtyLockEntry[];
        overThresholds?: OverThresholdEntry[];
      };
      if (!mountedRef.current) return;
      setActiveRotates(Array.isArray(j?.active) ? j.active : []);
      setActivePtyLocks(Array.isArray(j?.locks) ? j.locks : []);
      setOverThresholds(Array.isArray(j?.overThresholds) ? j.overThresholds : []);
    } catch {
      // Network error: preserve last known state
    }
    await refreshMailState();
  }, [clearAllOnUnauthorized, refreshMailState]);

  const refreshAlerts = useCallback(async () => {
    try {
      const r = await fetch("/_init/api/alerts");
      if (!mountedRef.current) return;
      if (r.status === 401) {
        clearAllOnUnauthorized();
        return;
      }
      if (!r.ok) return;
      const j = (await r.json()) as { alerts?: WatchdogAlertItem[] };
      if (!mountedRef.current) return;
      setAlerts(Array.isArray(j?.alerts) ? j.alerts : []);
    } catch {
      // Network error: preserve last known state
    }
  }, [clearAllOnUnauthorized]);

  const refreshCoreSeatStates = useCallback(async () => {
    const controller = typeof AbortController === "function" ? new AbortController() : null;
    const timeoutId = controller
      ? setTimeout(() => {
          controller.abort();
        }, SEAT_STATES_TIMEOUT_MS)
      : null;
    try {
      const r = await fetch("/_portal/api/seat-states", controller ? { signal: controller.signal } : undefined);
      if (!mountedRef.current) return;
      if (r.status === 401) {
        clearAllOnUnauthorized();
        return;
      }
      if (!r.ok) {
        setCoreSeatStates(null);
        return;
      }
      const j = (await r.json()) as Partial<CoreSeatStatesSnapshot> | null;
      if (!mountedRef.current) return;
      if (!j || j.ok !== true || !j.byTerminal || typeof j.byTerminal !== "object") {
        setCoreSeatStates(null);
        return;
      }
      setCoreSeatStates({
        ok: true,
        baselineReady: j.baselineReady === true,
        seq: typeof j.seq === "number" && Number.isFinite(j.seq) ? j.seq : 0,
        byTerminal: j.byTerminal,
      });
    } catch {
      if (mountedRef.current) setCoreSeatStates(null);
    } finally {
      if (timeoutId !== null) clearTimeout(timeoutId);
    }
  }, [clearAllOnUnauthorized]);

  useEffect(() => {
    void refreshRotates();
    void refreshAlerts();
    const rotateTimer = setInterval(() => {
      void refreshRotates();
    }, 2_000);
    const alertTimer = setInterval(() => {
      void refreshAlerts();
    }, 30_000);
    return () => {
      clearInterval(rotateTimer);
      clearInterval(alertTimer);
    };
  }, [refreshRotates, refreshAlerts]);

  useEffect(() => {
    let timer: ReturnType<typeof setInterval> | null = null;
    const getIntervalMs = () => {
      if (typeof document !== "undefined" && document.visibilityState === "hidden") {
        return SEAT_STATES_HIDDEN_POLL_MS;
      }
      return SEAT_STATES_VISIBLE_POLL_MS;
    };
    const stopTimer = () => {
      if (timer === null) return;
      clearInterval(timer);
      timer = null;
    };
    const restartTimer = () => {
      stopTimer();
      timer = setInterval(() => {
        void refreshCoreSeatStates();
      }, getIntervalMs());
    };
    const onVisibility = () => {
      if (typeof document !== "undefined" && document.visibilityState !== "hidden") {
        void refreshCoreSeatStates();
      }
      restartTimer();
    };
    void refreshCoreSeatStates();
    restartTimer();
    if (typeof document !== "undefined") {
      document.addEventListener("visibilitychange", onVisibility);
    }
    return () => {
      stopTimer();
      if (typeof document !== "undefined") {
        document.removeEventListener("visibilitychange", onVisibility);
      }
    };
  }, [refreshCoreSeatStates]);

  const setOptimisticLock = useCallback((term: string, ttlMs = OPTIMISTIC_LOCK_TTL_MS) => {
    if (!term) return;
    optimisticLocksRef.current.set(term, Date.now() + ttlMs);
    setOptimisticRevision((n) => n + 1);
  }, []);

  const clearOptimisticLock = useCallback((term?: string) => {
    if (term) optimisticLocksRef.current.delete(term);
    else optimisticLocksRef.current.clear();
    setOptimisticRevision((n) => n + 1);
  }, []);

  const dismissAlert = useCallback((key: string) => {
    setDismissedAlertKeys((prev) => {
      const next = new Set(prev);
      next.add(key);
      return next;
    });
  }, []);

  const lockedTerms = useMemo(
    () =>
      collectLockedTerms({
        activeRotates,
        activePtyLocks,
        optimisticLocks: optimisticLocksRef.current,
        activeMailState,
      }),
    [activeRotates, activePtyLocks, activeMailState, optimisticRevision],
  );

  const value = useMemo<CodingHubStatusContextValue>(
    () => ({
      activeRotates,
      activePtyLocks,
      overThresholds,
      activeMailState,
      alerts,
      lockedTerms,
      coreSeatStates,
      setOptimisticLock,
      clearOptimisticLock,
      refreshMailState,
      refreshRotates,
      dismissAlert,
      dismissedAlertKeys,
    }),
    [
      activeRotates,
      activePtyLocks,
      overThresholds,
      activeMailState,
      alerts,
      lockedTerms,
      coreSeatStates,
      setOptimisticLock,
      clearOptimisticLock,
      refreshMailState,
      refreshRotates,
      dismissAlert,
      dismissedAlertKeys,
    ],
  );

  return (
    <CodingHubStatusContext.Provider value={value}>
      {children}
    </CodingHubStatusContext.Provider>
  );
}

export function useCodingHubStatus(): CodingHubStatusContextValue {
  return useContext(CodingHubStatusContext);
}
