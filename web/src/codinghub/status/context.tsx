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
  MailPaneState,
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
  activeMailState: {},
  alerts: [],
  lockedTerms: EMPTY_LOCKED,
  setOptimisticLock: () => {},
  clearOptimisticLock: () => {},
  refreshMailState: async () => {},
  refreshRotates: async () => {},
  dismissAlert: () => {},
  dismissedAlertKeys: EMPTY_DISMISSED,
};

const CodingHubStatusContext = createContext<CodingHubStatusContextValue>(DEFAULT_VALUE);

export function alertKeyOf(item: WatchdogAlertItem, index: number): string {
  return [item.project || item.dir || "", item.role || "", item.event || "", item.time || "", item.detail || item.message || String(index)].join("|");
}

export function CodingHubStatusProvider({ children }: { children: ReactNode }) {
  const [activeRotates, setActiveRotates] = useState<ActiveRotateEntry[]>([]);
  const [activePtyLocks, setActivePtyLocks] = useState<ActivePtyLockEntry[]>([]);
  const [activeMailState, setActiveMailState] = useState<Record<string, MailPaneState>>({});
  const [alerts, setAlerts] = useState<WatchdogAlertItem[]>([]);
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
    setActiveMailState({});
    setAlerts([]);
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
        return;
      }
      const j = (await r.json()) as {
        active?: ActiveRotateEntry[];
        locks?: ActivePtyLockEntry[];
      };
      if (!mountedRef.current) return;
      setActiveRotates(Array.isArray(j?.active) ? j.active : []);
      setActivePtyLocks(Array.isArray(j?.locks) ? j.locks : []);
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
      activeMailState,
      alerts,
      lockedTerms,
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
      activeMailState,
      alerts,
      lockedTerms,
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
