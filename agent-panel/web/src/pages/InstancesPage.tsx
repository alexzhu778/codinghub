import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  ArrowLeftRight,
  Clock,
  Copy,
  FolderOpen,
  History,
  Layers,
  Loader2,
  Play,
  Plus,
  RefreshCw,
  RotateCw,
  Search,
  Skull,
  Terminal,
  TerminalSquare,
  Trash2,
  X,
} from 'lucide-react';
import { api, ApiError } from '../api/client';
import {
  AGENTS,
  formatDateTime,
  supportsIsolatedProfileSwitch,
} from '../constants/agents';
import type {
  AgentKind,
  DiscoveredSession,
  InstanceView,
  SubcliPoolEntry,
} from '../types/api';
import { copyTextToClipboard } from '../utils/clipboard';
import { translateText, useT } from '../i18n';
import { AgentBadge, InstanceStatusIndicator } from '../components/AgentBadge';
import { AgentBrandIcon } from '../components/AgentIcons';
import { ConfirmModal } from '../components/ConfirmModal';
import {
  ResumeSessionModal,
  type ResumeSessionModalTarget,
} from '../components/modals/ResumeSessionModal';
import {
  getInstanceLockState,
  TerminalDrawer,
} from '../components/TerminalDrawer';
import { useToast } from '../components/Toast';

interface InstancesPageProps {
  onOpenLaunchModal: () => void;
  refreshSignal: number;
}

type InstancesSubTab = 'running' | 'subclis' | 'sessions';

// 049（T177/D-016）：ZCode 收口——会话列表与实例切换目标不再包含 zcode
const SESSION_AGENTS: AgentKind[] = [
  'antigravity',
  'claude',
  'codex',
  'pi',
  'kimi',
];
const AUTO_GENERATED_NAME_RE = /^[a-z0-9]+-[rs]-[a-z0-9-]+$/i;

function formatRunningTerminalLabel(
  name?: string | null,
  address?: string | null,
): string {
  const addr = (address || '').trim();
  const n = (name || '').trim();
  if (addr) {
    if (n && n !== addr && !AUTO_GENERATED_NAME_RE.test(n)) {
      return `${addr} (${n})`;
    }
    return addr;
  }
  return n;
}

/** 从实例标签提取原 fullAccess 设置（不硬编码 true；缺失时交由后端按实例原态保持） */
const resolveInstanceFullAccess = (
  inst?: InstanceView | null,
): boolean | undefined => {
  const raw =
    inst?.labels?.['codinghub.full_access'] ??
    inst?.labels?.['agent_panel.full_access'] ??
    inst?.labels?.['full_access'];
  if (raw === 'true' || raw === '1') return true;
  if (raw === 'false' || raw === '0') return false;
  return undefined;
};

/** 会话新生（rotate）并发防撞：`rotating` / `rotating_blocked` 均视为锁定态 */
const isLifecycleLocked = (lifecycle?: string | null): boolean =>
  lifecycle === 'rotating' || lifecycle === 'rotating_blocked';

const lifecycleLockTitle = (
  lifecycle: string | null | undefined,
  action: string,
): string => {
  const label = translateText(action);
  return lifecycle === 'rotating_blocked'
    ? translateText('会话新生阻塞（rotating_blocked）：{action}已锁定，仅「重启会话 / 恢复会话」放行，请由 human/leader 介入解除', { action: label })
    : translateText('会话新生（rotating）进行中：{action}已锁定以防并发冲突，请等待新生完成或由 human 解除后再试', { action: label });
};

/** D3（D-034 第 6 点）：subcli 池元数据缺失时的统一展示回退。 */
const subcliRoleLabel = (role: string | null): string => {
  if (role === 'write') return translateText('写入');
  if (role === 'read') return translateText('只读');
  return role || '—';
};

const subcliParentLabel = (entry: SubcliPoolEntry): string => {
  const nativeId = entry.parentNativeId ? entry.parentNativeId.slice(0, 8) : '';
  const parts = [entry.parentName, entry.parentTerm, nativeId].filter(Boolean);
  return parts.length > 0 ? parts.join(' · ') : '—';
};

const subcliAttemptsLabel = (entry: SubcliPoolEntry): string => {
  if (entry.attempts == null) return '—';
  return translateText('尝试 {attempts} 次 · 打回 {reviewResumes} 次', {
    attempts: entry.attempts,
    reviewResumes: entry.reviewResumes ?? 0,
  });
};

/** 会话新生状态灯：圆角小方块 + 白色循环双箭头 SVG（rotating 蓝底 / rotating_blocked 红底） */
function LifecycleStatusLight({
  lifecycle,
}: {
  lifecycle?: 'rotating' | 'rotating_blocked' | string | null;
}) {
  if (lifecycle !== 'rotating' && lifecycle !== 'rotating_blocked') {
    return null;
  }
  const blocked = lifecycle === 'rotating_blocked';
  const title = blocked
    ? translateText('会话新生阻塞（rotating_blocked）：自动重试已暂停，仅「重启会话 / 恢复会话」放行，等待 human/leader 介入')
    : translateText('会话新生进行中（rotating）：写摘要与原壳切换全程，换号/恢复/删除/重启均已锁定');
  return (
    <span
      title={title}
      aria-label={title}
      className="inline-flex h-4 w-4 shrink-0 items-center justify-center rounded-[5px] text-white"
      style={{ backgroundColor: blocked ? '#dc2626' : '#2563eb' }}
    >
      <svg
        viewBox="0 0 24 24"
        fill="none"
        stroke="currentColor"
        strokeWidth={2.6}
        strokeLinecap="round"
        strokeLinejoin="round"
        className="h-2.5 w-2.5"
        aria-hidden="true"
      >
        <path d="M3 12a9 9 0 0 1 9-9 9.75 9.75 0 0 1 6.74 2.74L21 8" />
        <path d="M21 3v5h-5" />
        <path d="M21 12a9 9 0 0 1-9 9 9.75 9.75 0 0 1-6.74-2.74L3 16" />
        <path d="M8 16H3v5" />
      </svg>
    </span>
  );
}

