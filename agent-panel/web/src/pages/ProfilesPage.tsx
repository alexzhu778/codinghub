import { useCallback, useEffect, useRef, useState } from 'react';
import {
  AlertTriangle,
  CheckCircle2,
  CopyPlus,
  Download,
  Edit3,
  Gauge,
  Globe,
  Info,
  KeyRound,
  LayoutGrid,
  Loader2,
  Plus,
  RefreshCw,
  Rocket,
  Settings2,
  ShieldCheck,
  Sparkles,
  Table2,
  Terminal,
  Trash2,
  XCircle,
} from 'lucide-react';
import { api, ApiError } from '../api/client';
import { AGENT_ORDER, AGENTS, formatDateTime } from '../constants/agents';
import type {
  AgentKind,
  AgentRuntimeCapabilities,
  CliStatus,
  GlobalRuntimeSettingsResponse,
  OmpProviderEntry,
  OmpProvidersResponse,
  ProfileRuntimeSettings,
  ProfileSummary,
} from '../types/api';
import { AgentBadge } from '../components/AgentBadge';
import { AgentBrandIcon } from '../components/AgentIcons';
import { ConfirmModal } from '../components/ConfirmModal';
import { ImportLiveModal } from '../components/modals/ImportLiveModal';
import { OAuthLoginModal } from '../components/modals/OAuthLoginModal';
import { ProfileFormModal } from '../components/modals/ProfileFormModal';
import { RuntimeSettingsModal } from '../components/modals/RuntimeSettingsModal';
import { PiGlobalRuntimeCard } from '../components/PiGlobalRuntimeCard';
import {
  formatQuotaUpdatedAt,
  PlanTierBadge,
  QuotaBars,
} from '../components/QuotaBars';
import { useToast } from '../components/Toast';
import { ApiVendorBanner } from '../components/VendorBrandBadge';
import { canQueryProfileQuota } from './OverviewPage';
import { partitionAndGroupProfiles } from '../utils/profileOrdering';
import type { ProfileAgentGroup } from '../utils/profileOrdering';
import { translateText, useT } from '../i18n';

interface ProfilesPageProps {
  initialFilter?: AgentKind | 'all';
  /** 090/S2：profileId 可缺省——OMP 分组级「多开」走宿主 ~/.omp/agent/ 直启（免 DB Profile） */
  onLaunchWithProfile: (agent: AgentKind, profileId?: string) => void;
  /** 074/S2：侧栏「↻ 检测」修订号（递增 = 重扫完成）→ 静默重拉 profiles，新内置宿主卡即刻呈现 */
  cliScanRevision?: number;
}

type ViewMode = 'card' | 'table';

/** S4：卡片顶部双层页签（鉴权/API ↔ 运行配置），按卡独立记忆 */
type CardTab = 'primary' | 'runtime';

function AuthKindBadge({ authKind }: { authKind: ProfileSummary['authKind'] }) {
  const t = useT();
  if (authKind === 'oauth') {
    return (
      <span className="inline-flex items-center gap-1 rounded-md border border-violet-500/35 bg-violet-500/10 px-2 py-0.5 text-[11px] font-medium text-violet-700 dark:border-violet-400/30 dark:bg-violet-500/15 dark:text-violet-300">
        <Globe className="h-3 w-3" />
        {t('OAuth 账号')}
      </span>
    );
  }
  if (authKind === 'live_snapshot') {
    return (
      <span className="inline-flex items-center rounded-md border border-sky-500/35 bg-sky-500/10 px-2 py-0.5 text-[11px] font-medium text-sky-700 dark:border-sky-400/30 dark:bg-sky-500/15 dark:text-sky-300">
        {t('本机快照')}
      </span>
    );
  }
  return (
    <span className="inline-flex items-center rounded-md border border-amber-500/35 bg-amber-500/10 px-2 py-0.5 text-[11px] font-medium text-amber-700 dark:border-amber-400/30 dark:bg-amber-500/15 dark:text-amber-300">
      {t('API 预设')}
    </span>
  );
}

/** S4 简化判定（卡片内不调 capabilities API）：这些平台不支持文件级运行配置
 *（S3（035）：antigravity 解锁文件级运行配置，自本集合移除；043：kimi 解锁独立运行配置，自本集合移除） */
const RUNTIME_UNSUPPORTED_AGENTS: ReadonlySet<AgentKind> = new Set([
  'copilot',
  'devin',
  'gemini',
  'muse',
  'zcode',
]);

function supportsFileRuntimeSettings(agent: AgentKind): boolean {
  return !RUNTIME_UNSUPPORTED_AGENTS.has(agent);
}

/**
 * 非空判定：12 字段全空视为「未配置」（运行配置页签绿点与引导按钮共用）。
 * Y7（030·S3）：enabledModels 不再计入——仅同步启用列表不代表实质调优参数已配置。
 * 089/S4：补入 autoCompactTriggerExpr / subagentModelForce / modelKeepRecentOverrides，
 * 避免仅设置符号化触发上限（如 "20%"）时摘要区不渲染。
 */
function hasConfiguredRuntimeSettings(
  s: ProfileSummary['runtimeSettings'],
): boolean {
  if (!s) return false;
  return Boolean(
    s.defaultModel ||
      s.defaultThinkingLevel ||
      (s.modelThinkingLevels && Object.keys(s.modelThinkingLevels).length > 0) ||
      s.subagentModel ||
      s.subagentThinkingLevel ||
      s.autoCompactEnabled != null ||
      s.autoCompactTriggerTokens != null ||
      s.autoCompactKeepRecentTokens != null ||
      (s.modelCompactOverrides && Object.keys(s.modelCompactOverrides).length > 0) ||
      Boolean(s.autoCompactTriggerExpr?.trim()) ||
      s.subagentModelForce != null ||
      Boolean(s.modelKeepRecentOverrides && Object.keys(s.modelKeepRecentOverrides).length > 0),
  );
}

/** token 数 → 600K / 1M / 原样数字 */
function formatCompactTokens(tokens: number): string {
  if (tokens <= 0) return String(tokens);
  if (tokens % 1_000_000 === 0) return `${tokens / 1_000_000}M`;
  if (tokens % 1_000 === 0) return `${tokens / 1_000}K`;
  return String(tokens);
}

/** S3 契约四项摘要：默认主模型(+默认思考) / 逐模型思考明细 / Subagent / 自动 Compact 触发上限(+例外明细)
 * 089/S4：传入 caps（GET /api/v1/profiles 附带能力矩阵）时逐项按能力判定；
 * caps 缺省/字段缺省一律按「支持」展示，兼容单卡更新回包无能力矩阵的旧线格式。 */
function buildRuntimeSummaryItems(
  s: ProfileRuntimeSettings | null | undefined,
  caps?: AgentRuntimeCapabilities | null,
): { label: string; value: string; multiline?: boolean }[] {
  if (!s) return [];
  const notSupported = translateText('不支持');
  // 默认主模型 + 默认思考等级同行拼接（如 glm-5.4 · max；全无 = CLI 默认）
  const modelUnsupported = Boolean(
    caps && !caps.supportsDefaultModel && !caps.supportsGlobalThinking,
  );
  const modelParts = [
    caps?.supportsDefaultModel !== false ? s.defaultModel : null,
    caps?.supportsGlobalThinking !== false ? s.defaultThinkingLevel : null,
  ].filter((v): v is string => Boolean(v));
  const perModelEntries = Object.entries(s.modelThinkingLevels ?? {});
  const perModelUnsupported = Boolean(caps && !caps.supportsPerModelThinking);
  const perModelValue = perModelUnsupported
    ? notSupported
    : perModelEntries.length > 0
      ? perModelEntries.map(([id, lv]) => (lv ? `${id}: ${lv}` : id)).join(' · ')
      : translateText('跟随全局');
  const subagentUnsupported = Boolean(
    caps && !caps.supportsSubagentModel && !caps.supportsSubagentThinking,
  );
  const subagentParts = [
    caps?.supportsSubagentModel !== false ? s.subagentModel : null,
    caps?.supportsSubagentThinking !== false ? s.subagentThinkingLevel : null,
  ].filter((v): v is string => Boolean(v));
  // 全局触发上限（符号化表达式优先，其次 600K / CLI 默认）+ modelCompactOverrides 非空时顺带展示例外明细
  const compactUnsupported = Boolean(
    caps && !caps.supportsAutoCompactTrigger && !caps.supportsPerModelCompact,
  );
  const compactTriggerExpr = s.autoCompactTriggerExpr?.trim();
  const compactParts: string[] = [];
  if (caps?.supportsAutoCompactTrigger !== false) {
    compactParts.push(
      compactTriggerExpr
        ? compactTriggerExpr
        : s.autoCompactTriggerTokens != null
          ? formatCompactTokens(s.autoCompactTriggerTokens)
          : translateText('CLI 默认'),
    );
  }
  if (caps?.supportsPerModelCompact !== false) {
    compactParts.push(
      ...Object.entries(s.modelCompactOverrides ?? {}).map(([id, tokens]) =>
        translateText('例外 {id}: {tokens}', { id, tokens: formatCompactTokens(tokens) }),
      ),
    );
  }
  const compactValue = compactUnsupported ? notSupported : compactParts.join(' · ');
  return [
    {
      label: translateText('默认主模型'),
      value: modelUnsupported
        ? notSupported
        : modelParts.length > 0
          ? modelParts.join(' · ')
          : translateText('CLI 默认'),
    },
    {
      label: translateText('逐模型思考'),
      value: perModelValue,
      multiline: !perModelUnsupported && perModelEntries.length > 0,
    },
    {
      label: 'Subagent',
      value: subagentUnsupported
        ? notSupported
        : subagentParts.length > 0
          ? subagentParts.join(' · ')
          : translateText('自动选择'),
    },
    {
      label: translateText('自动 Compact 触发上限'),
      value: compactValue,
      multiline: !compactUnsupported && compactValue.includes(' · '),
    },
  ];
}