export function InstancesPage({
  onOpenLaunchModal,
  refreshSignal,
}: InstancesPageProps) {
  const toast = useToast();
  const t = useT();
  const [subTab, setSubTab] = useState<InstancesSubTab>('running');

  // Tab 1: Running Instances state
  const [onlyManaged, setOnlyManaged] = useState(true);
  const [instances, setInstances] = useState<InstanceView[]>([]);
  const [loading, setLoading] = useState(true);
  const [activeTerminal, setActiveTerminal] = useState<InstanceView | null>(null);

  // D3（D-034 第 6 点）：subcli 子代理池只读视图（进入页面加载一次；可见时每 10 s 静默刷新）
  const [subcliPool, setSubcliPool] = useState<SubcliPoolEntry[]>([]);
  const [subcliPoolLoading, setSubcliPoolLoading] = useState(false);
  const [subcliPoolError, setSubcliPoolError] = useState(false);
  const subcliPoolLoadingRef = useRef(false);

  const [confirmAction, setConfirmAction] = useState<{
    type: 'kill' | 'delete';
    instance: InstanceView;
    forceKill?: boolean;
  } | null>(null);
  const [actionBusy, setActionBusy] = useState(false);
  const instancesReqIdRef = useRef(0);
  const sessionsReqIdRef = useRef(0);

  // Tab 2: Discovered History Sessions state (loaded strictly on-demand)
  const [sessions, setSessions] = useState<DiscoveredSession[]>([]);
  const [sessionsLoaded, setSessionsLoaded] = useState(false);
  const [sessionsLoading, setSessionsLoading] = useState(false);
  const [sessionAgentFilter, setSessionAgentFilter] = useState<AgentKind | 'all'>('all');
  const [onlyActiveProjectSessions, setOnlyActiveProjectSessions] = useState(false);
  const [onlyRunningSessions, setOnlyRunningSessions] = useState(false);
  const [sessionSearch, setSessionSearch] = useState('');
  const [selectedSessionKeys, setSelectedSessionKeys] = useState<Set<string>>(
    () => new Set(),
  );
  const [sessionDeleteConfirm, setSessionDeleteConfirm] = useState<{
    mode: 'single' | 'batch';
    items: DiscoveredSession[];
  } | null>(null);
  const [sessionDeleteBusy, setSessionDeleteBusy] = useState(false);

  // Dual-mode Resume / Switch Profile modal
  const [resumeModalTarget, setResumeModalTarget] =
    useState<ResumeSessionModalTarget | null>(null);
  const [restartingKey, setRestartingKey] = useState<string | null>(null);

  const loadInstances = useCallback(async () => {
    const reqId = ++instancesReqIdRef.current;
    setLoading(true);
    try {
      const list = await api.listInstances(onlyManaged);
      if (reqId !== instancesReqIdRef.current) return;
      setInstances(list);
    } catch (err) {
      if (reqId !== instancesReqIdRef.current) return;
      const msg = err instanceof ApiError ? err.message : t('读取实例列表失败');
      toast.error(t('加载实例失败'), msg);
    } finally {
      if (reqId === instancesReqIdRef.current) {
        setLoading(false);
      }
    }
  }, [onlyManaged, toast]);

  const loadSessions = useCallback(
    async (agentFilter: AgentKind | 'all' = sessionAgentFilter) => {
      const reqId = ++sessionsReqIdRef.current;
      setSessionsLoading(true);
      try {
        const list = await api.listSessions(agentFilter, 50);
        if (reqId !== sessionsReqIdRef.current) return;
        setSessions(list);
        setSessionsLoaded(true);
        setSelectedSessionKeys((prev) => {
          if (prev.size === 0) return prev;
          const deletableKeys = new Set(
            list
              .filter(
                (s) =>
                  !s.runningInstanceName &&
                  !s.runningInstanceAddress &&
                  !isLifecycleLocked(s.lifecycle),
              )
              .map((s) => `${s.agent}:${s.sessionId}`),
          );
          const next = new Set<string>();
          for (const key of prev) {
            if (deletableKeys.has(key)) next.add(key);
          }
          return next;
        });
      } catch (err) {
        if (reqId !== sessionsReqIdRef.current) return;
        const msg = err instanceof ApiError ? err.message : t('扫描历史会话失败');
        toast.error(t('加载历史会话失败'), msg);
      } finally {
        if (reqId === sessionsReqIdRef.current) {
          setSessionsLoading(false);
        }
      }
    },
    [sessionAgentFilter, toast],
  );

  /** D3：子代理池只读加载（进程内重入守卫；失败只显示本地化错误态，不冒泡崩溃） */
  const loadSubcliPool = useCallback(async () => {
    if (subcliPoolLoadingRef.current) return;
    subcliPoolLoadingRef.current = true;
    setSubcliPoolLoading(true);
    try {
      const list = await api.listSubcliPool();
      setSubcliPool(Array.isArray(list) ? list : []);
      setSubcliPoolError(false);
    } catch {
      setSubcliPoolError(true);
    } finally {
      subcliPoolLoadingRef.current = false;
      setSubcliPoolLoading(false);
    }
  }, []);

  useEffect(() => {
    loadInstances();
  }, [loadInstances, refreshSignal]);

  // D3：进入页面加载一次子代理池
  useEffect(() => {
    void loadSubcliPool();
  }, [loadSubcliPool]);

  // D3：页面可见时每 10 s 静默刷新（隐藏时暂停；恢复可见立即补一次）。
  // 使用可暂停的 setTimeout 链而非 setInterval，沿用仓库前端零轮询调用约束。
  useEffect(() => {
    const AUTO_REFRESH_MS = 10000;
    let timer: number | null = null;
    let stopped = false;
    const schedule = () => {
      if (stopped) return;
      timer = window.setTimeout(() => {
        if (document.visibilityState === 'visible') void loadSubcliPool();
        schedule();
      }, AUTO_REFRESH_MS);
    };
    const onVisibilityChange = () => {
      if (document.visibilityState === 'visible') void loadSubcliPool();
    };
    schedule();
    document.addEventListener('visibilitychange', onVisibilityChange);
    return () => {
      stopped = true;
      if (timer !== null) {
        window.clearTimeout(timer);
      }
      document.removeEventListener('visibilitychange', onVisibilityChange);
    };
  }, [loadSubcliPool]);

  const handleSelectSubTab = (next: InstancesSubTab) => {
    setSubTab(next);
    // D3：切到子代理池页签时拉取最新 pane 视图（进行中由加载函数自行去重）
    if (next === 'subclis') {
      void loadSubcliPool();
    }
    if (next === 'sessions' && !sessionsLoaded && !sessionsLoading) {
      void loadSessions(sessionAgentFilter);
    }
  };

  const handleSelectSessionAgent = (agent: AgentKind | 'all') => {
    setSessionAgentFilter(agent);
    void loadSessions(agent);
  };

  const runningSessionsCount = useMemo(
    () =>
      sessions.filter((s) =>
        Boolean(s.runningInstanceName || s.runningInstanceAddress),
      ).length,
    [sessions],
  );

  const activeProjectSessionsCount = useMemo(
    () => sessions.filter((s) => Boolean(s.projectActive)).length,
    [sessions],
  );

  const filteredSessions = useMemo(() => {
    let base = sessions;
    if (onlyActiveProjectSessions) {
      base = base.filter((s) => Boolean(s.projectActive));
    }
    if (onlyRunningSessions) {
      base = base.filter((s) =>
        Boolean(s.runningInstanceName || s.runningInstanceAddress),
      );
    }
    const q = sessionSearch.trim().toLowerCase();
    if (!q) return base;
    return base.filter(
      (s) =>
        s.title.toLowerCase().includes(q) ||
        s.sessionId.toLowerCase().includes(q) ||
        s.cwd.toLowerCase().includes(q),
    );
  }, [sessions, onlyActiveProjectSessions, onlyRunningSessions, sessionSearch]);

  // D3：按 tmux window（`项目/父级`）分组，保持后端返回顺序。
  const subcliPoolGroups = useMemo(() => {
    const groups = new Map<string, SubcliPoolEntry[]>();
    for (const entry of subcliPool) {
      const key = entry.window || '—';
      const list = groups.get(key);
      if (list) {
        list.push(entry);
      } else {
        groups.set(key, [entry]);
      }
    }
    return Array.from(groups.entries());
  }, [subcliPool]);

  const isInstanceStillRunning = (inst: InstanceView): boolean => {
    const stateLower = (inst.state || '').toLowerCase();
    const statusLower = (inst.status || '').toLowerCase();
    if (stateLower === 'live') return true;
    if (
      stateLower === 'finished' ||
      stateLower === 'exited' ||
      stateLower === 'stopped' ||
      statusLower === 'finished' ||
      statusLower === 'exited' ||
      statusLower === 'stopped'
    ) {
      return false;
    }
    return statusLower === 'running' || statusLower === 'working' || statusLower === 'idle';
  };

  const handleRequestDeleteInstance = (inst: InstanceView) => {
    if (isInstanceStillRunning(inst)) {
      toast.warning(
        t('无法直接清理运行中的实例'),
        t('实例「{name}」仍在运行中，请先点击「终止」停止进程后再清理移除。', { name: inst.name }),
      );
      return;
    }
    setConfirmAction({ type: 'delete', instance: inst });
  };

  const handleCopyAttach = async (inst: InstanceView) => {
    const cmd = inst.attachCommand || `hc attach ${inst.name}`;
    const ok = await copyTextToClipboard(cmd);
    if (ok) {
      toast.success(t('已复制接入命令'), cmd);
    } else {
      toast.error(t('复制失败'), t('请手动复制命令'));
    }
  };

  const handleCopySessionId = async (sessionId: string) => {
    const ok = await copyTextToClipboard(sessionId);
    if (ok) {
      toast.success(t('已复制会话 ID'), sessionId);
    } else {
      toast.error(t('复制失败'), t('请手动复制会话 ID'));
    }
  };

  const sessionKey = (s: DiscoveredSession) => `${s.agent}:${s.sessionId}`;
  const isSessionRunning = (s: DiscoveredSession) =>
    Boolean(s.runningInstanceName || s.runningInstanceAddress);

  const deletableFilteredSessions = useMemo(
    () =>
      filteredSessions.filter(
        (s) => !isSessionRunning(s) && !isLifecycleLocked(s.lifecycle),
      ),
    [filteredSessions],
  );

  const selectedDeletableSessions = useMemo(
    () =>
      sessions.filter(
        (s) =>
          !isSessionRunning(s) &&
          !isLifecycleLocked(s.lifecycle) &&
          selectedSessionKeys.has(sessionKey(s)),
      ),
    [sessions, selectedSessionKeys],
  );

  const allFilteredDeletableSelected =
    deletableFilteredSessions.length > 0 &&
    deletableFilteredSessions.every((s) =>
      selectedSessionKeys.has(sessionKey(s)),
    );

  const handleToggleSelectSession = (s: DiscoveredSession) => {
    if (isSessionRunning(s) || isLifecycleLocked(s.lifecycle)) return;
    const key = sessionKey(s);
    setSelectedSessionKeys((prev) => {
      const next = new Set(prev);
      if (next.has(key)) {
        next.delete(key);
      } else {
        next.add(key);
      }
      return next;
    });
  };

  const handleToggleSelectAllFiltered = () => {
    if (deletableFilteredSessions.length === 0) return;
    setSelectedSessionKeys((prev) => {
      const next = new Set(prev);
      if (allFilteredDeletableSelected) {
        for (const s of deletableFilteredSessions) {
          next.delete(sessionKey(s));
        }
      } else {
        for (const s of deletableFilteredSessions) {
          next.add(sessionKey(s));
        }
      }
      return next;
    });
  };

  const handleRequestDeleteSingleSession = (s: DiscoveredSession) => {
    if (isSessionRunning(s)) {
      const target = s.runningInstanceName || s.runningInstanceAddress || '';
      toast.warning(
        t('无法删除运行中的会话'),
        t('该会话当前正在终端「{target}」中运行，请先终止对应终端后再彻底删除。', { target }),
      );
      return;
    }
    if (isLifecycleLocked(s.lifecycle)) {
      toast.warning(
        t('无法删除新生中的会话'),
        lifecycleLockTitle(s.lifecycle, '「删除会话」'),
      );
      return;
    }
    setSessionDeleteConfirm({ mode: 'single', items: [s] });
  };

  const handleRequestDeleteSelectedSessions = () => {
    if (selectedDeletableSessions.length === 0) {
      toast.warning(t('未选择可删除会话'), t('请先勾选至少一条未运行的历史会话。'));
      return;
    }
    setSessionDeleteConfirm({
      mode: 'batch',
      items: selectedDeletableSessions,
    });
  };

  const handleConfirmDeleteSessions = async () => {
    if (!sessionDeleteConfirm || sessionDeleteConfirm.items.length === 0) return;
    setSessionDeleteBusy(true);
    try {
      const payload = sessionDeleteConfirm.items.map((s) => ({
        agent: s.agent,
        sessionId: s.sessionId,
      }));
      const res = await api.deleteSessions(payload);
      if (res.deletedCount > 0) {
        const extra: string[] = [];
        if (res.skippedRunningCount > 0) {
          extra.push(t('已跳过 {count} 条运行中会话', { count: res.skippedRunningCount }));
        }
        if (res.failedCount > 0) {
          extra.push(t('{count} 条删除失败', { count: res.failedCount }));
        }
        toast.success(
          t('已彻底删除 {count} 条历史会话', { count: res.deletedCount }),
          extra.length > 0 ? extra.join('，') : t('相关磁盘记录与索引已永久清除'),
        );
      } else if (res.skippedRunningCount > 0) {
        toast.warning(
          t('未删除任何会话'),
          t('选中的 {count} 条会话正在运行中，已受保护跳过。', { count: res.skippedRunningCount }),
        );
      } else {
        toast.error(t('删除失败'), t('未能删除所选历史会话，请刷新后重试。'));
      }
      const deletedKeys = new Set(
        res.results
          .filter((r) => r.deleted)
          .map((r) => `${r.agent}:${r.sessionId}`),
      );
      setSelectedSessionKeys((prev) => {
        const next = new Set(prev);
        for (const k of deletedKeys) next.delete(k);
        return next;
      });
      setSessionDeleteConfirm(null);
      await loadSessions(sessionAgentFilter);
    } catch (err) {
      const msg = err instanceof ApiError ? err.message : t('彻底删除历史会话失败');
      toast.error(t('删除失败'), msg);
    } finally {
      setSessionDeleteBusy(false);
    }
  };

  const handleConfirmExecute = async () => {
    if (!confirmAction) return;
    const target = confirmAction.instance.address || confirmAction.instance.name;
    setActionBusy(true);
    try {
      if (confirmAction.type === 'kill') {
        await api.killInstance(
          target,
          confirmAction.forceKill ? { force: true } : undefined,
        );
        toast.warning(t('已终止实例进程'), confirmAction.instance.name);
      } else {
        await api.deleteInstance(target);
        toast.success(t('已清理并移除实例'), confirmAction.instance.name);
        if (
          activeTerminal &&
          (activeTerminal.address === confirmAction.instance.address ||
            activeTerminal.name === confirmAction.instance.name)
        ) {
          setActiveTerminal(null);
        }
      }
      setConfirmAction(null);
      await loadInstances();
    } catch (err) {
      if (
        confirmAction.type === 'kill' &&
        !confirmAction.forceKill &&
        err instanceof ApiError &&
        (err.status === 409 || err.status === 423)
      ) {
        setConfirmAction({
          type: 'kill',
          instance: confirmAction.instance,
          forceKill: true,
        });
        toast.warning(
          t('终端当前已锁定'),
          t('该终端正在会话新生或处于 PTY 保护锁，如需强行终止请再次确认。'),
        );
        return;
      }
      const msg = err instanceof ApiError ? err.message : t('执行实例操作失败');
      toast.error(t('操作失败'), msg);
    } finally {
      setActionBusy(false);
    }
  };

  /** D3：运行实例主视图手动刷新 —— 仅拉取运行实例（子代理池有独立刷新与 10 s 可见轮询） */
  const handleRefreshRunningView = useCallback(() => {
    void loadInstances();
  }, [loadInstances]);

  const handleResumeOrSwitchSuccess = async (instance: InstanceView) => {
    const currentModal = resumeModalTarget;
    setResumeModalTarget(null);

    if (currentModal?.mode === 'switch') {
      const prev = currentModal.instance;
      if (
        activeTerminal &&
        (activeTerminal.address === prev.address ||
          activeTerminal.name === prev.name)
      ) {
        setActiveTerminal(instance);
      }
      if (instance.reusedShell === true) {
        toast.success(
          t('已在原壳原地换号续聊'),
          `${instance.name} (${instance.address})${instance.profileName ? ` · ${instance.profileName}` : ''} · ${t('壳号与窗口不变')}`,
        );
      } else {
        toast.success(
          t('换号续聊已启动'),
          `${instance.name}${instance.profileName ? ` · ${instance.profileName}` : ''}`,
        );
      }
      await loadInstances();
      if (sessionsLoaded) {
        await loadSessions(sessionAgentFilter);
      }
      return;
    }

    setSubTab('running');
    toast.success(
      t('历史会话已恢复为运行实例'),
      `${instance.name} (${instance.address})`,
    );
    await loadInstances();
  };

  const handleRestartRunningInstance = async (
    target: string,
    label: string,
    sessionId?: string | null,
    keyOverride?: string,
    fullAccess?: boolean,
  ) => {
    const busyKey = keyOverride || `inst:${target}`;
    setRestartingKey(busyKey);
    try {
      const restarted = await api.restartInstance(target, {
        sessionId: sessionId || undefined,
        ...(fullAccess !== undefined ? { fullAccess } : {}),
      });
      if (
        activeTerminal &&
        (activeTerminal.address === target || activeTerminal.name === target)
      ) {
        setActiveTerminal(restarted);
      }
      if (restarted.reusedShell === true) {
        toast.success(
          t('已在原壳重启会话（宿主默认鉴权）'),
          `${restarted.name} (${restarted.address}) · ${t('壳号与窗口不变')}`,
        );
      } else {
        toast.success(
          t('已以宿主默认鉴权重启会话'),
          `${restarted.name} (${restarted.address})`,
        );
      }
      await loadInstances();
      if (sessionsLoaded) {
        await loadSessions(sessionAgentFilter);
      }
    } catch (err) {
      const msg = err instanceof ApiError ? err.message : t('重启会话「{label}」失败', { label });
      toast.error(t('重启会话失败'), msg);
    } finally {
      setRestartingKey(null);
    }
  };

  const handleRestartHistoricalSession = async (s: DiscoveredSession) => {
    const busyKey = `sess:${sessionKey(s)}`;
    setRestartingKey(busyKey);
    try {
      const instance = await api.resumeSession({
        agent: s.agent,
        sessionId: s.sessionId,
        cwd: s.cwd,
        profileId: s.profileId || undefined,
        fullAccess: true,
      });
      toast.success(
        t('已以宿主默认鉴权恢复原会话'),
        `${instance.name} (${instance.address}) · ${s.sessionId.slice(0, 8)}`,
      );
      await loadInstances();
      await loadSessions(sessionAgentFilter);
    } catch (err) {
      const msg = err instanceof ApiError ? err.message : t('恢复历史会话失败');
      toast.error(t('恢复会话失败'), msg);
    } finally {
      setRestartingKey(null);
    }
  };

  return (
    <div className="space-y-6">
      {/* Header */}
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h1 className="text-xl font-semibold tracking-tight text-slate-900 dark:text-slate-100">
            {t('多开实例')}
          </h1>
          <p className="mt-1 text-sm text-slate-500 dark:text-slate-400">
            {t('基于 herdr-core 原生运行独立隔离目录的 Agent 实例，支持历史会话恢复与一键换号续聊')}
          </p>
        </div>

        {subTab === 'running' ? (
          <div className="flex flex-wrap items-center gap-2.5">
            {/* Managed Filter Switch */}
            <label className="inline-flex cursor-pointer items-center gap-2 rounded-lg border border-sky-200/80 bg-white/80 px-3 py-2 text-xs font-medium text-slate-700 shadow-sm shadow-sky-900/[0.04] backdrop-blur-sm select-none dark:border-slate-800 dark:bg-slate-900 dark:text-slate-300 dark:shadow-none">
              <input
                type="checkbox"
                checked={onlyManaged}
                onChange={(e) => setOnlyManaged(e.target.checked)}
                className="h-3.5 w-3.5 rounded border-slate-300 text-indigo-600 focus:ring-indigo-500"
              />
              {t('仅显示面板托管')}
            </label>

            <button
              type="button"
              onClick={handleRefreshRunningView}
              disabled={loading}
              className="inline-flex items-center gap-1.5 rounded-lg border border-sky-200/80 bg-white/80 px-3 py-2 text-sm font-medium text-slate-700 shadow-sm shadow-sky-900/[0.04] backdrop-blur-sm transition-colors hover:bg-white disabled:opacity-50 dark:border-slate-800 dark:bg-slate-900 dark:text-slate-200 dark:shadow-none dark:hover:bg-slate-800"
            >
              <RefreshCw
                className={`h-4 w-4 ${loading ? 'animate-spin' : ''}`}
              />
              {t('手动刷新')}
            </button>

            <button
              type="button"
              onClick={onOpenLaunchModal}
              className="inline-flex items-center gap-1.5 rounded-lg bg-indigo-600 px-3.5 py-2 text-sm font-medium text-white transition-colors hover:bg-indigo-500"
            >
              <Plus className="h-4 w-4" />
              {t('启动新实例')}
            </button>
          </div>
        ) : subTab === 'subclis' ? (
          <div className="flex flex-wrap items-center gap-2.5">
            <button
              type="button"
              onClick={() => void loadSubcliPool()}
              disabled={subcliPoolLoading}
              title={t('刷新子代理池')}
              className="inline-flex items-center gap-1.5 rounded-lg border border-sky-200/80 bg-white/80 px-3 py-2 text-sm font-medium text-slate-700 shadow-sm shadow-sky-900/[0.04] backdrop-blur-sm transition-colors hover:bg-white disabled:opacity-50 dark:border-slate-800 dark:bg-slate-900 dark:text-slate-200 dark:shadow-none dark:hover:bg-slate-800"
            >
              <RefreshCw
                className={`h-4 w-4 ${subcliPoolLoading ? 'animate-spin' : ''}`}
              />
              {t('手动刷新')}
            </button>
          </div>
        ) : (
          <div className="flex flex-wrap items-center gap-2.5">
            <button
              type="button"
              onClick={() => loadSessions(sessionAgentFilter)}
              disabled={sessionsLoading}
              className="inline-flex items-center gap-1.5 rounded-lg border border-sky-200/80 bg-white/80 px-3 py-2 text-sm font-medium text-slate-700 shadow-sm shadow-sky-900/[0.04] backdrop-blur-sm transition-colors hover:bg-white disabled:opacity-50 dark:border-slate-800 dark:bg-slate-900 dark:text-slate-200 dark:shadow-none dark:hover:bg-slate-800"
            >
              <RefreshCw
                className={`h-4 w-4 ${sessionsLoading ? 'animate-spin' : ''}`}
              />
              {t('手动刷新')}
            </button>

            <button
              type="button"
              onClick={onOpenLaunchModal}
              className="inline-flex items-center gap-1.5 rounded-lg bg-indigo-600 px-3.5 py-2 text-sm font-medium text-white transition-colors hover:bg-indigo-500"
            >
              <Plus className="h-4 w-4" />
              {t('启动新实例')}
            </button>
          </div>
        )}
      </div>

      {/* Segmented Sub-Tabs */}
      <div className="inline-flex flex-wrap items-center gap-1 rounded-xl border border-sky-200/70 bg-white/85 p-1 shadow-sm shadow-sky-900/[0.04] backdrop-blur-md dark:border-slate-800 dark:bg-slate-900/80 dark:shadow-none">
        <button
          type="button"
          onClick={() => handleSelectSubTab('running')}
          className={`inline-flex items-center gap-2 rounded-lg px-3.5 py-1.5 text-sm font-medium transition-colors ${
            subTab === 'running'
              ? 'bg-indigo-600 text-white shadow-sm'
              : 'text-slate-600 hover:bg-sky-50/80 hover:text-slate-900 dark:text-slate-300 dark:hover:bg-slate-800/80 dark:hover:text-slate-100'
          }`}
        >
          <TerminalSquare className="h-4 w-4" />
          <span>{t('运行中实例')}</span>
          <span
            className={`rounded-full px-1.5 py-0.5 font-mono text-[11px] leading-none ${
              subTab === 'running'
                ? 'bg-white/20 text-white'
                : 'bg-sky-100/80 text-slate-700 dark:bg-slate-800 dark:text-slate-300'
            }`}
          >
            {instances.length}
          </span>
        </button>

        <button
          type="button"
          onClick={() => handleSelectSubTab('subclis')}
          className={`inline-flex items-center gap-2 rounded-lg px-3.5 py-1.5 text-sm font-medium transition-colors ${
            subTab === 'subclis'
              ? 'bg-indigo-600 text-white shadow-sm'
              : 'text-slate-600 hover:bg-sky-50/80 hover:text-slate-900 dark:text-slate-300 dark:hover:bg-slate-800/80 dark:hover:text-slate-100'
          }`}
        >
          <Layers className="h-4 w-4" />
          <span>{t('子代理池（subclis）')}</span>
          <span
            className={`rounded-full px-1.5 py-0.5 font-mono text-[11px] leading-none ${
              subTab === 'subclis'
                ? 'bg-white/20 text-white'
                : 'bg-sky-100/80 text-slate-700 dark:bg-slate-800 dark:text-slate-300'
            }`}
          >
            {subcliPool.length}
          </span>
        </button>

        <button
          type="button"
          onClick={() => handleSelectSubTab('sessions')}
          className={`inline-flex items-center gap-2 rounded-lg px-3.5 py-1.5 text-sm font-medium transition-colors ${
            subTab === 'sessions'
              ? 'bg-indigo-600 text-white shadow-sm'
              : 'text-slate-600 hover:bg-sky-50/80 hover:text-slate-900 dark:text-slate-300 dark:hover:bg-slate-800/80 dark:hover:text-slate-100'
          }`}
        >
          <History className="h-4 w-4" />
          <span>{t('历史会话恢复')}</span>
          <span
            className={`rounded-full px-1.5 py-0.5 font-mono text-[11px] leading-none ${
              subTab === 'sessions'
                ? 'bg-white/20 text-white'
                : 'bg-sky-100/80 text-slate-700 dark:bg-slate-800 dark:text-slate-300'
            }`}
          >
            {sessionsLoaded ? sessions.length : t('按需')}
          </span>
        </button>
      </div>

      {/* D3（D-034 第 6 点）：subcli 子代理池只读分区（按 window 分组，不受「仅显示面板托管」影响） */}
      {subTab === 'subclis' ? (
        <div className="space-y-3">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <div className="flex flex-wrap items-center gap-2">
              <Layers className="h-4 w-4 shrink-0 text-sky-500" />
              <h2 className="text-sm font-semibold text-slate-900 dark:text-slate-100">
                {t('子代理池（subclis）')}
              </h2>
              <span className="rounded-full border border-sky-500/30 bg-sky-500/10 px-2.5 py-0.5 text-[11px] font-medium text-sky-700 dark:border-sky-400/30 dark:bg-sky-500/15 dark:text-sky-300">
                {t('tmux · 只读')}
              </span>
            </div>
            <span className="font-mono text-[11px] text-slate-500 dark:text-slate-400">
              {t('{count} 个子代理', { count: subcliPool.length })}
            </span>
          </div>

          {subcliPoolError ? (
            <div
              role="alert"
              className="rounded-2xl border border-rose-300/60 bg-rose-50/70 px-4 py-3 text-xs text-rose-700 dark:border-rose-500/30 dark:bg-rose-500/10 dark:text-rose-300"
            >
              {t('读取子代理池失败，请稍后重试')}
            </div>
          ) : null}

          {subcliPoolLoading && subcliPool.length === 0 ? (
            <div className="flex items-center justify-center rounded-2xl border border-sky-300/50 bg-white/70 py-8 text-xs text-slate-500 shadow-sm shadow-sky-900/[0.03] backdrop-blur-md dark:border-slate-800 dark:bg-slate-900/70 dark:text-slate-400">
              <Loader2 className="mr-2 h-3.5 w-3.5 animate-spin" />
              {t('刷新中...')}
            </div>
          ) : subcliPool.length === 0 ? (
            subcliPoolError ? null : (
              <div className="flex flex-col items-center justify-center rounded-2xl border border-dashed border-sky-300/60 bg-white/60 px-6 py-8 text-center backdrop-blur-md dark:border-sky-500/20 dark:bg-slate-900/40">
                <Layers className="h-7 w-7 text-sky-300 dark:text-sky-700" />
                <h3 className="mt-2 text-xs font-medium text-slate-600 dark:text-slate-300">
                  {t('暂无在跑的子代理')}
                </h3>
                <p className="mt-1 max-w-md text-[11px] text-slate-500 dark:text-slate-400">
                  {t('子代理池只读视图，按 window（项目/父级）分组；页面可见时每 10 秒自动刷新。')}
                </p>
              </div>
            )
          ) : (
            <div className="space-y-4">
              {subcliPoolGroups.map(([windowName, entries]) => (
                <section
                  key={windowName}
                  className="overflow-hidden rounded-2xl border border-sky-200/70 bg-white/85 shadow-sm shadow-sky-900/[0.04] backdrop-blur-md dark:border-slate-800 dark:bg-slate-900/80"
                >
                  <div className="flex flex-wrap items-center justify-between gap-2 border-b border-sky-200/60 bg-sky-50/60 px-4 py-2.5 dark:border-slate-800 dark:bg-slate-950/40">
                    <span className="font-mono text-xs font-semibold text-slate-800 dark:text-slate-200">
                      {windowName}
                    </span>
                    <span className="rounded-full border border-sky-200/70 bg-white/70 px-2 py-0.5 font-mono text-[11px] text-slate-600 dark:border-slate-700 dark:bg-slate-900 dark:text-slate-300">
                      {t('{count} 个 pane', { count: entries.length })}
                    </span>
                  </div>
                  <div className="divide-y divide-sky-200/50 dark:divide-slate-800">
                    {entries.map((entry) => (
                      <article
                        key={entry.paneId || `${entry.window}:${entry.job}`}
                        className="px-4 py-3"
                      >
                        <div className="flex flex-wrap items-center gap-2">
                          <span className="text-[11px] font-medium text-slate-500 dark:text-slate-400">
                            {t('任务号')}
                          </span>
                          <span className="font-mono text-xs font-semibold text-slate-900 dark:text-slate-100">
                            {entry.job || '—'}
                          </span>
                          {entry.paneDead ? (
                            <span className="rounded-md border border-slate-400/40 bg-slate-400/10 px-1.5 py-0.5 text-[10px] font-medium text-slate-600 dark:border-slate-600 dark:bg-slate-800 dark:text-slate-300">
                              {t('pane 已退出')}
                            </span>
                          ) : null}
                        </div>
                        <div className="mt-1 text-sm font-medium text-slate-900 dark:text-slate-100">
                          {entry.title || t('（无标题）')}
                        </div>
                        <div className="mt-2 grid grid-cols-1 gap-x-4 gap-y-1.5 text-[11px] sm:grid-cols-2">
                          <div className="flex items-center justify-between gap-2">
                            <span className="shrink-0 text-slate-500 dark:text-slate-400">
                              {t('读写类')}
                            </span>
                            <span className="truncate font-mono text-slate-700 dark:text-slate-200">
                              {subcliRoleLabel(entry.role)}
                            </span>
                          </div>
                          <div className="flex items-center justify-between gap-2">
                            <span className="shrink-0 text-slate-500 dark:text-slate-400">
                              {t('CLI / 模型 / 思考')}
                            </span>
                            <span
                              title={[entry.cli, entry.model, entry.effort].filter(Boolean).join(' / ')}
                              className="truncate font-mono text-slate-700 dark:text-slate-200"
                            >
                              {[entry.cli, entry.model, entry.effort].filter(Boolean).join(' / ') || '—'}
                            </span>
                          </div>
                          <div className="flex items-center justify-between gap-2">
                            <span className="shrink-0 text-slate-500 dark:text-slate-400">
                              {t('状态')}
                            </span>
                            <span className="truncate font-mono text-slate-700 dark:text-slate-200">
                              {entry.status || '—'}
                            </span>
                          </div>
                          <div className="flex items-center justify-between gap-2">
                            <span className="shrink-0 text-slate-500 dark:text-slate-400">
                              {t('尝试次数')}
                            </span>
                            <span className="truncate font-mono text-slate-700 dark:text-slate-200">
                              {subcliAttemptsLabel(entry)}
                            </span>
                          </div>
                          <div className="flex items-center justify-between gap-2">
                            <span className="shrink-0 text-slate-500 dark:text-slate-400">
                              {t('开始时间')}
                            </span>
                            <span className="truncate font-mono text-slate-700 dark:text-slate-200">
                              {formatDateTime(entry.startedAt)}
                            </span>
                          </div>
                          <div className="flex items-center justify-between gap-2">
                            <span className="shrink-0 text-slate-500 dark:text-slate-400">
                              {t('pane id')}
                            </span>
                            <span className="truncate font-mono text-slate-700 dark:text-slate-200">
                              {entry.paneId || '—'}
                            </span>
                          </div>
                          <div className="flex items-center justify-between gap-2 sm:col-span-2">
                            <span className="shrink-0 text-slate-500 dark:text-slate-400">
                              {t('父级')}
                            </span>
                            <span className="truncate font-mono text-slate-700 dark:text-slate-200">
                              {subcliParentLabel(entry)}
                            </span>
                          </div>
                        </div>
                      </article>
                    ))}
                  </div>
                </section>
              ))}
            </div>
          )}
        </div>
      ) : null}

      {/* Tab 1: Running Instances */}
      {subTab === 'running' ? (
        loading && instances.length === 0 ? (
          <div className="flex items-center justify-center rounded-2xl border border-sky-200/70 bg-white/85 py-16 text-sm text-slate-500 shadow-sm shadow-sky-900/[0.04] backdrop-blur-md dark:border-slate-800 dark:bg-slate-900/80 dark:text-slate-400">
            <Loader2 className="mr-2 h-4 w-4 animate-spin" />
            {t('正在查询 herdr-core 终端列表...')}
          </div>
        ) : instances.length === 0 ? (
          <div className="flex flex-col items-center justify-center rounded-2xl border border-dashed border-sky-200/80 bg-white/65 px-6 py-16 text-center backdrop-blur-md dark:border-slate-800 dark:bg-slate-900/40">
            <TerminalSquare className="h-10 w-10 text-sky-300 dark:text-slate-700" />
            <h3 className="mt-3 text-sm font-medium text-slate-700 dark:text-slate-300">
              {t('当前暂无{only}运行实例', { only: onlyManaged ? t('面板托管的') : '' })}
            </h3>
            <p className="mt-1 max-w-md text-xs text-slate-600 dark:text-slate-400">
              {t('点击右上角「启动新实例」，或切换到「历史会话恢复」从本机过往会话一键恢复并绑定指定鉴权账号。')}
            </p>
          </div>
        ) : (
          <div className="grid grid-cols-1 gap-4 xl:grid-cols-2">
            {instances.map((inst) => {
              // 053（T191/I-076）：运行中「换号续聊」经双表门控（Deny > Allow）；「重启会话」为宿主默认鉴权动作，所有运行实例保留
              const instAgentKind =
                inst.agent && inst.agent in AGENTS
                  ? (inst.agent as AgentKind)
                  : null;
              const canSwitchProfile =
                instAgentKind !== null &&
                supportsIsolatedProfileSwitch(instAgentKind);

              return (
                <div
                  key={inst.address || inst.name}
                  className="flex flex-col justify-between rounded-2xl border border-sky-200/70 bg-white/85 p-5 shadow-sm shadow-sky-900/[0.04] backdrop-blur-md transition-colors hover:border-sky-300/80 dark:border-slate-800 dark:bg-slate-900/80 dark:hover:border-slate-700"
                >
                  <div>
                    {/* Top Status & Badges */}
                    <div className="flex flex-wrap items-start justify-between gap-2">
                      <div className="flex flex-wrap items-center gap-2">
                        <InstanceStatusIndicator status={inst.status || inst.state} />
                        <LifecycleStatusLight lifecycle={inst.lifecycle} />
                        <AgentBadge agent={inst.agent} />
                        {inst.profileName ? (
                          <span className="rounded-md border border-indigo-500/25 bg-indigo-500/10 px-2 py-0.5 text-[11px] font-medium text-indigo-700 dark:text-indigo-300">
                            {inst.profileName}
                          </span>
                        ) : null}
                        {inst.sessionId ? (
                          <button
                            type="button"
                            onClick={() => handleCopySessionId(inst.sessionId!)}
                            title={inst.sessionId}
                            className="inline-flex items-center gap-1 rounded-md border border-sky-200/70 bg-sky-50/80 px-2 py-0.5 font-mono text-[11px] text-slate-600 transition-colors hover:border-sky-300 hover:text-slate-900 dark:border-slate-700 dark:bg-slate-800/80 dark:text-slate-300 dark:hover:text-slate-100"
                          >
                            session: {inst.sessionId.slice(0, 8)}...
                          </button>
                        ) : null}
                        {!inst.managedByPanel ? (
                          <span className="rounded-md border border-sky-200/70 bg-sky-50/75 px-2 py-0.5 text-[11px] text-slate-600 dark:border-slate-700 dark:bg-slate-800 dark:text-slate-400">
                            {t('外部 herdr')}
                          </span>
                        ) : null}
                      </div>

                      {typeof inst.turn === 'number' ? (
                        <span className="rounded-md bg-sky-50/80 px-2 py-0.5 font-mono text-[11px] text-slate-700 ring-1 ring-sky-200/60 dark:bg-slate-800 dark:text-slate-300 dark:ring-0">
                          turn #{inst.turn}
                        </span>
                      ) : null}
                    </div>

                    {/* Instance Name & Address */}
                    <div className="mt-3">
                      <div className="flex items-baseline gap-2">
                        {inst.address && AUTO_GENERATED_NAME_RE.test(inst.name) ? (
                          <>
                            <h3 className="font-mono text-base font-semibold text-slate-900 dark:text-slate-100">
                              {inst.address}
                            </h3>
                            <span className="truncate font-mono text-xs text-slate-500 dark:text-slate-400">
                              {inst.name}
                            </span>
                          </>
                        ) : (
                          <>
                            <h3 className="font-mono text-base font-semibold text-slate-900 dark:text-slate-100">
                              {inst.name}
                            </h3>
                            <span className="truncate font-mono text-xs text-slate-500 dark:text-slate-400">
                              {inst.address}
                            </span>
                          </>
                        )}
                      </div>

                      <div className="mt-2.5 space-y-1.5 rounded-xl border border-sky-200/60 bg-sky-50/55 p-3 text-xs dark:border-slate-800/80 dark:bg-slate-950/70">
                        <div className="flex items-center gap-2 text-slate-700 dark:text-slate-300">
                          <FolderOpen className="h-3.5 w-3.5 shrink-0 text-slate-500 dark:text-slate-400" />
                          <span className="truncate font-mono text-[11px]">
                            {inst.cwd || '—'}
                          </span>
                        </div>
                        {inst.profileDir ? (
                          <div className="flex items-center justify-between gap-2 text-[11px] text-slate-500 dark:text-slate-400">
                            <span className="shrink-0">{t('隔离目录')}</span>
                            <span className="truncate font-mono">{inst.profileDir}</span>
                          </div>
                        ) : null}
                      </div>
                    </div>
                  </div>

                  {/* Actions */}
                  <div className="mt-4 flex flex-wrap items-center justify-between gap-2 border-t border-sky-200/60 pt-3.5 dark:border-slate-800/80">
                    <div className="flex flex-wrap items-center gap-2">
                      <button
                        type="button"
                        onClick={() => setActiveTerminal(inst)}
                        className="inline-flex items-center gap-1.5 rounded-lg bg-indigo-600 px-3 py-1.5 text-xs font-medium text-white transition-colors hover:bg-indigo-500"
                      >
                        <Terminal className="h-3.5 w-3.5" />
                        {t('查看终端')}
                      </button>
                      <button
                        type="button"
                        onClick={() => handleCopyAttach(inst)}
                        className="inline-flex items-center gap-1.5 rounded-lg border border-sky-200/80 bg-white/85 px-2.5 py-1.5 font-mono text-xs font-medium text-slate-700 transition-colors hover:bg-white dark:border-slate-700 dark:bg-slate-800 dark:text-slate-200 dark:hover:bg-slate-700"
                      >
                        <Copy className="h-3.5 w-3.5" />
                        hc attach
                      </button>
                      {canSwitchProfile ? (
                        <button
                          type="button"
                          disabled={isLifecycleLocked(inst.lifecycle)}
                          onClick={() =>
                            setResumeModalTarget({ mode: 'switch', instance: inst })
                          }
                          className="inline-flex items-center gap-1.5 rounded-lg border border-indigo-500/30 bg-indigo-500/10 px-2.5 py-1.5 text-xs font-medium text-indigo-700 transition-colors hover:bg-indigo-500/20 disabled:cursor-not-allowed disabled:opacity-50 dark:border-indigo-400/30 dark:text-indigo-300"
                          title={
                            isLifecycleLocked(inst.lifecycle)
                              ? lifecycleLockTitle(inst.lifecycle, '「换号续聊」')
                              : t('保留当前对话上下文，切换鉴权账号原地恢复')
                          }
                        >
                          <ArrowLeftRight className="h-3.5 w-3.5" />
                          {t('换号续聊')}
                        </button>
                      ) : null}
                      <button
                        type="button"
                        disabled={restartingKey !== null || inst.lifecycle === 'rotating'}
                        onClick={() =>
                          handleRestartRunningInstance(
                            inst.address || inst.name,
                            inst.name,
                            inst.sessionId,
                            `inst:${inst.address || inst.name}`,
                            resolveInstanceFullAccess(inst),
                          )
                        }
                        className="inline-flex items-center gap-1.5 rounded-lg border border-emerald-500/30 bg-emerald-500/10 px-2.5 py-1.5 text-xs font-medium text-emerald-700 transition-colors hover:bg-emerald-500/20 disabled:cursor-not-allowed disabled:opacity-55 dark:border-emerald-400/30 dark:text-emerald-300"
                        title={
                          inst.lifecycle === 'rotating'
                            ? lifecycleLockTitle(inst.lifecycle, '「重启会话」')
                            : inst.lifecycle === 'rotating_blocked'
                              ? t('会话新生阻塞（rotating_blocked）已放行重启：仅拉活老进程，不改变新生状态')
                              : t('按原会话 ID 在原壳以宿主机当前默认鉴权重启（自动脱隔离）')
                        }
                      >
                        {restartingKey === `inst:${inst.address || inst.name}` ? (
                          <Loader2 className="h-3.5 w-3.5 animate-spin" />
                        ) : (
                          <RotateCw className="h-3.5 w-3.5" />
                        )}
                        {t('重启会话')}
                      </button>
                    </div>

                    <div className="flex items-center gap-1.5">
                      <button
                        type="button"
                        onClick={() =>
                          setConfirmAction({
                            type: 'kill',
                            instance: inst,
                            forceKill: Boolean(getInstanceLockState(inst)),
                          })
                        }
                        className="inline-flex items-center gap-1 rounded-lg border border-amber-500/30 bg-amber-500/10 px-2.5 py-1.5 text-xs font-medium text-amber-700 transition-colors hover:bg-amber-500/20 dark:text-amber-300"
                        title={t('终止进程')}
                      >
                        <Skull className="h-3.5 w-3.5" />
                        {t('终止')}
                      </button>
                      <button
                        type="button"
                        onClick={() => handleRequestDeleteInstance(inst)}
                        className="inline-flex items-center gap-1 rounded-lg border border-rose-500/30 bg-rose-500/10 px-2.5 py-1.5 text-xs font-medium text-rose-600 transition-colors hover:bg-rose-500/20 dark:text-rose-300"
                        title={
                          isInstanceStillRunning(inst)
                            ? t('实例仍在运行中，请先终止后再清理移除')
                            : t('清理移除')
                        }
                      >
                        <Trash2 className="h-3.5 w-3.5" />
                        {t('清理移除')}
                      </button>
                    </div>
                  </div>
                </div>
              );
            })}
          </div>
        )
      ) : subTab === 'sessions' ? (
        /* Tab 2: History Session Resume */
        <div className="space-y-4">
          {/* Filter Bar: Row 1 fixed controls + Row 2+ elastic multi-line agent pills */}
          <div className="space-y-3 rounded-2xl border border-sky-200/70 bg-white/85 p-4 shadow-sm shadow-sky-900/[0.04] backdrop-blur-md dark:border-slate-800 dark:bg-slate-900/80 dark:shadow-none">
            {/* Row 1: Fixed Status Toggles + Search + Refresh */}
            <div className="flex flex-wrap items-center gap-2">
              <button
                type="button"
                onClick={() => setOnlyActiveProjectSessions((prev) => !prev)}
                aria-pressed={onlyActiveProjectSessions}
                title={
                  onlyActiveProjectSessions
                    ? t('点击切换回全部项目')
                    : t('点击仅显示在 multi_cli 进行中项目表内的会话')
                }
                className={`inline-flex shrink-0 items-center gap-2 rounded-full border px-3 py-1.5 text-xs font-medium transition-colors ${
                  onlyActiveProjectSessions
                    ? 'border-sky-500/45 bg-sky-500/15 text-sky-700 dark:border-sky-400/35 dark:bg-sky-500/15 dark:text-sky-300'
                    : 'border-sky-200/80 bg-white/85 text-slate-700 hover:bg-white dark:border-slate-700 dark:bg-slate-900 dark:text-slate-300 dark:hover:bg-slate-800'
                }`}
              >
                <span
                  className={`h-2 w-2 rounded-full ${
                    onlyActiveProjectSessions
                      ? 'bg-sky-500'
                      : 'bg-sky-400/80 dark:bg-slate-500'
                  }`}
                />
                <span>
                  {onlyActiveProjectSessions
                    ? t('进行中项目 ({count})', { count: activeProjectSessionsCount })
                    : t('全部项目')}
                </span>
              </button>

              <button
                type="button"
                onClick={() => setOnlyRunningSessions((prev) => !prev)}
                aria-pressed={onlyRunningSessions}
                title={
                  onlyRunningSessions
                    ? t('点击切换回全部会话')
                    : t('点击仅显示运行中的会话')
                }
                className={`inline-flex shrink-0 items-center gap-2 rounded-full border px-3 py-1.5 text-xs font-medium transition-colors ${
                  onlyRunningSessions
                    ? 'border-emerald-500/40 bg-emerald-500/15 text-emerald-700 dark:border-emerald-400/35 dark:bg-emerald-500/15 dark:text-emerald-300'
                    : 'border-sky-200/80 bg-white/85 text-slate-700 hover:bg-white dark:border-slate-700 dark:bg-slate-900 dark:text-slate-300 dark:hover:bg-slate-800'
                }`}
              >
                <span
                  className={`h-2 w-2 rounded-full ${
                    onlyRunningSessions
                      ? 'animate-pulse bg-emerald-500'
                      : 'bg-emerald-400/75 dark:bg-slate-500'
                  }`}
                />
                <span>
                  {onlyRunningSessions
                    ? t('运行中会话 ({count})', { count: runningSessionsCount })
                    : t('全部会话')}
                </span>
              </button>

              <div className="relative min-w-[220px] flex-1">
                <Search className="pointer-events-none absolute top-1/2 left-3 h-3.5 w-3.5 -translate-y-1/2 text-slate-400" />
                <input
                  type="text"
                  value={sessionSearch}
                  onChange={(e) => setSessionSearch(e.target.value)}
                  placeholder={t('搜索会话标题、Session ID 或工作目录...')}
                  className="w-full rounded-lg border border-sky-200/80 bg-white/85 py-1.5 pr-8 pl-8 text-xs text-slate-900 outline-none focus:border-indigo-500 focus:ring-2 focus:ring-indigo-500/20 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
                />
                {sessionSearch ? (
                  <button
                    type="button"
                    onClick={() => setSessionSearch('')}
                    className="absolute top-1/2 right-2 -translate-y-1/2 rounded p-0.5 text-slate-400 hover:text-slate-600 dark:hover:text-slate-200"
                    title={t('清空搜索')}
                  >
                    <X className="h-3.5 w-3.5" />
                  </button>
                ) : null}
              </div>

              <button
                type="button"
                onClick={() => loadSessions(sessionAgentFilter)}
                disabled={sessionsLoading}
                className="inline-flex shrink-0 items-center gap-1.5 rounded-lg border border-sky-200/80 bg-white/85 px-3 py-1.5 text-xs font-medium text-slate-700 transition-colors hover:bg-white disabled:opacity-50 dark:border-slate-700 dark:bg-slate-800 dark:text-slate-200 dark:hover:bg-slate-700"
              >
                <RefreshCw
                  className={`h-3.5 w-3.5 ${sessionsLoading ? 'animate-spin' : ''}`}
                />
                {t('手动刷新')}
              </button>
            </div>

            {/* Row 2+: Elastic Agent Filter Pills (auto-wraps cleanly across 2nd/3rd+ lines for 12-14+ agents) */}
            <div className="flex flex-wrap items-center gap-2 border-t border-sky-200/60 pt-3 dark:border-slate-800/80">
              <button
                type="button"
                onClick={() => handleSelectSessionAgent('all')}
                className={`inline-flex items-center gap-1.5 rounded-lg border px-3 py-1.5 text-xs font-medium transition-colors ${
                  sessionAgentFilter === 'all'
                    ? 'border-indigo-500 bg-indigo-600 text-white'
                    : 'border-sky-200/80 bg-white/80 text-slate-600 hover:bg-sky-50 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-300 dark:hover:bg-slate-800'
                }`}
              >
                {t('全部')}
              </button>
              {SESSION_AGENTS.map((kind) => {
                const active = sessionAgentFilter === kind;
                return (
                  <button
                    key={kind}
                    type="button"
                    onClick={() => handleSelectSessionAgent(kind)}
                    className={`inline-flex items-center gap-1.5 rounded-lg border px-3 py-1.5 text-xs font-medium transition-colors ${
                      active
                        ? 'border-indigo-500 bg-indigo-600 text-white'
                        : 'border-sky-200/80 bg-white/80 text-slate-600 hover:bg-sky-50 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-300 dark:hover:bg-slate-800'
                    }`}
                  >
                    <AgentBrandIcon agent={kind} size={14} />
                    <span>{AGENTS[kind].label}</span>
                  </button>
                );
              })}
            </div>
          </div>

          {/* Session List */}
          {sessionsLoading && sessions.length === 0 ? (
            <div className="flex items-center justify-center rounded-2xl border border-sky-200/70 bg-white/85 py-16 text-sm text-slate-500 shadow-sm shadow-sky-900/[0.04] backdrop-blur-md dark:border-slate-800 dark:bg-slate-900/80 dark:text-slate-400">
              <Loader2 className="mr-2 h-4 w-4 animate-spin" />
              {t('正在按需扫描本机 CLI 历史会话...')}
            </div>
          ) : filteredSessions.length === 0 ? (
            <div className="flex flex-col items-center justify-center rounded-2xl border border-dashed border-sky-200/80 bg-white/65 px-6 py-16 text-center backdrop-blur-md dark:border-slate-800 dark:bg-slate-900/40">
              <History className="h-10 w-10 text-sky-300 dark:text-slate-700" />
              <h3 className="mt-3 text-sm font-medium text-slate-700 dark:text-slate-300">
                {onlyActiveProjectSessions && onlyRunningSessions
                  ? t('暂无进行中项目的运行中会话')
                  : onlyActiveProjectSessions
                    ? t('暂无进行中项目的历史会话')
                    : onlyRunningSessions
                      ? t('暂无运行中的历史会话')
                      : sessions.length === 0
                        ? t('未扫描到匹配的历史会话')
                        : t('没有符合搜索条件的历史会话')}
              </h3>
              <p className="mt-1 max-w-md text-xs text-slate-600 dark:text-slate-400">
                {onlyActiveProjectSessions || onlyRunningSessions
                  ? t('当前筛选条件下暂无匹配会话，可点击上方「进行中项目」或「运行中会话」按钮切回全部。')
                  : sessions.length === 0
                    ? t('支持扫描 Antigravity、Claude Code、Codex CLI 与 ZCode 的本机最近会话；可切换平台筛选或点击「手动刷新」。')
                    : t('尝试修改关键词或清空搜索框查看全部已扫描会话。')}
              </p>
            </div>
          ) : (
            <div className="space-y-3">
              {/* Batch Selection & Permanent Delete Toolbar */}
              <div className="flex flex-wrap items-center justify-between gap-2 rounded-xl border border-sky-200/70 bg-white/75 px-3.5 py-2.5 text-xs shadow-sm shadow-sky-900/[0.03] backdrop-blur-md dark:border-slate-800 dark:bg-slate-900/75">
                <div className="flex flex-wrap items-center gap-3">
                  <label
                    className={`inline-flex items-center gap-2 font-medium ${
                      deletableFilteredSessions.length === 0
                        ? 'cursor-not-allowed text-slate-400 dark:text-slate-500'
                        : 'cursor-pointer text-slate-700 dark:text-slate-200'
                    }`}
                  >
                    <input
                      type="checkbox"
                      checked={allFilteredDeletableSelected}
                      disabled={deletableFilteredSessions.length === 0}
                      onChange={handleToggleSelectAllFiltered}
                      className="h-4 w-4 rounded border-slate-300 text-rose-600 focus:ring-rose-500 disabled:cursor-not-allowed disabled:opacity-40 dark:border-slate-600 dark:bg-slate-800"
                    />
                    <span>
                      {t('全选当前筛选（可删 {count} 条）', { count: deletableFilteredSessions.length })}
                    </span>
                  </label>
                  {selectedDeletableSessions.length > 0 ? (
                    <span className="rounded-full border border-rose-500/30 bg-rose-500/10 px-2.5 py-0.5 font-medium text-rose-600 dark:text-rose-300">
                      {t('已选 {count} 条', { count: selectedDeletableSessions.length })}
                    </span>
                  ) : (
                    <span className="text-slate-500 dark:text-slate-400">
                      {t('勾选未运行会话可批量彻底删除（运行中会话自动保护）')}
                    </span>
                  )}
                </div>

                <div className="flex items-center gap-2">
                  {selectedDeletableSessions.length > 0 ? (
                    <button
                      type="button"
                      onClick={() => setSelectedSessionKeys(new Set())}
                      className="rounded-lg border border-sky-200/80 bg-white/85 px-2.5 py-1.5 font-medium text-slate-600 transition-colors hover:bg-white hover:text-slate-900 dark:border-slate-700 dark:bg-slate-800 dark:text-slate-300 dark:hover:text-slate-100"
                    >
                      {t('取消选择')}
                    </button>
                  ) : null}
                  <button
                    type="button"
                    disabled={selectedDeletableSessions.length === 0}
                    onClick={handleRequestDeleteSelectedSessions}
                    className="inline-flex items-center gap-1.5 rounded-lg border border-rose-500/35 bg-rose-600 px-3 py-1.5 font-medium text-white shadow-sm transition-colors hover:bg-rose-500 disabled:cursor-not-allowed disabled:border-slate-200 disabled:bg-slate-100 disabled:text-slate-400 disabled:shadow-none dark:disabled:border-slate-800 dark:disabled:bg-slate-800/80 dark:disabled:text-slate-500"
                  >
                    <Trash2 className="h-3.5 w-3.5" />
                    {t('批量彻底删除')}
                    {selectedDeletableSessions.length > 0
                      ? ` (${selectedDeletableSessions.length})`
                      : ''}
                  </button>
                </div>
              </div>

              {filteredSessions.map((s) => {
                const runningLabel = formatRunningTerminalLabel(
                  s.runningInstanceName,
                  s.runningInstanceAddress,
                );
                const runningTarget =
                  s.runningInstanceAddress || s.runningInstanceName;
                const running = Boolean(runningTarget);
                const key = sessionKey(s);
                const checked = !running && selectedSessionKeys.has(key);
                const rawProfileName = s.profileName?.trim() || '';
                const hasProfileName = Boolean(rawProfileName);
                const profileLabel =
                  rawProfileName === '宿主默认'
                    ? t('宿主默认')
                    : rawProfileName || '—';

                return (
                  <div
                    key={key}
                    data-testid="session-card"
                    data-session-id={s.sessionId}
                    className={`flex flex-col justify-between gap-4 rounded-2xl border p-4 shadow-sm shadow-sky-900/[0.04] backdrop-blur-md transition-colors sm:flex-row sm:items-center ${
                      checked
                        ? 'border-rose-400/70 bg-rose-50/45 dark:border-rose-500/50 dark:bg-rose-950/20'
                        : 'border-sky-200/70 bg-white/85 hover:border-sky-300/80 dark:border-slate-800 dark:bg-slate-900/80 dark:hover:border-slate-700'
                    }`}
                  >
                    <div className="flex min-w-0 flex-1 items-start gap-3">
                      <div className="pt-1">
                        <input
                          type="checkbox"
                          checked={checked}
                          disabled={running || isLifecycleLocked(s.lifecycle)}
                          onChange={() => handleToggleSelectSession(s)}
                          title={
                            running
                              ? t('运行中会话受保护，无法勾选删除')
                              : isLifecycleLocked(s.lifecycle)
                                ? lifecycleLockTitle(s.lifecycle, '删除')
                                : t('勾选此会话用于批量彻底删除')
                          }
                          aria-label={t('选择会话 {name}', { name: s.title || s.sessionId })}
                          className="h-4 w-4 rounded border-slate-300 text-rose-600 focus:ring-rose-500 disabled:cursor-not-allowed disabled:opacity-35 dark:border-slate-600 dark:bg-slate-800"
                        />
                      </div>

                      <div className="min-w-0 flex-1 space-y-2">
                        {/* Badges & Meta */}
                        <div className="flex flex-wrap items-center gap-2">
                          <span className="inline-flex h-6 w-6 items-center justify-center rounded-lg border border-sky-200/70 bg-sky-50/80 dark:border-slate-700 dark:bg-slate-800">
                            <AgentBrandIcon agent={s.agent} size={14} />
                          </span>
                          <AgentBadge agent={s.agent} />
                          <span
                            data-testid="session-profile-badge"
                            title={profileLabel}
                            className={`inline-flex items-center rounded-md border px-2 py-0.5 text-[11px] font-medium ${
                              hasProfileName
                                ? 'border-indigo-500/25 bg-indigo-500/10 text-indigo-700 dark:text-indigo-300'
                                : 'border-slate-300/70 bg-slate-100/80 text-slate-500 dark:border-slate-700 dark:bg-slate-800/80 dark:text-slate-400'
                            }`}
                          >
                            {profileLabel}
                          </span>
                          <LifecycleStatusLight lifecycle={s.lifecycle} />

                          <button
                            type="button"
                            data-testid="session-id-button"
                            data-full-session-id={s.sessionId}
                            onClick={() => handleCopySessionId(s.sessionId)}
                            title={t('点击复制完整 Session ID: {id}', { id: s.sessionId })}
                            aria-label={t('点击复制完整 Session ID: {id}', { id: s.sessionId })}
                            className="inline-flex items-center gap-1 rounded-md border border-sky-200/70 bg-sky-50/75 px-2 py-0.5 font-mono text-[11px] text-slate-600 transition-colors hover:border-sky-300 hover:text-slate-900 dark:border-slate-700 dark:bg-slate-800/80 dark:text-slate-300 dark:hover:text-slate-100"
                          >
                            <span data-testid="session-id-short">
                              {s.sessionId.slice(0, 8)}
                            </span>
                            <Copy className="h-3 w-3 shrink-0" />
                          </button>

                          {typeof s.stepCount === 'number' ? (
                            <span className="inline-flex items-center gap-1 rounded-md border border-sky-200/70 bg-white/80 px-2 py-0.5 font-mono text-[11px] text-slate-600 dark:border-slate-700 dark:bg-slate-800 dark:text-slate-300">
                              <Layers className="h-3 w-3 text-slate-400" />
                              {t('{count} 步', { count: s.stepCount })}
                            </span>
                          ) : null}

                          {runningLabel ? (
                            <span className="inline-flex items-center gap-1.5 rounded-full border border-emerald-500/30 bg-emerald-500/10 px-2.5 py-0.5 text-[11px] font-medium text-emerald-700 dark:text-emerald-300">
                              <span className="h-1.5 w-1.5 rounded-full bg-emerald-500" />
                              {t('运行中 · {label}', { label: runningLabel })}
                            </span>
                          ) : null}
                        </div>

                        {/* Title */}
                        <h3 className="line-clamp-2 text-sm font-semibold text-slate-900 dark:text-slate-100">
                          {s.title || t('（无标题会话）')}
                        </h3>

                        {/* CWD & Project Active Badge & UpdatedAt */}
                        <div className="flex flex-wrap items-center gap-x-3 gap-y-1.5 text-xs text-slate-500 dark:text-slate-400">
                          <div className="flex min-w-0 items-center gap-1.5">
                            <FolderOpen className="h-3.5 w-3.5 shrink-0 text-slate-400" />
                            <span
                              title={s.cwd}
                              className="max-w-[280px] truncate font-mono text-[11px] sm:max-w-[440px]"
                            >
                              {s.cwd || '—'}
                            </span>
                          </div>
                          {s.projectActive ? (
                            <span className="inline-flex items-center gap-1.5 rounded-full border border-sky-500/35 bg-sky-500/15 px-2.5 py-0.5 text-[11px] font-medium text-sky-700 dark:border-sky-400/35 dark:bg-sky-500/15 dark:text-sky-300">
                              <span className="h-1.5 w-1.5 rounded-full bg-sky-500" />
                              {t('项目进行中')}
                            </span>
                          ) : null}
                          <div className="flex items-center gap-1.5">
                            <Clock className="h-3.5 w-3.5 shrink-0 text-slate-400" />
                            <span className="font-mono text-[11px]">
                              {formatDateTime(s.updatedAt)}
                            </span>
                          </div>
                        </div>
                      </div>
                    </div>

                    {/* Right Actions */}
                    <div className="flex shrink-0 items-center justify-end gap-2">
                      {runningTarget ? (
                        <>
                          {supportsIsolatedProfileSwitch(s.agent) ? (
                            <button
                              type="button"
                              disabled={isLifecycleLocked(s.lifecycle)}
                              onClick={() => {
                                const matchedInstance = instances.find(
                                  (inst) =>
                                    (s.runningInstanceAddress &&
                                      inst.address === s.runningInstanceAddress) ||
                                    (s.runningInstanceName &&
                                      inst.name === s.runningInstanceName),
                                );
                                setResumeModalTarget({
                                  mode: 'switch',
                                  instance: matchedInstance
                                    ? {
                                        ...matchedInstance,
                                        sessionId:
                                          matchedInstance.sessionId || s.sessionId,
                                        profileId:
                                          matchedInstance.profileId ??
                                          s.profileId ??
                                          undefined,
                                        profileName:
                                          matchedInstance.profileName ??
                                          s.profileName ??
                                          undefined,
                                      }
                                    : {
                                        name:
                                          s.runningInstanceName ||
                                          s.runningInstanceAddress ||
                                          s.sessionId,
                                        address:
                                          s.runningInstanceAddress ||
                                          s.runningInstanceName ||
                                          '',
                                        agent: s.agent,
                                        profileId: s.profileId ?? undefined,
                                        profileName: s.profileName ?? undefined,
                                        managedByPanel: false,
                                        cwd: s.cwd,
                                        status: 'running',
                                        attachCommand: `hc attach ${s.runningInstanceName || s.runningInstanceAddress || ''}`,
                                        sessionId: s.sessionId,
                                      },
                                });
                              }}
                              title={
                                isLifecycleLocked(s.lifecycle)
                                  ? lifecycleLockTitle(s.lifecycle, '「原壳换号」')
                                  : t('在运行中终端 {target} 原地切换鉴权账号，不产生重复窗口', { target: runningTarget })
                              }
                              className="inline-flex min-w-[104px] items-center justify-center gap-1.5 rounded-lg border border-sky-400/50 bg-gradient-to-r from-indigo-600 to-sky-600 px-3.5 py-2 text-xs font-medium text-white shadow-sm shadow-sky-900/10 transition-colors hover:from-indigo-500 hover:to-sky-500 disabled:cursor-not-allowed disabled:opacity-50 disabled:hover:from-indigo-600 disabled:hover:to-sky-600 dark:border-sky-400/35 dark:from-indigo-500 dark:to-sky-500 dark:hover:from-indigo-400 dark:hover:to-sky-400"
                            >
                              <ArrowLeftRight className="h-3.5 w-3.5" />
                              {t('原壳换号')}
                            </button>
                          ) : null}
                          <button
                            type="button"
                            disabled={restartingKey !== null || s.lifecycle === 'rotating'}
                            onClick={() => {
                              const matchedInstance = instances.find(
                                (inst) =>
                                  (s.runningInstanceAddress &&
                                    inst.address === s.runningInstanceAddress) ||
                                  (s.runningInstanceName &&
                                    inst.name === s.runningInstanceName),
                              );
                              void handleRestartRunningInstance(
                                runningTarget,
                                runningLabel || runningTarget,
                                s.sessionId,
                                `sess:${key}`,
                                resolveInstanceFullAccess(matchedInstance),
                              );
                            }}
                            title={
                              s.lifecycle === 'rotating'
                                ? lifecycleLockTitle(s.lifecycle, '「重启会话」')
                                : s.lifecycle === 'rotating_blocked'
                                  ? t('会话新生阻塞（rotating_blocked）已放行重启：仅拉活老进程，不改变新生状态')
                                  : t('在原壳 {target} 以宿主机当前默认鉴权按原会话 ID 重启', { target: runningTarget })
                            }
                            className="inline-flex min-w-[96px] items-center justify-center gap-1.5 rounded-lg border border-emerald-500/40 bg-emerald-600 px-3 py-2 text-xs font-medium text-white shadow-sm transition-colors hover:bg-emerald-500 disabled:cursor-not-allowed disabled:opacity-55 dark:border-emerald-400/35 dark:bg-emerald-600 dark:hover:bg-emerald-500"
                          >
                            {restartingKey === `sess:${key}` ? (
                              <Loader2 className="h-3.5 w-3.5 animate-spin" />
                            ) : (
                              <RotateCw className="h-3.5 w-3.5" />
                            )}
                            {t('重启会话')}
                          </button>
                        </>
                      ) : (
                        <>
                          <button
                            type="button"
                            disabled={isLifecycleLocked(s.lifecycle)}
                            onClick={() => handleRequestDeleteSingleSession(s)}
                            title={
                              isLifecycleLocked(s.lifecycle)
                                ? lifecycleLockTitle(s.lifecycle, '「删除会话」')
                                : t('彻底删除该历史会话（删除前需二次弹窗确认）')
                            }
                            aria-label={t('彻底删除会话 {name}', { name: s.title || s.sessionId })}
                            className="inline-flex h-7 w-7 items-center justify-center rounded-lg border border-rose-200 bg-rose-100 text-rose-600 transition-colors hover:border-rose-300 hover:bg-rose-200 hover:text-rose-700 disabled:cursor-not-allowed disabled:opacity-50 dark:border-rose-500/40 dark:bg-rose-500/25 dark:text-rose-300 dark:hover:bg-rose-500/35 dark:hover:text-rose-200"
                          >
                            <Trash2 className="h-3.5 w-3.5" />
                          </button>
                          {supportsIsolatedProfileSwitch(s.agent) ? (
                            <button
                              type="button"
                              disabled={isLifecycleLocked(s.lifecycle)}
                              onClick={() =>
                                setResumeModalTarget({ mode: 'resume', session: s })
                              }
                              title={
                                isLifecycleLocked(s.lifecycle)
                                  ? lifecycleLockTitle(s.lifecycle, '「选鉴权恢复」')
                                  : undefined
                              }
                              className="inline-flex min-w-[104px] items-center justify-center gap-1.5 rounded-lg bg-indigo-600 px-3.5 py-2 text-xs font-medium text-white shadow-sm transition-colors hover:bg-indigo-500 disabled:cursor-not-allowed disabled:opacity-50 disabled:hover:bg-indigo-600"
                            >
                              <Play className="h-3.5 w-3.5" />
                              {t('选鉴权恢复')}
                            </button>
                          ) : null}
                          <button
                            type="button"
                            disabled={restartingKey !== null || s.lifecycle === 'rotating'}
                            onClick={() => handleRestartHistoricalSession(s)}
                            title={
                              s.lifecycle === 'rotating'
                                ? lifecycleLockTitle(s.lifecycle, '「恢复会话」')
                                : t('直接以宿主机当前默认鉴权按原会话 ID 拉起（无隔离目录）')
                            }
                            className="inline-flex min-w-[96px] items-center justify-center gap-1.5 rounded-lg border border-emerald-500/40 bg-emerald-600 px-3 py-2 text-xs font-medium text-white shadow-sm transition-colors hover:bg-emerald-500 disabled:cursor-not-allowed disabled:opacity-55 dark:border-emerald-400/35 dark:bg-emerald-600 dark:hover:bg-emerald-500"
                          >
                            {restartingKey === `sess:${key}` ? (
                              <Loader2 className="h-3.5 w-3.5 animate-spin" />
                            ) : (
                              <RotateCw className="h-3.5 w-3.5" />
                            )}
                            {t('恢复会话')}
                          </button>
                        </>
                      )}
                    </div>
                  </div>
                );
              })}
            </div>
          )}
        </div>
      ) : null}

      {/* Terminal Drawer */}
      <TerminalDrawer
        instance={activeTerminal}
        onClose={() => setActiveTerminal(null)}
        onInstanceAction={loadInstances}
      />

      {/* Resume / Switch Profile Modal */}
      <ResumeSessionModal
        target={resumeModalTarget}
        onClose={() => setResumeModalTarget(null)}
        onSuccess={handleResumeOrSwitchSuccess}
      />

      {/* Kill / Delete Confirm */}
      <ConfirmModal
        open={Boolean(confirmAction)}
        danger={confirmAction?.type === 'delete' || Boolean(confirmAction?.forceKill)}
        title={
          confirmAction?.type === 'kill'
            ? confirmAction.forceKill
              ? t('强行终止受锁实例进程？')
              : t('确认终止该实例进程？')
            : t('确认清理并移除该实例？')
        }
        description={
          confirmAction?.type === 'kill'
            ? confirmAction.forceKill
              ? t('警告：实例「{name}」当前处于会话新生或 PTY 保护锁状态。强行终止可能打断正在进行的会话交接或消息投递并留下半成品状态，确认要强制终止吗？', { name: confirmAction.instance.name })
              : t('将向实例「{name}」发送终止信号，正在进行的任务将被中断。', { name: confirmAction.instance.name })
            : t('将从 herdr-core 移除终端「{name}」、清理面板绑定记录并删除该实例的隔离配置目录（不会影响宿主机会话历史）。', { name: confirmAction?.instance.name ?? '' })
        }
        confirmLabel={
          confirmAction?.type === 'kill'
            ? confirmAction.forceKill
              ? t('强行终止')
              : t('终止实例')
            : t('清理移除')
        }
        loading={actionBusy}
        onConfirm={handleConfirmExecute}
        onCancel={() => setConfirmAction(null)}
      />

      {/* Permanent Session Delete Warning Confirm (Single & Batch) */}
      <ConfirmModal
        open={Boolean(sessionDeleteConfirm)}
        danger
        title={
          sessionDeleteConfirm?.mode === 'batch'
            ? t('警告：确认批量彻底删除 {count} 条历史会话？', { count: sessionDeleteConfirm.items.length })
            : t('警告：确认彻底删除该历史会话？')
        }
        description={t('此操作将从本机磁盘永久删除对应会话的数据库、对话历史、Brain 产物及索引记录，删除后无法恢复（不会影响你的项目源代码文件）。请仔细核对以下待删除会话：')}
        details={
          sessionDeleteConfirm ? (
            <div className="space-y-2.5">
              <div className="rounded-xl border border-rose-500/30 bg-rose-500/10 px-3 py-2 text-xs font-medium text-rose-700 dark:border-rose-400/30 dark:bg-rose-500/15 dark:text-rose-300">
                {t('不可逆高危操作提醒：请确认以下会话不再需要继续对话后再点击确认。')}
              </div>
              <div className="max-h-52 space-y-1.5 overflow-y-auto rounded-xl border border-slate-200/80 bg-slate-50/80 p-2.5 dark:border-slate-800 dark:bg-slate-950/70">
                {sessionDeleteConfirm.items.slice(0, 6).map((item) => (
                  <div
                    key={`${item.agent}:${item.sessionId}`}
                    className="flex items-start justify-between gap-2 rounded-lg bg-white/90 px-2.5 py-1.5 text-xs dark:bg-slate-900/90"
                  >
                    <div className="min-w-0 flex-1">
                      <div className="flex items-center gap-1.5">
                        <AgentBadge agent={item.agent} />
                        <span className="truncate font-medium text-slate-800 dark:text-slate-100">
                          {item.title || t('（无标题会话）')}
                        </span>
                      </div>
                      <div className="mt-0.5 truncate font-mono text-[11px] text-slate-500 dark:text-slate-400">
                        {item.sessionId}
                      </div>
                    </div>
                  </div>
                ))}
                {sessionDeleteConfirm.items.length > 6 ? (
                  <div className="pt-1 text-center text-[11px] text-slate-500 dark:text-slate-400">
                    {t('……其余 {rest} 条会话（共{total}条）', { rest: sessionDeleteConfirm.items.length - 6, total: sessionDeleteConfirm.items.length })}
                  </div>
                ) : null}
              </div>
            </div>
          ) : null
        }
        confirmLabel={
          sessionDeleteConfirm?.mode === 'batch'
            ? t('确认永久删除 ({count})', { count: sessionDeleteConfirm.items.length })
            : t('确认永久删除')
        }
        loading={sessionDeleteBusy}
        onConfirm={handleConfirmDeleteSessions}
        onCancel={() => setSessionDeleteConfirm(null)}
      />
    </div>
  );
}