export function ProfilesPage({
  initialFilter = 'all',
  onLaunchWithProfile,
  cliScanRevision,
}: ProfilesPageProps) {
  const toast = useToast();
  const t = useT();
  const [filterAgent, setFilterAgent] = useState<AgentKind | 'all'>(initialFilter);
  const [viewMode, setViewMode] = useState<ViewMode>('card');
  const [profiles, setProfiles] = useState<ProfileSummary[]>([]);
  const [loading, setLoading] = useState(true);
  const [busyId, setBusyId] = useState<string | null>(null);
  const [busyAction, setBusyAction] = useState<string | null>(null);
  const [refreshingBatch, setRefreshingBatch] = useState(false);
  const refreshingBatchRef = useRef(false);
  // D3：单卡额度刷新按 profile.id 独立跟踪，后发的不同卡请求不会提前清掉前一张卡的加载态。
  const [quotaBusyIds, setQuotaBusyIds] = useState<Set<string>>(() => new Set());
  const quotaBusyIdsRef = useRef<Set<string>>(new Set());

  const [oauthOpen, setOAuthOpen] = useState(false);
  const [importOpen, setImportOpen] = useState(false);
  const [formOpen, setFormOpen] = useState(false);
  const [editingProfile, setEditingProfile] = useState<ProfileSummary | null>(null);
  const [cloningProfile, setCloningProfile] = useState<ProfileSummary | null>(null);
  const [deletingProfile, setDeletingProfile] = useState<ProfileSummary | null>(null);
  const [deletingBusy, setDeletingBusy] = useState(false);
  /** S4：每卡独立页签状态（缺省视为 'primary'） */
  const [cardTabs, setCardTabs] = useState<Record<string, CardTab>>({});
  /** S4：当前打开运行配置弹窗的卡片（null = 弹窗关闭） */
  const [runtimeProfile, setRuntimeProfile] = useState<ProfileSummary | null>(null);
  /** 049：当前打开全局运行配置弹窗的 agent（null = 关闭）；088/D4：OMP 退出后仅剩 Pi 全局入口 */
  const [globalRuntimeAgent, setGlobalRuntimeAgent] = useState<'pi' | null>(null);
  /** I-074（052）：Pi 全局运行配置摘要（常驻卡展示；静默加载，失败置 null 绝不弹 toast） */
  const [piGlobalRuntimeData, setPiGlobalRuntimeData] =
    useState<GlobalRuntimeSettingsResponse | null>(null);
  const [piGlobalRuntimeLoading, setPiGlobalRuntimeLoading] = useState(false);
  /** I-041：二进制名(小写) → 本机是否安装（overview.clis 投影）；null = 总览不可用，视为全部已安装不误锁 */
  const [installedByBinary, setInstalledByBinary] = useState<Map<
    string,
    boolean
  > | null>(null);
  /** 090/S2：OMP 已录 API 只读汇总（S1 接口；零密钥、零宿主绝对路径、零写入） */
  const [ompProvidersData, setOmpProvidersData] =
    useState<OmpProvidersResponse | null>(null);
  const [ompProvidersLoading, setOmpProvidersLoading] = useState(false);
  const [ompProvidersError, setOmpProvidersError] = useState<string | null>(null);
  const profilesReqIdRef = useRef(0);

  useEffect(() => {
    setFilterAgent(initialFilter);
  }, [initialFilter]);

  const loadProfiles = useCallback(async () => {
    const reqId = ++profilesReqIdRef.current;
    setLoading(true);
    try {
      const list = await api.listProfiles(filterAgent);
      if (reqId !== profilesReqIdRef.current) return;
      // 049（T177/D-016）：ZCode 收口——前端全站隐藏 zcode 档案（存量数据后端仍返回）
      setProfiles(list.filter((p) => p.agent !== 'zcode'));
    } catch (err) {
      if (reqId !== profilesReqIdRef.current) return;
      const msg = err instanceof ApiError ? err.message : t('无法获取鉴权列表');
      toast.error(t('加载失败'), msg);
    } finally {
      if (reqId === profilesReqIdRef.current) {
        setLoading(false);
      }
    }
  }, [filterAgent, toast]);

  useEffect(() => {
    loadProfiles();
  }, [loadProfiles]);

  /** 090/S2：拉取 OMP 已录 API 只读汇总（S1 `GET /api/v1/agents/omp/providers`）。
   * silent=true 时静默刷新（不弹成功 toast，失败仍提示），分组「刷新」按钮传 false 给出轻提示。 */
  const loadOmpProviders = useCallback(
    async (silent = false) => {
      setOmpProvidersLoading(true);
      try {
        const data = await api.listOmpProviders();
        setOmpProvidersData(data);
        setOmpProvidersError(null);
        if (!silent) {
          toast.success(
            t('OMP 已录 API 已刷新'),
            t('当前 {count} 个已录 API', {
              count: data.providers?.length ?? 0,
            }),
          );
        }
      } catch (err) {
        const msg =
          err instanceof ApiError ? err.message : t('加载 OMP 已录 API 失败');
        setOmpProvidersError(msg);
        // 不把后端错误原文渲染到页面（避免偶然回显宿主路径）；统一走翻译后的通用文案
        if (!silent) {
          toast.error(t('刷新失败'), t('加载 OMP 已录 API 失败'));
        }
      } finally {
        setOmpProvidersLoading(false);
      }
    },
    [toast, t],
  );

  // 090/S2：挂载及切到「全部平台 / OMP」页签时自动静默加载一次（切页不重复弹 toast）
  useEffect(() => {
    if (filterAgent !== 'all' && filterAgent !== 'omp') return;
    void loadOmpProviders(true);
  }, [filterAgent, loadOmpProviders]);

  /** I-074（052）：静默刷新 Pi 全局运行配置摘要（失败置 null 零 toast）
   * 088（S2-B/D4）：OMP 退出配置体系，不再拉取 omp 全局配置。 */
  const refreshPiGlobalRuntime = useCallback(async () => {
    setPiGlobalRuntimeLoading(true);
    try {
      setPiGlobalRuntimeData(await api.getGlobalRuntimeSettings('pi'));
    } catch {
      setPiGlobalRuntimeData(null);
    } finally {
      setPiGlobalRuntimeLoading(false);
    }
  }, []);

  // I-074（052）：首次挂载静默拉取 Pi 全局运行配置摘要（常驻卡展示）
  useEffect(() => {
    void refreshPiGlobalRuntime();
  }, [refreshPiGlobalRuntime]);

  /** 042/S2：静默同步本机 CLI 安装态（不触碰 setLoading、不重排列表，绝不引发滚动回顶）。
   * forceRefresh=true 穿透后端 30s CLI 探测缓存；失败静默保留原 Map（含 null 回落不误锁按钮） */
  const syncInstalledClis = useCallback(async (forceRefresh = false) => {
    try {
      const overview = await api.getOverview({ refresh: forceRefresh });
      const clis: CliStatus[] = overview?.clis ?? [];
      const binaryMap = new Map<string, boolean>();
      for (const cli of clis) {
        binaryMap.set(cli.binary.toLowerCase(), cli.installed);
      }
      setInstalledByBinary(binaryMap);
    } catch {
      // 静默失败：保持现有安装态不变（总览不可用时维持 null「全部视为已安装」不误锁）
    }
  }, []);

  // I-041/I-044 + 042/S2：安装状态只在首次挂载时静默拉取一次系统总览；
  // 切 Agent 页签仅发 /api/v1/profiles，恢复切页秒开（零 overview 请求）。
  useEffect(() => {
    void syncInstalledClis(false);
  }, [syncInstalledClis]);

  // 042/S2（可选焦点刷新）：页面恢复可见/获得焦点时节流（≥30s）静默穿透探测，
  // 宿主机新装 CLI 后无需整页 F5 即自动解除「未安装」锁；卸载时移除监听。
  const lastInstalledSyncAtRef = useRef(0);
  useEffect(() => {
    const syncOnFocus = () => {
      if (document.visibilityState !== 'visible') return;
      const now = Date.now();
      if (now - lastInstalledSyncAtRef.current < 30_000) return;
      lastInstalledSyncAtRef.current = now;
      void syncInstalledClis(true);
    };
    document.addEventListener('visibilitychange', syncOnFocus);
    window.addEventListener('focus', syncOnFocus);
    return () => {
      document.removeEventListener('visibilitychange', syncOnFocus);
      window.removeEventListener('focus', syncOnFocus);
    };
  }, [syncInstalledClis]);

  /** S4：运行配置保存成功后的静默刷新（不闪全页 loading，仅就地更新 profiles） */
  const refreshProfilesQuietly = useCallback(async () => {
    // I-074（052）：Pi 卡新建/编辑/复制/删除/接入/移出、全局弹窗保存等
    // 沿用本刷新入口的时机，顺带静默刷新 Pi 全局运行配置摘要
    //（088/D4：OMP 退出配置体系，不再刷新 omp 摘要）
    void refreshPiGlobalRuntime();
    try {
      const list = await api.listProfiles(filterAgent);
      // 049：ZCode 收口——与 loadProfiles 同源过滤
      setProfiles(list.filter((p) => p.agent !== 'zcode'));
    } catch (err) {
      const msg = err instanceof ApiError ? err.message : t('刷新鉴权列表失败');
      toast.error(t('刷新失败'), msg);
    }
  }, [filterAgent, toast, refreshPiGlobalRuntime]);

  // 074/S2：侧栏「↻ 检测」完成（cliScanRevision 递增）→ 静默重拉 profiles（不闪加载屏、不重排滚动），
  // 新自动建出的内置宿主默认卡即刻呈现；初始挂载不重复拉（loadProfiles 已拉过）
  const lastScanRevRef = useRef(cliScanRevision);
  useEffect(() => {
    if (cliScanRevision === lastScanRevRef.current) return;
    lastScanRevRef.current = cliScanRevision;
    void refreshProfilesQuietly();
  }, [cliScanRevision, refreshProfilesQuietly]);

  const updateProfileInList = (updated: ProfileSummary) => {
    setProfiles((prev) =>
      prev.map((p) => (p.id === updated.id ? updated : p)),
    );
  };

  const handleBatchRefreshQuotas = async () => {
    if (refreshingBatchRef.current) return;
    // 042/S2：顶栏「刷新当前配额」顺带静默穿透探测 CLI 安装态（新装 CLI 免 F5 解锁；失败静默不干扰配额刷新）
    void syncInstalledClis(true);
    const quotaProfiles = profiles.filter((p) => canQueryProfileQuota(p));
    if (quotaProfiles.length === 0) {
      toast.info(t('当前可见账号均不支持远程配额查询'));
      return;
    }
    refreshingBatchRef.current = true;
    setRefreshingBatch(true);
    try {
      const updated = await api.refreshAllQuotas({
        agent: filterAgent === 'all' ? undefined : filterAgent,
        profileIds: quotaProfiles.map((p) => p.id),
      });
      const byId = new Map(updated.map((p) => [p.id, p]));
      setProfiles((prev) => prev.map((p) => byId.get(p.id) ?? p));
      toast.success(
        t('配额刷新完成'),
        t('已按需更新 {count} 个可见账户的配额', { count: updated.length }),
      );
    } catch (err) {
      const msg = err instanceof ApiError ? err.message : t('批量刷新配额失败');
      toast.error(t('刷新配额失败'), msg);
    } finally {
      refreshingBatchRef.current = false;
      setRefreshingBatch(false);
    }
  };

  const handleRefreshQuota = async (profile: ProfileSummary) => {
    if (
      quotaBusyIdsRef.current.has(profile.id) ||
      refreshingBatchRef.current
    ) {
      return;
    }
    // 042/S2：卡片/表格单卡「刷新」顺带静默穿透探测 CLI 安装态（失败静默、不触碰 busy 态）
    void syncInstalledClis(true);
    quotaBusyIdsRef.current.add(profile.id);
    setQuotaBusyIds((prev) => {
      const next = new Set(prev);
      next.add(profile.id);
      return next;
    });
    try {
      const updated = await api.refreshProfileQuota(profile.id);
      updateProfileInList(updated);
      if (updated.quota?.error && !updated.quota?.windows.length) {
        toast.warning(t('配额查询提示 · {name}', { name: profile.name }), updated.quota.error);
      } else if (
        // 076 S1 (I-107)：已登出短路清缓存回卡（quota null + error 检测态）不误报绿色成功；
        // 注意此处用 updated.lastCheckStatus，不干扰 test-stage075 的 profile.lastCheckStatus 计数。
        !updated.quota &&
        updated.lastCheckStatus &&
        updated.lastCheckStatus !== 'valid' &&
        updated.lastCheckStatus !== 'ok' &&
        updated.lastCheckStatus !== 'warning'
      ) {
        toast.warning(
          t('配额查询提示 · {name}', { name: profile.name }),
          updated.lastCheckMessage || undefined,
        );
      } else {
        toast.success(t('已更新配额 · {name}', { name: profile.name }));
      }
    } catch (err) {
      const msg = err instanceof ApiError ? err.message : t('查询配额失败');
      toast.error(t('查询配额失败'), msg);
    } finally {
      quotaBusyIdsRef.current.delete(profile.id);
      setQuotaBusyIds((prev) => {
        const next = new Set(prev);
        next.delete(profile.id);
        return next;
      });
    }
  };

  /** D-021（073/S3）：五平台零拷贝 OAuth 卡未通过登录检测 → 从卡片重新拉起原版 CLI 登录终端
   *（antigravity 走专属 agy 终端，其余四家走通用 login-terminal；CLI 未安装由后端 400） */
  const handleRelaunchLoginTerminal = async (profile: ProfileSummary) => {
    setBusyId(profile.id);
    setBusyAction('login-terminal');
    try {
      const meta = AGENTS[profile.agent];
      const res =
        profile.agent === 'antigravity'
          ? await api.launchAntigravityLoginTerminal(profile.id)
          : await api.launchAccountLoginTerminal(profile.id);
      toast.success(
        t('已启动原版 {binary} 登录终端 · {name}', { binary: meta.binary, name: profile.name }),
        res.terminal || res.loginCommand || undefined,
      );
    } catch (err) {
      const msg = err instanceof ApiError ? err.message : t('拉起登录终端失败');
      toast.error(t('启动登录终端失败'), msg);
    } finally {
      setBusyId(null);
      setBusyAction(null);
    }
  };

  /** 074/S2（D-021 补记）：内置宿主默认卡一键「清理旧 API 残留并登录」——
   * 先备份清理宿主目录旧第三方 API 残留，再拉起原版 CLI 登录终端；成功后 Toast 提示并静默刷新卡片 */
  const handleCleanHostRemnantsAndLogin = async (profile: ProfileSummary) => {
    setBusyId(profile.id);
    setBusyAction('host-clean-login');
    try {
      const res = await api.launchAccountLoginTerminal(profile.id, {
        cleanHostApiRemnants: true,
      });
      const cleaned = res.cleanedHostApiRemnants ?? [];
      if (cleaned.length > 0) {
        toast.success(
          t('已自动备份并清理 {count} 项宿主旧第三方 API 残留', { count: cleaned.length }),
          t('已拉起原版 {binary} 登录终端，请在弹出的终端中完成官方登录', {
            binary: AGENTS[profile.agent].binary,
          }),
        );
      } else {
        toast.success(
          t('已启动原版 {binary} 登录终端 · {name}', {
            binary: AGENTS[profile.agent].binary,
            name: profile.name,
          }),
        );
      }
      await refreshProfilesQuietly();
    } catch (err) {
      const msg = err instanceof ApiError ? err.message : t('拉起登录终端失败');
      toast.error(t('启动登录终端失败'), msg);
    } finally {
      setBusyId(null);
      setBusyAction(null);
    }
  };

  const handleActivate = async (profile: ProfileSummary) => {
    setBusyId(profile.id);
    setBusyAction('activate');
    try {
      const res = await api.activateProfile(profile.id);
      toast.success(
        t('已启用 {name}（设为系统默认）', { name: res.profile.name }),
        res.backupId ? t('已自动备份原配置 ({id})', { id: res.backupId }) : undefined,
      );
      // 040/S2：防回顶——静默刷新列表，不置全页 loading 卸载卡片
      await refreshProfilesQuietly();
    } catch (err) {
      const msg = err instanceof ApiError ? err.message : t('切换默认鉴权失败');
      toast.error(t('切换失败'), msg);
    } finally {
      setBusyId(null);
      setBusyAction(null);
    }
  };

  /** 048：Pi 家族多厂商共存——接入（密钥合并写入对应 agent 目录 auth.json）/移出
   *（仅删本卡 provider 键）；沿用防回顶静默刷新；049 起后端按卡 agent 分派 Pi/OMP，文案按 agent 取 */
  const handleTogglePiLive = async (profile: ProfileSummary) => {
    const attaching = profile.piLiveEnabled !== true;
    const familyLabel = AGENTS[profile.agent].shortLabel;
    setBusyId(profile.id);
    setBusyAction(attaching ? 'pi-attach' : 'pi-detach');
    try {
      if (attaching) {
        const res = await api.attachPiProfile(profile.id);
        toast.success(
          t('已接入 {label} · {name}', { label: familyLabel, name: res.profile.name }),
          res.backupId ? t('已自动备份原配置 ({id})', { id: res.backupId }) : undefined,
        );
      } else {
        const res = await api.detachPiProfile(profile.id);
        toast.success(
          t('已移出 {label} · {name}', { label: familyLabel, name: res.profile.name }),
          res.backupId ? t('已自动备份原配置 ({id})', { id: res.backupId }) : undefined,
        );
      }
      // 040/S2：防回顶——静默刷新列表，不置全页 loading 卸载卡片
      await refreshProfilesQuietly();
    } catch (err) {
      const msg =
        err instanceof ApiError
          ? err.message
          : attaching
            ? t('接入 {label} 失败', { label: familyLabel })
            : t('移出 {label} 失败', { label: familyLabel });
      toast.error(attaching ? t('接入 {label} 失败', { label: familyLabel }) : t('移出 {label} 失败', { label: familyLabel }), msg);
    } finally {
      setBusyId(null);
      setBusyAction(null);
    }
  };

  const handleCheck = async (profile: ProfileSummary) => {
    setBusyId(profile.id);
    setBusyAction('check');
    try {
      const res = await api.checkProfile(profile.id);
      if (res.status === 'valid' || res.status === 'ok') {
        toast.success(t('检测通过 · {name}', { name: profile.name }), res.message);
      } else if (res.status === 'warning') {
        toast.warning(t('检测告警 · {name}', { name: profile.name }), res.message);
      } else {
        toast.error(t('检测异常 · {name}', { name: profile.name }), res.message);
      }
      // 040/S2：防回顶——静默刷新列表，不置全页 loading 卸载卡片
      await refreshProfilesQuietly();
    } catch (err) {
      const msg = err instanceof ApiError ? err.message : t('执行凭证检测失败');
      toast.error(t('检测失败'), msg);
    } finally {
      setBusyId(null);
      setBusyAction(null);
    }
  };

  const handleConfirmDelete = async () => {
    if (!deletingProfile) return;
    setDeletingBusy(true);
    try {
      await api.deleteProfile(deletingProfile.id);
      toast.success(t('已删除 Profile'), deletingProfile.name);
      setDeletingProfile(null);
      // 040/S2：防回顶——静默刷新列表，不置全页 loading 卸载卡片
      await refreshProfilesQuietly();
    } catch (err) {
      const msg = err instanceof ApiError ? err.message : t('删除 Profile 失败');
      toast.error(t('删除失败'), msg);
    } finally {
      setDeletingBusy(false);
    }
  };

  /** I-041：该卡平台二进制本机是否已安装（未知一律视为已安装，不误锁） */
  const isAgentInstalled = (agent: AgentKind): boolean =>
    installedByBinary?.get(AGENTS[agent].binary.toLowerCase()) ?? true;

  // S2（037）：与仪表盘同源的分区/分组/排序（filterAgent 先过滤、AGENT_ORDER 平台序、
  // 组内稳定序、空组不输出）；卡片视图双分区与表格视图行源均取自本调用
  const { authGroups, apiGroups } = partitionAndGroupProfiles(
    profiles,
    filterAgent,
  );
  // 090/S2（C188）：DB 历史 omp 档案保留在库、不删不改，但不混排进卡片视图分组（表格视图仍只读展示）
  const cardAuthGroups = authGroups.filter((group) => group.agent !== 'omp');
  const cardApiGroups = apiGroups.filter((group) => group.agent !== 'omp');
  // 074/S2：内置宿主默认卡在同平台官方 OAuth 卡片中置顶排第一（稳定排序，不打乱既有默认/名称序；
  // 表格视图行源 flatOrdered 同步重建，卡片视图与表格视图同序）
  const sortHostDefaultFirst = (groups: ProfileAgentGroup[]) =>
    groups.map((group) => ({
      ...group,
      items: [...group.items].sort(
        (a, b) =>
          Number(b.isHostDefault === true) - Number(a.isHostDefault === true),
      ),
    }));
  const hostFirstAuthGroups = sortHostDefaultFirst(cardAuthGroups);
  // 表格视图行源：保留历史 DB omp 行（只读展示），卡片视图分组已排除 omp
  const hostFirstFlatOrdered = [
    ...sortHostDefaultFirst(authGroups),
    ...apiGroups,
  ].flatMap((group) => group.items);

  // I-074（052）：Pi 分组在匹配筛选（'all'/pi）时永远存在——0 张 API 卡也不
  // 坍缩为空态，供常驻「全局运行配置」卡固定网格第一张；合成空组不进 flatOrdered
  //（表格视图行源不变）。088（S2-B/D4）：OMP 退出配置体系，不再合成 omp 空组/常驻卡。
  // 090/S2（C188）：OMP 分组位常驻（filter all/omp）——即使 DB 中 0 条 omp 档案、
  // `ompProvidersData.providers` 为空，也照常渲染分组块以提供「刷新」与唯一分组级「多开」。
  const piFamilyApiGroups: ProfileAgentGroup[] = [...cardApiGroups];
  if (filterAgent === 'all' || filterAgent === 'pi') {
    if (!piFamilyApiGroups.some((group) => group.agent === 'pi')) {
      piFamilyApiGroups.push({ agent: 'pi', items: [] });
    }
  }
  if (
    (filterAgent === 'all' || filterAgent === 'omp') &&
    !piFamilyApiGroups.some((group) => group.agent === 'omp')
  ) {
    piFamilyApiGroups.push({ agent: 'omp', items: [] });
  }
  if (
    filterAgent === 'all' ||
    filterAgent === 'pi' ||
    filterAgent === 'omp'
  ) {
    piFamilyApiGroups.sort(
      (a, b) => AGENT_ORDER.indexOf(a.agent) - AGENT_ORDER.indexOf(b.agent),
    );
  }

  const selectedMeta = filterAgent === 'all' ? null : AGENTS[filterAgent];
  const isApiFirstSelected = selectedMeta?.authStyle === 'api_first';
  // 063/D-017（T218）：五家零拷贝平台页签——顶部主按钮收口为「新建 / 绑定账号」，隐藏旧快照导入
  const isZeroCopySelected = selectedMeta?.supportsZeroCopyAccountDir === true;
  // 088（S2-B/D4）：OMP 退出配置体系，不再提供新建 API 预设入口
  const canCreateApiPreset =
    filterAgent !== 'omp' &&
    (selectedMeta === null || selectedMeta.supportsApiPreset);
  const isNonWebOAuthSelected =
    selectedMeta !== null &&
    !selectedMeta.supportsWebOAuth &&
    selectedMeta.supportsOAuthImport;
  const hasQuotaCapableInView = profiles.some((p) => canQueryProfileQuota(p));
  const isQuotaDisabledForFilter =
    selectedMeta !== null && !hasQuotaCapableInView;

  const defaultModalAgent: AgentKind =
    filterAgent === 'all' || filterAgent === 'omp' ? 'claude' : filterAgent;
  // 063（T218）：零拷贝平台（或支持凭据导入平台）页签点击顶栏按钮时精准锁定当前平台，
  // 不再回落 antigravity；all 视图与其余平台保持既有默认
  const oauthModalAgent: AgentKind =
    filterAgent === 'all'
      ? 'antigravity'
      : AGENTS[filterAgent].supportsZeroCopyAccountDir ||
          AGENTS[filterAgent].supportsOAuthImport
        ? filterAgent
        : 'antigravity';

  /** S2（037）：单卡完整渲染（原卡片视图 map 回调 1:1 抽取，全部按钮/页签/状态/交互零改动） */
  const renderProfileCard = (profile: ProfileSummary) => {
    const isBusy = busyId === profile.id || quotaBusyIds.has(profile.id);
    const agentInstalled = isAgentInstalled(profile.agent);
    const notInstalledHint = t('本机未安装 {binary}，仅保留预设，安装后即可启用', {
      binary: AGENTS[profile.agent].binary,
    });
    const checkStatus = profile.lastCheckStatus;
    // 074/S2：内置宿主默认卡宿主目录旧第三方 API 残留清单（后端只读派生；非空 → 琥珀提示 + 一键清理登录）
    const hostRemnants = profile.hostApiRemnants ?? [];
    const canQueryQuota = canQueryProfileQuota(profile);
    // 049/C033-2A：所有 Pi 卡（api_key/live_snapshot/oauth）运行配置收口到唯一全局弹窗——
    // 页签强制 primary，运行配置页签不渲染；isPiFamilyApiKey 继续限定 使用中/启用 的隐藏
    const isPiFamily = profile.agent === 'pi';
    const isPiFamilyApiKey = isPiFamily && profile.authKind === 'api_key';
    // 088（S2-B/D4）：OMP 退出配置体系——历史 omp 卡强制 primary（无运行配置页签），
    // 仅保留展示/检测/设为默认/多开/删除，隐藏编辑/运行设置/接入移出/配额/复制等配置操作
    const isOmpRetired = profile.agent === 'omp';
    const activeTab =
      isPiFamily || isOmpRetired
        ? 'primary'
        : (cardTabs[profile.id] ?? 'primary');
    // 049：Pi 家族接入/移出标题中的 agent 目录（088/D4：omp 已退出配置，仅剩 pi）
    const piFamilyDirLabel = '~/.pi/agent/auth.json';
    const runtimeSupported = supportsFileRuntimeSettings(profile.agent);
    const hasRuntimeConfig = hasConfiguredRuntimeSettings(
      profile.runtimeSettings,
    );
    // S2（039）标题行邮箱：优先配额接口返回的 accountEmail；缺省时回落 credentialHint 中的纯邮箱
    //（剥离末尾「 (OAuth)」标记；不含 @ 的摘要（如 sk-ant...1234）不视为邮箱、不展示）
    const titleEmail =
      profile.quota?.accountEmail ||
      (profile.credentialHint.includes('@')
        ? profile.credentialHint.replace(/\s*\(OAuth\)\s*$/i, '').trim()
        : '');

    return (
      <div
        key={profile.id}
        className={`flex flex-col justify-between rounded-2xl border p-5 shadow-sm shadow-sky-900/[0.04] backdrop-blur-md transition-all ${
          profile.isActiveDefault
            ? 'border-emerald-500/45 bg-white/85 ring-1 ring-emerald-500/20 dark:border-emerald-500/40 dark:bg-slate-900/90'
            : 'border-sky-200/70 bg-white/85 dark:border-slate-800 dark:bg-slate-900/80'
        }`}
      >
        {/* I-073（052）：第三方 API 卡片最顶层厂商标识条（置于页签栏之上；OAuth/快照卡不渲染） */}
        {profile.authKind === 'api_key' && (
          <ApiVendorBanner profile={profile} />
        )}
        <div>
          {/* S4 Card Top Tab Bar：左页签 + 右动作按钮，位于原徽章行上方（细分割线隔开）；
              049/C033-2A：所有 Pi 卡页签强制 primary，运行配置页签不渲染（仅留静态类型标签）；
              088/D4：OMP 退出配置体系，历史 omp 卡同样只留静态类型标签 */}
          <div className="flex flex-wrap items-center justify-between gap-2 border-b border-sky-200/60 pb-2.5 dark:border-slate-800/80">
            <div className="flex items-center gap-1">
              {!isPiFamily && !isOmpRetired ? (
                <>
                  <button
                    type="button"
                    onClick={() =>
                      setCardTabs((prev) => ({
                        ...prev,
                        [profile.id]: 'primary',
                      }))
                    }
                    className={`rounded-full px-2.5 py-1 text-xs font-medium transition-colors ${
                      activeTab === 'primary'
                        ? 'bg-indigo-500/10 text-indigo-700 ring-1 ring-indigo-500/30 dark:bg-indigo-500/15 dark:text-indigo-300'
                        : 'text-slate-500 hover:bg-slate-100 hover:text-slate-700 dark:text-slate-400 dark:hover:bg-slate-800 dark:hover:text-slate-200'
                    }`}
                  >
                    {profile.authKind === 'api_key' ? 'API' : t('鉴权')}
                  </button>
                  <button
                    type="button"
                    onClick={() =>
                      setCardTabs((prev) => ({
                        ...prev,
                        [profile.id]: 'runtime',
                      }))
                    }
                    className={`inline-flex items-center rounded-full px-2.5 py-1 text-xs font-medium transition-colors ${
                      activeTab === 'runtime'
                        ? 'bg-indigo-500/10 text-indigo-700 ring-1 ring-indigo-500/30 dark:bg-indigo-500/15 dark:text-indigo-300'
                        : 'text-slate-500 hover:bg-slate-100 hover:text-slate-700 dark:text-slate-400 dark:hover:bg-slate-800 dark:hover:text-slate-200'
                    }`}
                  >
                    {t('运行配置')}
                    {hasRuntimeConfig ? (
                      <span
                        className="ml-1 inline-block h-1.5 w-1.5 rounded-full bg-emerald-500"
                        aria-hidden="true"
                      />
                    ) : null}
                  </button>
                </>
              ) : (
                <span className="rounded-full px-2.5 py-1 text-xs font-medium text-slate-500 dark:text-slate-400">
                  {profile.authKind === 'api_key' ? 'API' : t('鉴权')}
                </span>
              )}
            </div>

            <div className="flex items-center gap-1">
              {activeTab === 'primary' &&
              profile.authKind === 'api_key' &&
              !isOmpRetired ? (
                <button
                  type="button"
                  disabled={isBusy}
                  onClick={() => {
                    setEditingProfile(null);
                    setCloningProfile(profile);
                    setFormOpen(true);
                  }}
                  className="inline-flex items-center gap-1 rounded-lg px-2 py-1 text-xs font-medium text-slate-500 transition-colors hover:bg-indigo-500/10 hover:text-indigo-600 disabled:opacity-40 dark:text-slate-400 dark:hover:text-indigo-300"
                  title={t('复制预设到其他平台')}
                >
                  <CopyPlus className="h-3.5 w-3.5" />
                  {t('复制预设')}
                </button>
              ) : null}
              {/* 088（S2-B/D4）：OMP 历史卡隐藏编辑/运行设置入口（仅保留展示与启动已有实例） */}
              {!isOmpRetired ? (
                <button
                  type="button"
                  disabled={
                    isBusy || (activeTab === 'runtime' && !runtimeSupported)
                  }
                  onClick={() => {
                    if (activeTab === 'runtime') {
                      setRuntimeProfile(profile);
                    } else {
                      setCloningProfile(null);
                      setEditingProfile(profile);
                      setFormOpen(true);
                    }
                  }}
                  className="inline-flex items-center gap-1 rounded-lg px-2 py-1 text-xs font-medium text-slate-500 transition-colors hover:bg-slate-100 hover:text-slate-700 disabled:cursor-not-allowed disabled:opacity-40 dark:text-slate-400 dark:hover:bg-slate-800 dark:hover:text-slate-200"
                  title={
                    activeTab === 'runtime'
                      ? runtimeSupported
                        ? t('编辑运行配置')
                        : t('{label} 不支持文件级运行配置', { label: AGENTS[profile.agent].label })
                      : t('编辑鉴权 / API 连接')
                  }
                >
                  <Edit3 className="h-3.5 w-3.5" />
                  {t('编辑')}
                </button>
              ) : null}
              {/* 074/S2：内置宿主默认坑位卡隐藏删除按钮（与后端 400 守卫双保险，系统内置固定坑位不可删） */}
              {profile.isHostDefault !== true ? (
                <button
                  type="button"
                  disabled={isBusy}
                  onClick={() => setDeletingProfile(profile)}
                  className="inline-flex items-center gap-1 rounded-lg px-2 py-1 text-xs font-medium text-slate-500 transition-colors hover:bg-rose-500/10 hover:text-rose-500 disabled:opacity-40 dark:text-slate-400"
                  title={t('删除整张卡片（跨页签共用）')}
                >
                  <Trash2 className="h-3.5 w-3.5" />
                  {t('删除')}
                </button>
              ) : null}
            </div>
          </div>

          {activeTab === 'primary' ? (
            <>
              {/* Top Badges Row */}
              {/* 040/S2：卡片徽章行去重平台徽章（平台在分组头/表格视图已展示，不再重复）；平台徽章保留于表格视图与 renderAgentPartition 分组头 */}
              <div className="mt-3 flex min-h-[24px] flex-wrap items-center gap-1.5">
                <PlanTierBadge
                  tier={profile.quota?.planTier}
                  redundantLabels={[
                    profile.agent,
                    AGENTS[profile.agent].label,
                    AGENTS[profile.agent].shortLabel,
                  ]}
                />
                <AuthKindBadge authKind={profile.authKind} />
                {/* 048/049：Pi 家族多厂商共存态——Pi/OMP API Key 卡显示已接入徽标（文案按 agent 取） */}
                {isPiFamilyApiKey && profile.piLiveEnabled === true ? (
                  <span className="inline-flex items-center gap-1 rounded-md border border-emerald-500/35 bg-emerald-500/15 px-2 py-0.5 text-[11px] font-medium text-emerald-700 dark:border-emerald-400/30 dark:bg-emerald-500/15 dark:text-emerald-300">
                    {t('已接入 {label}', { label: AGENTS[profile.agent].shortLabel })}
                  </span>
                ) : null}
                {/* 049：Pi/OMP API 卡隐藏「使用中」徽标（生效态以已接入绿标呈现） */}
                {profile.isActiveDefault && !isPiFamilyApiKey && !isOmpRetired ? (
                  <span className="inline-flex items-center gap-1 rounded-md border border-emerald-500/35 bg-emerald-500/15 px-2 py-0.5 text-[11px] font-semibold text-emerald-700 dark:text-emerald-300">
                    <Sparkles className="h-3 w-3" />
                    {t('使用中')}
                  </span>
                ) : null}
                {!agentInstalled ? (
                  <span className="inline-flex items-center rounded-md border border-slate-300/70 bg-slate-100 px-2 py-0.5 text-[11px] font-medium text-slate-500 dark:border-slate-700 dark:bg-slate-800/70 dark:text-slate-400">
                    {t('未安装')}
                  </span>
                ) : null}
              </div>

          {/* Title & Account Details */}
          <div className="mt-3">
            <div className="flex flex-wrap items-baseline justify-between gap-2">
              <div className="flex min-w-0 flex-wrap items-center gap-1.5">
                <h3 className="truncate text-base font-semibold text-slate-900 dark:text-slate-100">
                  {profile.name}
                </h3>
                {/* 074/S2：内置宿主默认坑位卡「默认目录」徽章（sky 色系） */}
                {profile.isHostDefault === true ? (
                  <span className="inline-flex shrink-0 items-center rounded-md border border-sky-500/35 bg-sky-500/10 px-1.5 py-0.5 text-[10px] font-medium text-sky-700 dark:border-sky-400/30 dark:bg-sky-500/15 dark:text-sky-300">
                    {t('默认目录')}
                  </span>
                ) : null}
              </div>
              {titleEmail ? (
                <span className="truncate font-mono text-xs text-slate-500 dark:text-slate-400">
                  {titleEmail}
                </span>
              ) : null}
            </div>

            {/* S2（039）去冗余：官方鉴权卡摘要行整体移除（邮箱已上标题行）；
                浅蓝信息框仅在 baseUrl/model 确有配置时渲染对应非空行，普通 OAuth / 本机快照卡直接省略空框 */}
            {profile.baseUrl || profile.model ? (
              <div className="mt-2 space-y-1.5 rounded-xl border border-sky-200/60 bg-sky-50/55 p-3 text-xs dark:border-slate-800/80 dark:bg-slate-950/70">
                {profile.baseUrl ? (
                  <div className="flex items-center justify-between gap-2">
                    <span className="shrink-0 text-slate-600 dark:text-slate-400">
                      Base URL
                    </span>
                    <span className="truncate font-mono text-[11px] text-slate-700 dark:text-slate-300">
                      {profile.baseUrl}
                    </span>
                  </div>
                ) : null}
                {profile.model ? (
                  <div className="flex items-center justify-between gap-2">
                    <span className="shrink-0 text-slate-600 dark:text-slate-400">
                      {t('默认模型')}
                    </span>
                    <span className="truncate font-mono text-[11px] text-slate-700 dark:text-slate-300">
                      {profile.model}
                    </span>
                  </div>
                ) : null}
              </div>
            ) : null}
          </div>

          {/* Quota Visualization */}
          <div className="mt-3 rounded-xl border border-sky-200/60 bg-white/75 p-3 dark:border-slate-800/80 dark:bg-slate-950/40">
            <QuotaBars
              quota={profile.quota}
              agentSupportsQuota={canQueryQuota}
            />
          </div>

          {/* Tags & Notes */}
          {profile.tags.length > 0 || profile.notes ? (
            <div className="mt-3 space-y-1.5">
              {profile.tags.length > 0 ? (
                <div className="flex flex-wrap gap-1.5">
                  {profile.tags.map((tag) => (
                    <span
                      key={tag}
                      className="rounded-md bg-sky-50/80 px-2 py-0.5 text-[11px] text-slate-700 ring-1 ring-sky-200/60 dark:bg-slate-800 dark:text-slate-300 dark:ring-0"
                    >
                      #{tag}
                    </span>
                  ))}
                </div>
              ) : null}
              {profile.notes ? (
                <p className="text-xs text-slate-600 dark:text-slate-400">
                  {profile.notes}
                </p>
              ) : null}
            </div>
          ) : null}

          {/* Last Manual Check Status */}
          {checkStatus ? (
            <div className="mt-3 flex items-start gap-2 rounded-lg border border-sky-200/60 bg-sky-50/55 px-3 py-2 text-xs dark:border-slate-800 dark:bg-slate-950/50">
              {checkStatus === 'valid' || checkStatus === 'ok' ? (
                <CheckCircle2 className="mt-0.5 h-3.5 w-3.5 shrink-0 text-emerald-500" />
              ) : checkStatus === 'warning' ? (
                <AlertTriangle className="mt-0.5 h-3.5 w-3.5 shrink-0 text-amber-500" />
              ) : (
                <XCircle className="mt-0.5 h-3.5 w-3.5 shrink-0 text-rose-500" />
              )}
              <div className="min-w-0 flex-1">
                <div className="flex items-center justify-between gap-2">
                  <span className="truncate font-medium text-slate-700 dark:text-slate-200">
                    {profile.lastCheckMessage || checkStatus}
                  </span>
                  <span className="shrink-0 font-mono text-[10px] text-slate-500 dark:text-slate-400">
                    {formatDateTime(profile.lastCheckedAt)}
                  </span>
                </div>
              </div>
            </div>
          ) : null}

          {/* D-021（073/S3）：五家零拷贝平台 OAuth 卡未通过登录检测 → 引导重新拉起登录终端 / 点「检测」
              （074/S2：内置宿主默认坑位卡走下方专属残留清理/登录区块，不重复渲染本引导） */}
          {AGENTS[profile.agent].supportsZeroCopyAccountDir &&
          profile.authKind === 'oauth' &&
          profile.isHostDefault !== true &&
          profile.lastCheckStatus !== 'valid' &&
          profile.lastCheckStatus !== 'warning' &&
          profile.lastCheckStatus !== 'ok' ? (
            <div className="mt-3 flex flex-wrap items-center justify-between gap-2 rounded-xl border border-violet-500/30 bg-violet-500/5 px-3 py-2.5 text-xs text-violet-700 dark:border-violet-400/30 dark:bg-violet-500/10 dark:text-violet-300">
              <span className="min-w-0 flex-1 leading-relaxed">
                {t('该 {label} 账号尚未通过登录检测：可重新拉起原版 {binary} 登录终端完成官方授权，完成后点击「检测」刷新状态。', { label: AGENTS[profile.agent].label, binary: AGENTS[profile.agent].binary })}
              </span>
              <button
                type="button"
                disabled={isBusy}
                onClick={() => handleRelaunchLoginTerminal(profile)}
                className="inline-flex shrink-0 items-center gap-1 rounded-lg border border-violet-500/35 bg-violet-500/10 px-2.5 py-1.5 text-[11px] font-semibold text-violet-700 transition-colors hover:bg-violet-500/20 disabled:opacity-50 dark:text-violet-300"
              >
                <Terminal className="h-3.5 w-3.5" />
                {t('重新拉起登录终端')}
              </button>
            </div>
          ) : null}

          {/* 074/S2：内置宿主默认坑位卡专属区块——琥珀色宿主旧第三方 API 残留提示 + 一键「清理旧 API 残留并登录」；
              未通过登录检测时直接展示「启动原版 {binary} 登录终端」按钮（与后端 400 守卫/元数据派生双保险）
              088/D4：OMP 历史卡隐藏该写配置区块（仅保留展示与已有实例启动） */}
          {profile.isHostDefault === true && !isOmpRetired ? (
            <div className="mt-3 space-y-2">
              {hostRemnants.length > 0 ? (
                <div className="rounded-xl border border-amber-500/40 bg-amber-500/10 px-3 py-2.5 text-xs leading-relaxed text-amber-800 dark:border-amber-400/30 dark:bg-amber-500/10 dark:text-amber-200">
                  <div className="flex items-start gap-2 font-semibold">
                    <AlertTriangle className="mt-0.5 h-3.5 w-3.5 shrink-0" />
                    <span>{t('检测到宿主默认目录存在旧第三方 API 残留：')}</span>
                  </div>
                  <ul className="mt-1.5 list-disc space-y-0.5 pl-4 font-mono text-[11px]">
                    {hostRemnants.map((file) => (
                      <li key={file}>{file}</li>
                    ))}
                  </ul>
                  <button
                    type="button"
                    disabled={isBusy}
                    onClick={() => handleCleanHostRemnantsAndLogin(profile)}
                    className="mt-2 inline-flex items-center gap-1.5 rounded-lg border border-amber-500/40 bg-amber-500/15 px-2.5 py-1.5 text-[11px] font-semibold text-amber-700 transition-colors hover:bg-amber-500/25 disabled:opacity-50 dark:text-amber-200"
                  >
                    {isBusy && busyAction === 'host-clean-login' ? (
                      <Loader2 className="h-3.5 w-3.5 animate-spin" />
                    ) : (
                      <Terminal className="h-3.5 w-3.5" />
                    )}
                    {t('清理旧 API 残留并登录')}
                  </button>
                </div>
              ) : null}
              {profile.lastCheckStatus !== 'valid' &&
              profile.lastCheckStatus !== 'warning' &&
              profile.lastCheckStatus !== 'ok' ? (
                <div className="flex flex-wrap items-center justify-between gap-2 rounded-xl border border-violet-500/30 bg-violet-500/5 px-3 py-2.5 text-xs text-violet-700 dark:border-violet-400/30 dark:bg-violet-500/10 dark:text-violet-300">
                  <span className="min-w-0 flex-1 leading-relaxed">
                    {t('宿主默认目录尚未通过登录检测：拉起原版 {binary} 登录终端完成官方授权，完成后点击「检测」刷新状态。', { binary: AGENTS[profile.agent].binary })}
                  </span>
                  <button
                    type="button"
                    disabled={isBusy}
                    onClick={() => handleRelaunchLoginTerminal(profile)}
                    className="inline-flex shrink-0 items-center gap-1 rounded-lg border border-violet-500/35 bg-violet-500/10 px-2.5 py-1.5 text-[11px] font-semibold text-violet-700 transition-colors hover:bg-violet-500/20 disabled:opacity-50 dark:text-violet-300"
                  >
                    <Terminal className="h-3.5 w-3.5" />
                    {t('启动原版 {binary} 登录终端', { binary: AGENTS[profile.agent].binary })}
                  </button>
                </div>
              ) : null}
            </div>
          ) : null}
            </>
          ) : !runtimeSupported ? (
            /* 运行配置页签：不支持文件级运行配置的平台 → 简洁说明 */
            <div className="mt-3 flex items-start gap-2 rounded-xl border border-slate-200/70 bg-slate-50/60 px-3 py-3 text-xs dark:border-slate-800 dark:bg-slate-950/50">
              <Info className="mt-0.5 h-3.5 w-3.5 shrink-0 text-slate-400" />
              <span className="text-slate-500 dark:text-slate-400">
                {t('{label} 暂不支持文件级运行配置，运行参数跟随 CLI 自身默认设置。', { label: AGENTS[profile.agent].label })}
              </span>
            </div>
          ) : !hasRuntimeConfig ? (
            /* 运行配置页签：已支持但未配置 → 引导配置 */
            <div className="mt-3 flex flex-col items-start gap-2.5 rounded-xl border border-dashed border-sky-300/70 bg-sky-50/50 px-3 py-3.5 dark:border-slate-700 dark:bg-slate-950/40">
              <span className="text-xs text-slate-500 dark:text-slate-400">
                {t('尚未配置该卡运行参数，当前全部跟随 CLI 默认设置。')}
              </span>
              <button
                type="button"
                onClick={() => setRuntimeProfile(profile)}
                className="inline-flex items-center gap-1.5 rounded-lg bg-indigo-600 px-3 py-1.5 text-xs font-medium text-white shadow-sm transition-colors hover:bg-indigo-500"
              >
                <Settings2 className="h-3.5 w-3.5" />
                {t('立即配置运行参数')}
              </button>
            </div>
          ) : (
            /* 运行配置页签：四项运行配置摘要键值对 */
            <div className="mt-3 space-y-1.5 rounded-xl border border-sky-200/60 bg-sky-50/55 p-3 text-xs dark:border-slate-800/80 dark:bg-slate-950/70">
              {buildRuntimeSummaryItems(
                profile.runtimeSettings,
                profile.runtimeCapabilities,
              ).map(
                (item) => (
                  <div
                    key={item.label}
                    className={`flex ${
                      item.multiline ? 'items-start' : 'items-center'
                    } justify-between gap-2`}
                  >
                    <span className="shrink-0 text-slate-600 dark:text-slate-400">
                      {t(item.label)}
                    </span>
                    <span
                      className={`${
                        item.multiline ? 'break-words text-right' : 'truncate'
                      } font-mono text-slate-700 dark:text-slate-200`}
                    >
                      {item.value}
                    </span>
                  </div>
                ),
              )}
            </div>
          )}
        </div>

        {/* Actions Footer */}
        <div className="mt-4 flex flex-wrap items-center justify-between gap-1.5 border-t border-sky-200/60 pt-3.5 dark:border-slate-800/80">
          <div className="flex flex-wrap items-center gap-1">
            {canQueryQuota ? (
              <button
                type="button"
                disabled={isBusy || refreshingBatch}
                onClick={() => handleRefreshQuota(profile)}
                title={t('刷新配额')}
                className="inline-flex items-center gap-1 rounded-lg border border-sky-200/80 bg-white/85 px-2 py-1 text-[11px] whitespace-nowrap font-medium text-slate-700 transition-colors hover:bg-white disabled:opacity-50 dark:border-slate-700 dark:bg-slate-800/80 dark:text-slate-200 dark:hover:bg-slate-800"
              >
                {quotaBusyIds.has(profile.id) ? (
                  <Loader2 className="h-3 w-3 animate-spin" />
                ) : (
                  <Gauge className="h-3 w-3 text-indigo-500" />
                )}
                {t('刷新')}
              </button>
            ) : null}

            <button
              type="button"
              disabled={isBusy}
              onClick={() => handleCheck(profile)}
              className="inline-flex items-center gap-1 rounded-lg border border-sky-200/80 bg-white/85 px-2 py-1 text-[11px] whitespace-nowrap font-medium text-slate-700 transition-colors hover:bg-white disabled:opacity-50 dark:border-slate-700 dark:bg-slate-800/80 dark:text-slate-200 dark:hover:bg-slate-800"
            >
              {isBusy && busyAction === 'check' ? (
                <Loader2 className="h-3 w-3 animate-spin" />
              ) : (
                <ShieldCheck className="h-3 w-3 text-sky-500" />
              )}
              {t('检测')}
            </button>
          </div>

          <div className="flex flex-wrap items-center gap-1">
            <button
              type="button"
              disabled={isBusy || !agentInstalled}
              onClick={() =>
                profile.agent === 'omp'
                  ? onLaunchWithProfile('omp')
                  : onLaunchWithProfile(profile.agent, profile.id)
              }
              title={agentInstalled ? undefined : notInstalledHint}
              className="inline-flex items-center gap-1 rounded-lg border border-indigo-500/30 bg-indigo-500/10 px-2 py-1 text-[11px] whitespace-nowrap font-medium text-indigo-600 transition-colors hover:bg-indigo-500/20 disabled:opacity-50 dark:text-indigo-300"
            >
              <Rocket className="h-3 w-3" />
              {t('多开')}
            </button>

            {/* 048/049：Pi 家族多厂商共存——Pi/OMP API Key 卡在「启用(设为默认)」旁提供接入/移出紧凑按钮 */}
            {isPiFamilyApiKey ? (
              profile.piLiveEnabled === true ? (
                <button
                  type="button"
                  disabled={isBusy || !agentInstalled}
                  onClick={() => handleTogglePiLive(profile)}
                  title={
                    agentInstalled
                      ? t('从 {dir} 移出该卡 provider（不影响其他厂商）', { dir: piFamilyDirLabel })
                      : notInstalledHint
                  }
                  className="inline-flex items-center gap-1 rounded-lg border border-rose-500/30 bg-rose-500/10 px-2 py-1 text-[11px] whitespace-nowrap font-medium text-rose-600 transition-colors hover:bg-rose-500/20 disabled:opacity-50 dark:text-rose-300"
                >
                  {isBusy && busyAction === 'pi-detach' ? (
                    <Loader2 className="h-3 w-3 animate-spin" />
                  ) : null}
                  {t('移出 {label}', { label: AGENTS[profile.agent].shortLabel })}
                </button>
              ) : (
                <button
                  type="button"
                  disabled={isBusy || !agentInstalled}
                  onClick={() => handleTogglePiLive(profile)}
                  title={
                    agentInstalled
                      ? t('合并写入 {dir}（多厂商共存，不影响其他厂商）', { dir: piFamilyDirLabel })
                      : notInstalledHint
                  }
                  className="inline-flex items-center gap-1 rounded-lg border border-emerald-500/30 bg-emerald-500/10 px-2 py-1 text-[11px] whitespace-nowrap font-medium text-emerald-700 transition-colors hover:bg-emerald-500/20 disabled:opacity-50 dark:text-emerald-300"
                >
                  {isBusy && busyAction === 'pi-attach' ? (
                    <Loader2 className="h-3 w-3 animate-spin" />
                  ) : null}
                  {t('接入 {label}', { label: AGENTS[profile.agent].shortLabel })}
                </button>
              )
            ) : null}

            {/* 049：Pi/OMP API 卡隐藏「启用(设为默认)」按钮（生效 = 接入，运行配置收口到全局弹窗）；
                090/S2（C188）：历史 omp 卡同样隐藏（否则误导为可切换生效配置） */}
            {!isPiFamilyApiKey && !isOmpRetired ? (
              <button
                type="button"
                disabled={isBusy || profile.isActiveDefault || !agentInstalled}
                onClick={() => handleActivate(profile)}
                title={agentInstalled ? undefined : notInstalledHint}
                className={`inline-flex items-center gap-1 rounded-lg px-2.5 py-1 text-[11px] whitespace-nowrap font-medium transition-colors ${
                  profile.isActiveDefault
                    ? 'cursor-default border border-emerald-500/30 bg-emerald-500/10 text-emerald-700 dark:text-emerald-300'
                    : 'bg-emerald-600 text-white hover:bg-emerald-500 disabled:opacity-50'
                }`}
              >
                {profile.isActiveDefault ? t('使用中') : t('启用(设为默认)')}
              </button>
            ) : null}
          </div>
        </div>
      </div>
    );
  };

  /** I-074（052）：常驻 Pi「全局运行配置」卡（API 分组网格第一张固定渲染）
   * 088（S2-B/D4）：OMP 退出配置体系，本卡仅服务 pi。 */
  const renderPiGlobalRuntimeCard = () => (
    <PiGlobalRuntimeCard
      agent="pi"
      title={`⚙️ ${AGENTS.pi.shortLabel} 全局运行配置`}
      data={piGlobalRuntimeData}
      loading={piGlobalRuntimeLoading}
      onOpenEdit={() => setGlobalRuntimeAgent('pi')}
    />
  );

  /** 090/S2：OMP 已录 API 来源标签（后端枚举 → 只读文件标签，不回显宿主路径/密钥） */
  const ompSourceLabel = (source: string): string => {
    if (source === 'agent_db') return 'agent.db';
    if (source === 'models_yml') return 'models.yml';
    if (source === 'auth_json') return 'auth.json';
    return 'OMP';
  };

  /** 090/S2：OMP 单张只读 provider 卡（绝无启用/使用中/多开/编辑/复制/删除/接入等动作按钮） */
  const renderOmpProviderCard = (entry: OmpProviderEntry) => (
    <div
      key={entry.providerId}
      data-testid="omp-provider-card"
      data-provider-id={entry.providerId}
      className="flex flex-col justify-between rounded-xl border border-sky-200/60 bg-sky-50/55 p-3.5 dark:border-slate-800 dark:bg-slate-950/60"
    >
      <div className="space-y-2">
        <div className="flex flex-wrap items-center gap-1.5">
          <h3 className="truncate text-sm font-semibold text-slate-900 dark:text-slate-100">
            {entry.displayName}
          </h3>
          <span className="rounded-md border border-amber-500/30 bg-amber-500/10 px-1.5 py-0.5 text-[10px] font-medium text-amber-700 dark:border-amber-400/30 dark:text-amber-300">
            {entry.authType === 'oauth' ? 'OAuth' : 'API Key'}
          </span>
          {entry.disabled ? (
            <span className="rounded-md border border-slate-400/40 bg-slate-500/10 px-1.5 py-0.5 text-[10px] font-medium text-slate-600 dark:text-slate-300">
              {t('已停用')}
            </span>
          ) : null}
        </div>
        <div className="truncate font-mono text-[11px] text-slate-500 dark:text-slate-400">
          {entry.providerId}
        </div>
        <div className="flex flex-wrap items-center gap-1">
          {(entry.sources ?? []).map((source) => (
            <span
              key={source}
              className="rounded bg-slate-100 px-1.5 py-0.5 font-mono text-[10px] text-slate-600 dark:bg-slate-800 dark:text-slate-300"
            >
              {ompSourceLabel(source)}
            </span>
          ))}
        </div>
        {entry.baseUrl ? (
          <div className="flex items-center justify-between gap-2 text-[11px]">
            <span className="shrink-0 text-slate-600 dark:text-slate-400">
              Base URL
            </span>
            <span className="truncate font-mono text-slate-700 dark:text-slate-300">
              {entry.baseUrl}
            </span>
          </div>
        ) : null}
        {(entry.configuredModels ?? []).length > 0 ? (
          <div className="text-[11px] text-slate-600 dark:text-slate-400">
            <span>{t('已录模型')}</span>
            <div className="mt-1 flex flex-wrap gap-1">
              {(entry.configuredModels ?? []).map((model) => (
                <span
                  key={model}
                  className="rounded bg-white/80 px-1.5 py-0.5 font-mono text-[10px] text-slate-700 ring-1 ring-sky-200/60 dark:bg-slate-900 dark:text-slate-300 dark:ring-0"
                >
                  {model}
                </span>
              ))}
            </div>
          </div>
        ) : null}
      </div>
      <div className="mt-3 border-t border-sky-200/60 pt-2 text-[11px] text-slate-500 dark:border-slate-800 dark:text-slate-400">
        {t('多 API 同时生效 · 只读同步')}
      </div>
    </div>
  );

  /** 090/S2：OMP 专属只读分组——单一「刷新」+ 唯一分组级「多开」，卡片区无任何配置动作 */
  const renderOmpGroup = () => {
    const ompInstalled = isAgentInstalled('omp');
    const notInstalledHint = t('本机未安装 {binary}，仅保留预设，安装后即可启用', {
      binary: AGENTS.omp.binary,
    });
    const ompProviders = ompProvidersData?.providers ?? [];
    const defaultModel = ompProvidersData?.configSummary?.defaultModel?.trim();

    return (
      <div data-testid="omp-group" className="space-y-3">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div className="flex flex-wrap items-center gap-2">
            <span className="flex h-7 w-7 items-center justify-center rounded-lg border border-sky-200/70 bg-sky-50/75 dark:border-slate-800 dark:bg-slate-950">
              <AgentBrandIcon agent="omp" size={20} />
            </span>
            <AgentBadge agent="omp" />
            <span className="font-mono text-xs text-slate-500 dark:text-slate-400">
              {t('{count} 个已录 API', { count: ompProviders.length })}
            </span>
            {defaultModel ? (
              <span className="rounded-full border border-sky-200/70 bg-sky-50/70 px-2 py-0.5 font-mono text-[11px] text-slate-600 dark:border-slate-800 dark:bg-slate-950 dark:text-slate-400">
                {t('默认模型：{model}', { model: defaultModel })}
              </span>
            ) : null}
          </div>
          <div className="flex flex-wrap items-center gap-1.5">
            <button
              type="button"
              data-testid="omp-refresh-btn"
              disabled={ompProvidersLoading}
              onClick={() => void loadOmpProviders(false)}
              title={t('从宿主 ~/.omp/agent/ 只读同步已录 API')}
              className="inline-flex items-center gap-1 rounded-md border border-sky-200/80 bg-white/85 px-2 py-1 text-[11px] whitespace-nowrap font-medium text-slate-700 transition-colors hover:bg-white disabled:opacity-50 dark:border-slate-700 dark:bg-slate-800/80 dark:text-slate-200 dark:hover:bg-slate-800"
            >
              <RefreshCw
                className={`h-3 w-3 ${ompProvidersLoading ? 'animate-spin' : ''}`}
              />
              {t('刷新')}
            </button>
            <button
              type="button"
              data-testid="omp-launch-btn"
              disabled={!ompInstalled}
              onClick={() => onLaunchWithProfile('omp')}
              title={ompInstalled ? undefined : notInstalledHint}
              className="inline-flex items-center gap-1 rounded-md border border-indigo-500/30 bg-indigo-500/10 px-2.5 py-1 text-[11px] whitespace-nowrap font-medium text-indigo-600 transition-colors hover:bg-indigo-500/20 disabled:opacity-50 dark:text-indigo-300"
            >
              <Rocket className="h-3 w-3" />
              {t('多开')}
            </button>
          </div>
        </div>

        {ompProvidersData?.warning ? (
          <div className="flex items-start gap-2 rounded-xl border border-amber-500/35 bg-amber-500/10 px-3 py-2.5 text-xs leading-relaxed text-amber-800 dark:border-amber-400/30 dark:bg-amber-500/10 dark:text-amber-200">
            <AlertTriangle className="mt-0.5 h-3.5 w-3.5 shrink-0" />
            <span>{ompProvidersData.warning}</span>
          </div>
        ) : null}
        {ompProvidersError ? (
          <div className="flex items-start gap-2 rounded-xl border border-rose-500/35 bg-rose-500/10 px-3 py-2.5 text-xs leading-relaxed text-rose-700 dark:border-rose-400/30 dark:bg-rose-500/10 dark:text-rose-300">
            <XCircle className="mt-0.5 h-3.5 w-3.5 shrink-0" />
            <span>{t('加载 OMP 已录 API 失败')}</span>
          </div>
        ) : null}

        {ompProviders.length === 0 ? (
          <div className="rounded-xl border border-dashed border-sky-200/80 bg-sky-50/55 px-4 py-5 text-xs leading-relaxed text-slate-600 dark:border-slate-800 dark:bg-slate-950/40 dark:text-slate-400">
            {ompProvidersLoading
              ? t('正在同步 OMP 已录 API...')
              : t('尚未在 ~/.omp/agent/ 检测到已录 API，请在 omp CLI 中录入后点击「刷新」同步。')}
          </div>
        ) : (
          <div className="grid grid-cols-1 gap-3 md:grid-cols-2 xl:grid-cols-3">
            {ompProviders.map((entry) => renderOmpProviderCard(entry))}
          </div>
        )}

        <p className="text-[11px] leading-relaxed text-slate-500 dark:text-slate-400">
          {t('OMP 使用宿主 ~/.omp/agent/ 中已录入的全部 API，多厂商同时生效；本分组为只读同步，卡片区不提供任何配置或切换动作。')}
        </p>
      </div>
    );
  };

  /**
   * S2（037）：双分区渲染（与仪表盘同构）：分区标题头（含数量徽标）
   * → 逐平台分组头（AgentBrandIcon + 平台名 + 数量）→ 组内完整功能卡片 grid。
   * I-074（052）：showPiFamilyGlobalCard=true（仅第三方 API 接入分区）时，Pi
   * 分组网格第一张固定渲染常驻「全局运行配置」卡（088/D4：omp 不再挂载）。
   */
  const renderAgentPartition = (
    title: string,
    subtitle: string,
    partitionIcon: typeof Globe,
    partitionIconClass: string,
    groups: ProfileAgentGroup[],
    showPiFamilyGlobalCard = false,
  ) => {
    const PartitionIcon = partitionIcon;
    return (
      <section className="rounded-2xl border border-sky-200/70 bg-white/70 p-4 shadow-sm shadow-sky-900/[0.04] backdrop-blur-md dark:border-slate-800 dark:bg-slate-900/70">
        <div className="flex flex-wrap items-center justify-between gap-2 border-b border-sky-200/60 pb-3 dark:border-slate-800/80">
          <div className="flex items-center gap-2">
            <span
              className={`flex h-7 w-7 items-center justify-center rounded-lg border ${partitionIconClass}`}
            >
              <PartitionIcon className="h-4 w-4" />
            </span>
            <h2 className="text-sm font-semibold text-slate-800 dark:text-slate-200">
              {title}
            </h2>
            <span className="rounded-full border border-sky-200/70 bg-sky-50/70 px-2 py-0.5 font-mono text-[11px] text-slate-600 dark:border-slate-800 dark:bg-slate-950 dark:text-slate-400">
              {groups.reduce(
                (total, group) =>
                  total +
                  (group.agent === 'omp'
                    ? (ompProvidersData?.providers?.length ?? 0)
                    : group.items.length),
                0,
              )}{' '}
              {t('个账户')}
            </span>
          </div>
          <span className="text-[11px] text-slate-500 dark:text-slate-400">
            {t(subtitle)}
          </span>
        </div>
        <div className="mt-4 space-y-5">
          {groups.map((group) =>
            group.agent === 'omp' ? (
              /* 090/S2：OMP 专属只读分组（刷新 + 唯一分组级多开；卡片区无任何配置动作） */
              <div key={group.agent}>{renderOmpGroup()}</div>
            ) : (
              <div key={group.agent} className="space-y-3">
              <div className="flex items-center gap-2">
                <span className="flex h-7 w-7 items-center justify-center rounded-lg border border-sky-200/70 bg-sky-50/75 dark:border-slate-800 dark:bg-slate-950">
                  <AgentBrandIcon agent={group.agent} size={20} />
                </span>
                <AgentBadge agent={group.agent} />
                <span className="font-mono text-xs text-slate-500 dark:text-slate-400">
                  {t('{count} 个档案', { count: group.items.length })}
                </span>
              </div>
              <div className="grid grid-cols-1 gap-4 lg:grid-cols-2 xl:grid-cols-3">
                {/* I-074（052）：Pi 网格第一张固定渲染常驻「全局运行配置」卡（API 卡片依次排在其后）
                    088/D4：OMP 退出配置体系，omp 分组不再挂载全局运行配置卡 */}
                {showPiFamilyGlobalCard && group.agent === 'pi'
                  ? renderPiGlobalRuntimeCard()
                  : null}
                {group.items.map((profile) => renderProfileCard(profile))}
              </div>
            </div>
            ),
          )}
        </div>
      </section>
    );
  };

  return (
    <div className="space-y-6">
      {/* Header */}
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div className="flex items-center gap-3">
          {filterAgent !== 'all' ? (
            <span className="flex h-10 w-10 shrink-0 items-center justify-center rounded-xl border border-sky-200/70 bg-white/80 shadow-sm shadow-sky-900/[0.04] backdrop-blur-sm dark:border-slate-800 dark:bg-slate-900/80">
              <AgentBrandIcon agent={filterAgent} size={24} />
            </span>
          ) : null}
          <div>
            <h1 className="text-xl font-semibold tracking-tight text-slate-900 dark:text-slate-100">
              {filterAgent === 'all'
                ? t('鉴权管理')
                : t('{label} · 鉴权管理', { label: AGENTS[filterAgent].label })}
            </h1>
            <p className="mt-1 text-sm text-slate-600 dark:text-slate-400">
              {t('集中管理各平台零拷贝官方账号与第三方 API 预设，支持按需查询配额与一键切换默认')}
            </p>
          </div>
        </div>

        <div className="flex flex-wrap items-center gap-2">
          {/* 088（S2-B/D4）：OMP 已退出配置体系，页签不再提供 OAuth / 导入 / 新建入口 */}
          {!isApiFirstSelected && filterAgent !== 'omp' ? (
            <button
              type="button"
              onClick={() => setOAuthOpen(true)}
              className={
                isZeroCopySelected ? (
                  // 063（T218）：零拷贝平台页签主按钮「新建 / 绑定账号」高亮主色
                  'inline-flex items-center gap-2 rounded-lg bg-indigo-600 px-3.5 py-2 text-sm font-medium text-white shadow-sm transition-colors hover:bg-indigo-500'
                ) : isNonWebOAuthSelected ? (
                  'inline-flex items-center gap-2 rounded-lg border border-violet-500/35 bg-violet-500/10 px-3.5 py-2 text-sm font-medium text-violet-700 transition-colors hover:bg-violet-500/20 dark:border-violet-400/30 dark:bg-violet-500/15 dark:text-violet-300'
                ) : (
                  'inline-flex items-center gap-2 rounded-lg bg-indigo-600 px-3.5 py-2 text-sm font-medium text-white shadow-sm transition-colors hover:bg-indigo-500'
                )
              }
            >
              <Globe className="h-4 w-4" />
              {isZeroCopySelected
                ? t('新建 / 绑定账号')
                : isNonWebOAuthSelected
                  ? t('导入 OAuth 凭据')
                  : t('OAuth 登录 / 导入')}
            </button>
          ) : null}

          {/* 063/D-017（T218）：五家零拷贝平台页签不再提供「导入本机当前鉴权」旧快照入口；
              088/D4：OMP 退出配置体系，omp 页签同样不提供导入入口 */}
          {!isZeroCopySelected && filterAgent !== 'omp' ? (
            <button
              type="button"
              onClick={() => setImportOpen(true)}
              className="inline-flex items-center gap-2 rounded-lg border border-sky-200/80 bg-white/80 px-3.5 py-2 text-sm font-medium text-slate-700 shadow-sm shadow-sky-900/[0.04] backdrop-blur-sm transition-colors hover:bg-white dark:border-slate-700 dark:bg-slate-900 dark:text-slate-200 dark:shadow-none dark:hover:bg-slate-800"
            >
              <Download className="h-4 w-4 text-emerald-500" />
              {t('导入本机当前鉴权')}
            </button>
          ) : null}

          {canCreateApiPreset ? (
            <button
              type="button"
              onClick={() => {
                setEditingProfile(null);
                setCloningProfile(null);
                setFormOpen(true);
              }}
              className={
                isApiFirstSelected
                  ? 'inline-flex items-center gap-2 rounded-lg bg-indigo-600 px-3.5 py-2 text-sm font-medium text-white shadow-sm transition-colors hover:bg-indigo-500'
                  : 'inline-flex items-center gap-2 rounded-lg border border-amber-500/35 bg-amber-500/10 px-3.5 py-2 text-sm font-medium text-amber-700 transition-colors hover:bg-amber-500/20 dark:border-amber-400/30 dark:bg-amber-500/15 dark:text-amber-300 dark:hover:bg-amber-500/25'
              }
            >
              <Plus className="h-4 w-4" />
              {t('新建 API 预设')}
            </button>
          ) : null}
        </div>
      </div>

      {/* Toolbar (Row 1) + Elastic Multi-Line Platform Filter Tabs (Row 2+) */}
      <div className="space-y-2.5 rounded-xl border border-sky-200/70 bg-white/85 p-3 shadow-sm shadow-sky-900/[0.04] backdrop-blur-md dark:border-slate-800 dark:bg-slate-900/80">
        {/* Row 1: Fixed Summary + Quota Refresh + View Mode Toggle */}
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div className="flex items-center gap-2 text-xs text-slate-600 dark:text-slate-400">
            <span className="font-medium text-slate-700 dark:text-slate-300">
              {filterAgent === 'all' ? t('全部平台') : AGENTS[filterAgent].label}
            </span>
            <span className="rounded-full border border-sky-200/70 bg-sky-50/70 px-2 py-0.5 font-mono text-[11px] text-slate-600 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-300">
              {t('{count} 个档案', { count: profiles.length })}
            </span>
          </div>

          <div className="flex flex-wrap items-center gap-2">
            {/* 052/I-074：原「⚙️ 全局运行配置」文字钮已由 Pi/OMP 分组第一张常驻卡取代
               （卡片标题保留 ⚙️ 字面锚点，编辑入口收敛为常驻卡底部按钮，免双入口） */}
            <button
              type="button"
              onClick={handleBatchRefreshQuotas}
              disabled={
                refreshingBatch ||
                loading ||
                isQuotaDisabledForFilter ||
                !hasQuotaCapableInView
              }
              title={
                isQuotaDisabledForFilter
                  ? t('该平台暂不支持远程配额查询')
                  : t('按需刷新当前可见账户配额')
              }
              className="inline-flex items-center gap-1.5 rounded-lg border border-indigo-500/30 bg-indigo-500/10 px-3 py-1.5 text-xs font-medium text-indigo-600 transition-colors hover:bg-indigo-500/20 disabled:opacity-50 dark:text-indigo-300"
            >
              <RefreshCw
                className={`h-3.5 w-3.5 ${refreshingBatch ? 'animate-spin' : ''}`}
              />
              {refreshingBatch ? t('刷新中...') : t('刷新当前配额')}
            </button>

            {/* Card / Table View Toggle */}
            <div className="inline-flex items-center rounded-lg border border-sky-200/70 bg-sky-50/65 p-0.5 dark:border-slate-700 dark:bg-slate-950">
              <button
                type="button"
                onClick={() => setViewMode('card')}
                className={`inline-flex items-center gap-1 rounded-md px-2.5 py-1 text-xs font-medium transition-colors ${
                  viewMode === 'card'
                    ? 'bg-white text-slate-900 shadow-sm dark:bg-slate-800 dark:text-slate-100'
                    : 'text-slate-600 hover:text-slate-900 dark:text-slate-400 dark:hover:text-slate-200'
                }`}
                title={t('卡片视图')}
              >
                <LayoutGrid className="h-3.5 w-3.5" />
                {t('卡片')}
              </button>
              <button
                type="button"
                onClick={() => setViewMode('table')}
                className={`inline-flex items-center gap-1 rounded-md px-2.5 py-1 text-xs font-medium transition-colors ${
                  viewMode === 'table'
                    ? 'bg-white text-slate-900 shadow-sm dark:bg-slate-800 dark:text-slate-100'
                    : 'text-slate-600 hover:text-slate-900 dark:text-slate-400 dark:hover:text-slate-200'
                }`}
                title={t('表格视图')}
              >
                <Table2 className="h-3.5 w-3.5" />
                {t('表格')}
              </button>
            </div>
          </div>
        </div>

        {/* Row 2+: Elastic Agent Platform Pills (auto-wraps cleanly across multiple rows) */}
        <div className="flex flex-wrap items-center gap-2 border-t border-sky-200/60 pt-2.5 dark:border-slate-800/80">
          <button
            type="button"
            onClick={() => setFilterAgent('all')}
            className={`rounded-lg px-2.5 py-1.5 text-xs font-medium transition-colors ${
              filterAgent === 'all'
                ? 'bg-white text-blue-700 shadow-sm shadow-sky-900/5 ring-1 ring-sky-300/80 dark:bg-indigo-600 dark:text-white dark:shadow-none dark:ring-0'
                : 'text-slate-700 hover:bg-sky-50/80 dark:text-slate-400 dark:hover:bg-slate-800'
            }`}
          >
            {t('全部平台')}
          </button>
          {AGENT_ORDER.map((kind) => {
            const meta = AGENTS[kind];
            const active = filterAgent === kind;
            return (
              <button
                key={kind}
                type="button"
                onClick={() => setFilterAgent(kind)}
                className={`inline-flex items-center gap-1.5 rounded-lg px-2.5 py-1.5 text-xs font-medium transition-colors ${
                  active
                    ? 'bg-white text-blue-700 shadow-sm shadow-sky-900/5 ring-1 ring-sky-300/80 dark:bg-indigo-600 dark:text-white dark:shadow-none dark:ring-0'
                    : 'text-slate-700 hover:bg-sky-50/80 dark:text-slate-400 dark:hover:bg-slate-800'
                }`}
              >
                <AgentBrandIcon agent={kind} size={14} />
                {meta.shortLabel === 'Agy' ? 'Antigravity' : meta.shortLabel}
              </button>
            );
          })}
        </div>
      </div>

      {/* Profiles Content */}
      {loading ? (
        <div className="flex items-center justify-center rounded-2xl border border-sky-200/70 bg-white/85 py-16 text-sm text-slate-500 shadow-sm shadow-sky-900/[0.04] backdrop-blur-md dark:border-slate-800 dark:bg-slate-900/80 dark:text-slate-400">
          <Loader2 className="mr-2 h-4 w-4 animate-spin" />
          {t('正在加载鉴权档案...')}
        </div>
      ) : profiles.length === 0 &&
        filterAgent !== 'all' &&
        filterAgent !== 'pi' &&
        filterAgent !== 'omp' ? (
        <div className="flex flex-col items-center justify-center rounded-2xl border border-dashed border-sky-200/80 bg-white/65 px-6 py-16 text-center backdrop-blur-md dark:border-slate-800 dark:bg-slate-900/40">
          <KeyRound className="h-10 w-10 text-sky-300 dark:text-slate-700" />
          <h3 className="mt-3 text-sm font-medium text-slate-700 dark:text-slate-300">
            {t('暂无鉴权档案')}
          </h3>
          <p className="mt-1 max-w-md text-xs text-slate-600 dark:text-slate-400">
            {isApiFirstSelected
              ? t('当前平台以多厂商 API 预设与本机快照为主，请点击上方「新建 API 预设」或「导入本机当前鉴权」。')
              : isZeroCopySelected
                ? t('当前平台已统一采用 D-017 零拷贝账号目录方案，请点击上方「新建 / 绑定账号」选择「绑定宿主主号」（免重登）或「新建独立副号」。')
                : t('你可以点击上方「OAuth 登录 / 导入」直接网页授权或粘贴 Token，也可以导入本机快照或新建 API Key 预设。')}
          </p>
        </div>
      ) : viewMode === 'card' ? (
        /* S2（037）双分区卡片视图：上半区「官方鉴权登录」/ 下半区「第三方 API 接入」
           （复用共用 partitionAndGroupProfiles，与仪表盘同构；单卡渲染抽取为 renderProfileCard） */
        <div className="space-y-6">
          {authGroups.length > 0
            ? renderAgentPartition(
                t('官方鉴权登录'),
                t('官方 OAuth 账号与本机登录态快照，支持按需刷新配额'),
                Globe,
                'border-violet-500/35 bg-violet-500/10 text-violet-600 dark:text-violet-300',
                hostFirstAuthGroups,
              )
            : null}
          {piFamilyApiGroups.length > 0
            ? renderAgentPartition(
                t('第三方 API 接入'),
                t('第三方 API Key 预设按 base_url 路由查询剩余额度'),
                KeyRound,
                'border-amber-500/35 bg-amber-500/10 text-amber-600 dark:text-amber-300',
                piFamilyApiGroups,
                true,
              )
            : null}
        </div>
      ) : (
        /* Table View */
        <div className="overflow-hidden rounded-2xl border border-sky-200/70 bg-white/85 shadow-sm shadow-sky-900/[0.04] backdrop-blur-md dark:border-slate-800 dark:bg-slate-900/80">
          <div className="overflow-x-auto">
            <table className="w-full min-w-[920px] border-collapse text-left text-xs">
              <thead>
                <tr className="border-b border-sky-200/70 bg-sky-50/65 text-[11px] font-semibold uppercase tracking-wider text-slate-600 dark:border-slate-800 dark:bg-slate-950/70 dark:text-slate-400">
                  <th className="px-4 py-3">{t('账户名称 / 邮箱')}</th>
                  <th className="px-4 py-3">{t('平台与等级')}</th>
                  <th className="px-4 py-3">{t('鉴权类型')}</th>
                  <th className="w-[290px] px-4 py-3">{t('剩余配额')}</th>
                  <th className="px-4 py-3">{t('状态与更新时间')}</th>
                  <th className="px-4 py-3 text-right">{t('快捷操作')}</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-sky-100/90 dark:divide-slate-800/80">
                {hostFirstFlatOrdered.map((profile) => {
                  const isBusy =
                    busyId === profile.id || quotaBusyIds.has(profile.id);
                  const agentInstalled = isAgentInstalled(profile.agent);
                  const notInstalledHint = t('本机未安装 {binary}，仅保留预设，安装后即可启用', {
                    binary: AGENTS[profile.agent].binary,
                  });
                  const canQueryQuota = canQueryProfileQuota(profile);
                  // 049/C033-2A：所有 Pi 卡隐藏单卡运行配置 ⚙️；
                  // isPiFamilyApiKey 继续限定 使用中徽标/启用按钮 的隐藏（仅 api_key）
                  const isPiFamily = profile.agent === 'pi';
                  const isPiFamilyApiKey =
                    isPiFamily && profile.authKind === 'api_key';
                  // 088（S2-B/D4）：OMP 历史卡隐藏编辑/复制/运行设置/配额等配置操作
                  const isOmpRetired = profile.agent === 'omp';
                  const updatedStr =
                    formatQuotaUpdatedAt(profile.quota?.updatedAt) ||
                    formatDateTime(profile.updatedAt);

                  return (
                    <tr
                      key={profile.id}
                      className={`transition-colors hover:bg-sky-50/55 dark:hover:bg-slate-950/50 ${
                        profile.isActiveDefault
                          ? 'bg-emerald-500/[0.04]'
                          : ''
                      }`}
                    >
                      {/* Account Name / Email */}
                      <td className="px-4 py-3.5 align-top">
                        <div className="flex flex-wrap items-center gap-1.5">
                          <span className="text-sm font-semibold text-slate-900 dark:text-slate-100">
                            {profile.name}
                          </span>
                          {/* 049：Pi/OMP API 卡隐藏「使用中」徽标（生效态以已接入绿标呈现） */}
                          {profile.isActiveDefault && !isPiFamilyApiKey && !isOmpRetired ? (
                            <span className="inline-flex items-center gap-0.5 rounded border border-emerald-500/35 bg-emerald-500/15 px-1.5 py-0.5 text-[10px] font-semibold text-emerald-700 dark:text-emerald-300">
                              <Sparkles className="h-2.5 w-2.5" />
                              {t('使用中')}
                            </span>
                          ) : null}
                          {/* 074/S2：内置宿主默认坑位卡「默认目录」徽章（sky 色系） */}
                          {profile.isHostDefault === true ? (
                            <span className="inline-flex items-center rounded border border-sky-500/35 bg-sky-500/10 px-1.5 py-0.5 text-[10px] font-medium text-sky-700 dark:border-sky-400/30 dark:bg-sky-500/15 dark:text-sky-300">
                              {t('默认目录')}
                            </span>
                          ) : null}
                        </div>
                        <div className="mt-1 truncate font-mono text-[11px] text-slate-500 dark:text-slate-400">
                          {profile.quota?.accountEmail ||
                            profile.credentialHint ||
                            '—'}
                        </div>
                      </td>

                      {/* Platform & Tier */}
                      <td className="px-4 py-3.5 align-top">
                        <div className="flex flex-col items-start gap-1.5">
                          <AgentBadge agent={profile.agent} />
                          <PlanTierBadge
                            tier={profile.quota?.planTier}
                            redundantLabels={[
                              profile.agent,
                              AGENTS[profile.agent].label,
                              AGENTS[profile.agent].shortLabel,
                            ]}
                          />
                        </div>
                      </td>

                      {/* Auth Kind */}
                      <td className="px-4 py-3.5 align-top">
                        <div className="space-y-1">
                          <AuthKindBadge authKind={profile.authKind} />
                          {/* 049：Pi 家族接入态徽标（与卡片视图同源文案） */}
                          {isPiFamilyApiKey && profile.piLiveEnabled === true ? (
                            <span className="inline-flex w-fit items-center rounded-md border border-emerald-500/35 bg-emerald-500/15 px-1.5 py-0.5 text-[10px] font-medium text-emerald-700 dark:border-emerald-400/30 dark:bg-emerald-500/15 dark:text-emerald-300">
                              {t('已接入 {label}', { label: AGENTS[profile.agent].shortLabel })}
                            </span>
                          ) : null}
                          {profile.model ? (
                            <div className="truncate font-mono text-[11px] text-slate-500 dark:text-slate-400">
                              {profile.model}
                            </div>
                          ) : null}
                        </div>
                      </td>

                      {/* Quota Bars */}
                      <td className="px-4 py-3.5 align-top">
                        <QuotaBars
                          quota={profile.quota}
                          compact
                          agentSupportsQuota={canQueryQuota}
                        />
                      </td>

                      {/* Status & Updated */}
                      <td className="px-4 py-3.5 align-top">
                        <div className="space-y-1">
                          {profile.lastCheckStatus ? (
                            <div className="flex items-center gap-1.5">
                              {profile.lastCheckStatus === 'valid' ||
                              profile.lastCheckStatus === 'ok' ? (
                                <CheckCircle2 className="h-3.5 w-3.5 shrink-0 text-emerald-500" />
                              ) : profile.lastCheckStatus === 'warning' ? (
                                <AlertTriangle className="h-3.5 w-3.5 shrink-0 text-amber-500" />
                              ) : (
                                <XCircle className="h-3.5 w-3.5 shrink-0 text-rose-500" />
                              )}
                              <span className="max-w-[160px] truncate text-slate-700 dark:text-slate-200">
                                {profile.lastCheckMessage ||
                                  profile.lastCheckStatus}
                              </span>
                            </div>
                          ) : (
                            <span className="text-slate-400">{t('待检测')}</span>
                          )}
                          <div className="font-mono text-[10px] text-slate-400">
                            {updatedStr}
                          </div>
                        </div>
                      </td>

                      {/* Quick Actions */}
                      <td className="px-4 py-3.5 text-right align-top">
                        <div className="inline-flex flex-wrap items-center justify-end gap-1">
                          {canQueryQuota ? (
                            <button
                              type="button"
                              disabled={isBusy || refreshingBatch}
                              onClick={() => handleRefreshQuota(profile)}
                              title={t('刷新配额')}
                              className="inline-flex items-center gap-1 rounded-md border border-sky-200/80 bg-white/85 px-2 py-1 text-[11px] font-medium text-slate-700 hover:bg-white disabled:opacity-50 dark:border-slate-700 dark:bg-slate-800 dark:text-slate-200 dark:hover:bg-slate-700"
                            >
                              {quotaBusyIds.has(profile.id) ? (
                                <Loader2 className="h-3 w-3 animate-spin" />
                              ) : (
                                <Gauge className="h-3 w-3 text-indigo-500" />
                              )}
                              {t('刷新')}
                            </button>
                          ) : null}

                          <button
                            type="button"
                            disabled={isBusy}
                            onClick={() => handleCheck(profile)}
                            title={t('手动检测')}
                            className="rounded-md border border-sky-200/80 bg-white/85 p-1.5 text-slate-600 hover:bg-white disabled:opacity-50 dark:border-slate-700 dark:bg-slate-800 dark:text-slate-300 dark:hover:bg-slate-700"
                          >
                            <ShieldCheck className="h-3.5 w-3.5 text-sky-500" />
                          </button>

                          <button
                            type="button"
                            disabled={isBusy || !agentInstalled}
                            onClick={() =>
                              profile.agent === 'omp'
                                ? onLaunchWithProfile('omp')
                                : onLaunchWithProfile(profile.agent, profile.id)
                            }
                            title={
                              agentInstalled
                                ? t('以此鉴权多开')
                                : t('本机未安装 {binary}，仅保留预设，安装后即可启用', { binary: AGENTS[profile.agent].binary })
                            }
                            className="rounded-md border border-indigo-500/30 bg-indigo-500/10 p-1.5 text-indigo-600 hover:bg-indigo-500/20 disabled:opacity-50 dark:text-indigo-300"
                          >
                            <Rocket className="h-3.5 w-3.5" />
                          </button>

                          {/* 049：Pi/OMP API 卡隐藏「启用(设为默认)」按钮（生效 = 接入，与卡片视图同源）；
                              090/S2（C188）：历史 omp 行同样隐藏 */}
                          {!isPiFamilyApiKey && !isOmpRetired ? (
                            <button
                              type="button"
                              disabled={isBusy || profile.isActiveDefault || !agentInstalled}
                              onClick={() => handleActivate(profile)}
                              title={agentInstalled ? undefined : notInstalledHint}
                              className={`whitespace-nowrap rounded-md px-2 py-1 text-[11px] font-medium ${
                                profile.isActiveDefault
                                  ? 'cursor-default border border-emerald-500/30 bg-emerald-500/10 text-emerald-700 dark:text-emerald-300'
                                  : 'bg-emerald-600 text-white hover:bg-emerald-500 disabled:opacity-50'
                              }`}
                            >
                              {profile.isActiveDefault ? t('使用中') : t('启用(设为默认)')}
                            </button>
                          ) : null}

                          {profile.authKind === 'api_key' && !isOmpRetired ? (
                            <button
                              type="button"
                              disabled={isBusy}
                              onClick={() => {
                                setEditingProfile(null);
                                setCloningProfile(profile);
                                setFormOpen(true);
                              }}
                              title={t('复制预设到其他平台')}
                              className="rounded-md p-1.5 text-slate-400 hover:bg-indigo-500/10 hover:text-indigo-600 dark:hover:text-indigo-300"
                            >
                              <CopyPlus className="h-3.5 w-3.5" />
                            </button>
                          ) : null}

                          {/* S4：运行配置快捷入口（打开 RuntimeSettingsModal）；
                              049/C033-2A：所有 Pi 卡（含快照/OAuth）收口到唯一全局运行配置弹窗，单卡 ⚙️ 不再展示；
                              088/D4：OMP 退出配置体系，历史 omp 卡同样不展示 */}
                          {!isPiFamily && !isOmpRetired ? (
                            <button
                              type="button"
                              disabled={isBusy}
                              onClick={() => setRuntimeProfile(profile)}
                              title={t('运行配置')}
                              className="rounded-md p-1.5 text-slate-400 hover:bg-sky-500/10 hover:text-sky-600 dark:hover:text-sky-300"
                            >
                              <Settings2 className="h-3.5 w-3.5" />
                            </button>
                          ) : null}

                          {/* 088（S2-B/D4）：OMP 历史卡隐藏编辑入口 */}
                          {!isOmpRetired ? (
                            <button
                              type="button"
                              disabled={isBusy}
                              onClick={() => {
                                setCloningProfile(null);
                                setEditingProfile(profile);
                                setFormOpen(true);
                              }}
                              title={t('编辑')}
                              className="rounded-md p-1.5 text-slate-400 hover:bg-slate-100 hover:text-slate-700 dark:hover:bg-slate-800 dark:hover:text-slate-200"
                            >
                              <Edit3 className="h-3.5 w-3.5" />
                            </button>
                          ) : null}

                          {/* 074/S2：内置宿主默认坑位卡隐藏删除按钮（与后端 400 守卫双保险，系统内置固定坑位不可删） */}
                          {profile.isHostDefault !== true ? (
                            <button
                              type="button"
                              disabled={isBusy}
                              onClick={() => setDeletingProfile(profile)}
                              title={t('删除')}
                              className="rounded-md p-1.5 text-slate-400 hover:bg-rose-500/10 hover:text-rose-500"
                            >
                              <Trash2 className="h-3.5 w-3.5" />
                            </button>
                          ) : null}
                        </div>
                      </td>
                    </tr>
                  );
                })}
              </tbody>
            </table>
          </div>
        </div>
      )}

      {/* Modals */}
      <OAuthLoginModal
        open={oauthOpen}
        initialAgent={oauthModalAgent}
        onClose={() => setOAuthOpen(false)}
        onSuccess={() => refreshProfilesQuietly()}
      />

      <ImportLiveModal
        open={importOpen}
        initialAgent={defaultModalAgent}
        onClose={() => setImportOpen(false)}
        onImported={() => refreshProfilesQuietly()}
      />

      <ProfileFormModal
        open={formOpen}
        editingProfile={editingProfile}
        cloneFrom={cloningProfile}
        initialAgent={defaultModalAgent}
        onClose={() => {
          setFormOpen(false);
          setEditingProfile(null);
          setCloningProfile(null);
        }}
        onSaved={() => refreshProfilesQuietly()}
      />

      {/* S4：每卡运行配置编辑弹窗（保存成功后静默刷新列表） */}
      {runtimeProfile ? (
        <RuntimeSettingsModal
          profile={runtimeProfile}
          open={true}
          onClose={() => setRuntimeProfile(null)}
          onSaved={() => {
            void refreshProfilesQuietly();
          }}
        />
      ) : null}

      {/* 049：Pi/OMP 唯一全局运行配置弹窗（保存成功后沿既有静默刷新） */}
      {globalRuntimeAgent ? (
        <RuntimeSettingsModal
          open={true}
          mode="global"
          globalAgent={globalRuntimeAgent}
          onClose={() => setGlobalRuntimeAgent(null)}
          onSaved={() => {
            void refreshProfilesQuietly();
          }}
        />
      ) : null}

      <ConfirmModal
        open={Boolean(deletingProfile)}
        title={t('确认删除鉴权档案？')}
        description={t('即将永久删除「{name}」。该操作不会改动已运行的系统默认文件，但无法恢复此加密快照或密钥。', { name: deletingProfile?.name ?? '' })}
        confirmLabel={t('确认删除')}
        loading={deletingBusy}
        onConfirm={handleConfirmDelete}
        onCancel={() => setDeletingProfile(null)}
      />
    </div>
  );
}
