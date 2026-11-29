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
  CliStatus,
  GlobalRuntimeSettingsResponse,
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
  onLaunchWithProfile: (agent: AgentKind, profileId: string) => void;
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
 * 非空判定：9 字段全空视为「未配置」（运行配置页签绿点与引导按钮共用）。
 * Y7（030·S3）：enabledModels 不再计入——仅同步启用列表不代表实质调优参数已配置。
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
      (s.modelCompactOverrides && Object.keys(s.modelCompactOverrides).length > 0),
  );
}

/** token 数 → 600K / 1M / 原样数字 */
function formatCompactTokens(tokens: number): string {
  if (tokens % 1_000_000 === 0) return `${tokens / 1_000_000}M`;
  if (tokens % 1_000 === 0) return `${tokens / 1_000}K`;
  return String(tokens);
}

/** S3 契约四项摘要：默认主模型(+默认思考) / 逐模型思考明细 / Subagent / 自动 Compact 触发上限(+例外明细) */
function buildRuntimeSummaryItems(
  s: ProfileRuntimeSettings | null | undefined,
): { label: string; value: string; multiline?: boolean }[] {
  if (!s) return [];
  // 默认主模型 + 默认思考等级同行拼接（如 glm-5.4 · max；全无 = CLI 默认）
  const modelParts = [s.defaultModel, s.defaultThinkingLevel].filter(
    (v): v is string => Boolean(v),
  );
  const perModelEntries = Object.entries(s.modelThinkingLevels ?? {});
  const perModelValue =
    perModelEntries.length > 0
      ? perModelEntries.map(([id, lv]) => (lv ? `${id}: ${lv}` : id)).join(' · ')
      : translateText('跟随全局');
  const subagentParts = [s.subagentModel, s.subagentThinkingLevel].filter(
    (v): v is string => Boolean(v),
  );
  // 全局触发上限（600K / CLI 默认）+ modelCompactOverrides 非空时顺带展示例外明细
  const compactValue = [
    s.autoCompactTriggerTokens != null
      ? formatCompactTokens(s.autoCompactTriggerTokens)
      : translateText('CLI 默认'),
    ...Object.entries(s.modelCompactOverrides ?? {}).map(
      ([id, tokens]) => translateText('例外 {id}: {tokens}', { id, tokens: formatCompactTokens(tokens) }),
    ),
  ].join(' · ');
  return [
    { label: translateText('默认主模型'), value: modelParts.length > 0 ? modelParts.join(' · ') : translateText('CLI 默认') },
    { label: translateText('逐模型思考'), value: perModelValue, multiline: perModelEntries.length > 0 },
    {
      label: 'Subagent',
      value: subagentParts.length > 0 ? subagentParts.join(' · ') : translateText('自动选择'),
    },
    { label: translateText('自动 Compact 触发上限'), value: compactValue, multiline: compactValue.includes(' · ') },
  ];
}

export function ProfilesPage({
  initialFilter = 'all',
  onLaunchWithProfile,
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
  /** 049：当前打开全局运行配置弹窗的 agent（null = 关闭）；Pi/OMP 页签顶部唯一全局入口 */
  const [globalRuntimeAgent, setGlobalRuntimeAgent] = useState<'pi' | 'omp' | null>(null);
  /** I-074（052）：Pi/OMP 全局运行配置摘要（常驻卡展示；静默加载，失败置 null 绝不弹 toast） */
  const [piFamilyRuntimeData, setPiFamilyRuntimeData] = useState<{
    pi: GlobalRuntimeSettingsResponse | null;
    omp: GlobalRuntimeSettingsResponse | null;
  }>({ pi: null, omp: null });
  const [piFamilyRuntimeLoading, setPiFamilyRuntimeLoading] = useState<{
    pi: boolean;
    omp: boolean;
  }>({ pi: false, omp: false });
  /** I-041：二进制名(小写) → 本机是否安装（overview.clis 投影）；null = 总览不可用，视为全部已安装不误锁 */
  const [installedByBinary, setInstalledByBinary] = useState<Map<
    string,
    boolean
  > | null>(null);

  useEffect(() => {
    setFilterAgent(initialFilter);
  }, [initialFilter]);

  const loadProfiles = useCallback(async () => {
    setLoading(true);
    try {
      const list = await api.listProfiles(filterAgent);
      // 049（T177/D-016）：ZCode 收口——前端全站隐藏 zcode 档案（存量数据后端仍返回）
      setProfiles(list.filter((p) => p.agent !== 'zcode'));
    } catch (err) {
      const msg = err instanceof ApiError ? err.message : t('无法获取鉴权列表');
      toast.error(t('加载失败'), msg);
    } finally {
      setLoading(false);
    }
  }, [filterAgent, toast]);

  useEffect(() => {
    loadProfiles();
  }, [loadProfiles]);

  /** I-074（052）：静默刷新 Pi/OMP 两份全局运行配置摘要（并发独立，失败置 null 零 toast） */
  const refreshPiFamilyRuntime = useCallback(async () => {
    setPiFamilyRuntimeLoading({ pi: true, omp: true });
    const [piResult, ompResult] = await Promise.allSettled([
      api.getGlobalRuntimeSettings('pi'),
      api.getGlobalRuntimeSettings('omp'),
    ]);
    setPiFamilyRuntimeData({
      pi: piResult.status === 'fulfilled' ? piResult.value : null,
      omp: ompResult.status === 'fulfilled' ? ompResult.value : null,
    });
    setPiFamilyRuntimeLoading({ pi: false, omp: false });
  }, []);

  // I-074（052）：首次挂载静默拉取 Pi/OMP 全局运行配置摘要（常驻卡展示）
  useEffect(() => {
    void refreshPiFamilyRuntime();
  }, [refreshPiFamilyRuntime]);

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
    // I-074（052）：Pi/OMP 卡新建/编辑/复制/删除/接入/移出、全局弹窗保存等
    // 沿用本刷新入口的时机，顺带静默刷新两份全局运行配置摘要
    void refreshPiFamilyRuntime();
    try {
      const list = await api.listProfiles(filterAgent);
      // 049：ZCode 收口——与 loadProfiles 同源过滤
      setProfiles(list.filter((p) => p.agent !== 'zcode'));
    } catch (err) {
      const msg = err instanceof ApiError ? err.message : t('刷新鉴权列表失败');
      toast.error(t('刷新失败'), msg);
    }
  }, [filterAgent, toast]);

  const updateProfileInList = (updated: ProfileSummary) => {
    setProfiles((prev) =>
      prev.map((p) => (p.id === updated.id ? updated : p)),
    );
  };

  const handleBatchRefreshQuotas = async () => {
    // 042/S2：顶栏「刷新当前配额」顺带静默穿透探测 CLI 安装态（新装 CLI 免 F5 解锁；失败静默不干扰配额刷新）
    void syncInstalledClis(true);
    const quotaProfiles = profiles.filter((p) => canQueryProfileQuota(p));
    if (quotaProfiles.length === 0) {
      toast.info(t('当前可见账号均不支持远程配额查询'));
      return;
    }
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
      setRefreshingBatch(false);
    }
  };

  const handleRefreshQuota = async (profile: ProfileSummary) => {
    // 042/S2：卡片/表格单卡「刷新」顺带静默穿透探测 CLI 安装态（失败静默、不触碰 busy 态）
    void syncInstalledClis(true);
    setBusyId(profile.id);
    setBusyAction('quota');
    try {
      const updated = await api.refreshProfileQuota(profile.id);
      updateProfileInList(updated);
      if (updated.quota?.error && !updated.quota?.windows.length) {
        toast.warning(t('配额查询提示 · {name}', { name: profile.name }), updated.quota.error);
      } else {
        toast.success(t('已更新配额 · {name}', { name: profile.name }));
      }
    } catch (err) {
      const msg = err instanceof ApiError ? err.message : t('查询配额失败');
      toast.error(t('查询配额失败'), msg);
    } finally {
      setBusyId(null);
      setBusyAction(null);
    }
  };

  /** S4：Antigravity 副号未完成登录时，从卡片重新拉起原版 agy 登录终端（CLI 未安装由后端 400） */
  const handleLaunchAgyLoginTerminal = async (profile: ProfileSummary) => {
    setBusyId(profile.id);
    setBusyAction('agy-terminal');
    try {
      const res = await api.launchAntigravityLoginTerminal(profile.id);
      toast.success(
        t('已启动原版 agy 登录终端 · {name}', { name: profile.name }),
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
  const { authGroups, apiGroups, flatOrdered } = partitionAndGroupProfiles(
    profiles,
    filterAgent,
  );

  // I-074（052）：Pi/OMP 分组在匹配筛选（'all'/pi/omp）时永远存在——0 张 API 卡也不
  // 坍缩为空态，供常驻「全局运行配置」卡固定网格第一张；合成空组不进 flatOrdered
  //（表格视图行源不变）
  const piFamilyApiGroups: ProfileAgentGroup[] = [...apiGroups];
  if (filterAgent === 'all' || filterAgent === 'pi' || filterAgent === 'omp') {
    for (const kind of ['pi', 'omp'] as const) {
      if (filterAgent !== 'all' && filterAgent !== kind) continue;
      if (!piFamilyApiGroups.some((group) => group.agent === kind)) {
        piFamilyApiGroups.push({ agent: kind, items: [] });
      }
    }
    piFamilyApiGroups.sort(
      (a, b) => AGENT_ORDER.indexOf(a.agent) - AGENT_ORDER.indexOf(b.agent),
    );
  }

  const selectedMeta = filterAgent === 'all' ? null : AGENTS[filterAgent];
  const isApiFirstSelected = selectedMeta?.authStyle === 'api_first';
  // 063/D-017（T218）：五家零拷贝平台页签——顶部主按钮收口为「新建 / 绑定账号」，隐藏旧快照导入
  const isZeroCopySelected = selectedMeta?.supportsZeroCopyAccountDir === true;
  const canCreateApiPreset = selectedMeta === null || selectedMeta.supportsApiPreset;
  const isNonWebOAuthSelected =
    selectedMeta !== null &&
    !selectedMeta.supportsWebOAuth &&
    selectedMeta.supportsOAuthImport;
  const hasQuotaCapableInView = profiles.some((p) => canQueryProfileQuota(p));
  const isQuotaDisabledForFilter =
    selectedMeta !== null && !hasQuotaCapableInView;

  const defaultModalAgent: AgentKind =
    filterAgent === 'all' ? 'claude' : filterAgent;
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
    const isBusy = busyId === profile.id;
    const agentInstalled = isAgentInstalled(profile.agent);
    const notInstalledHint = t('本机未安装 {binary}，仅保留预设，安装后即可启用', {
      binary: AGENTS[profile.agent].binary,
    });
    const checkStatus = profile.lastCheckStatus;
    const canQueryQuota = canQueryProfileQuota(profile);
    // 049/C033-2A：所有 Pi/OMP 卡（api_key/live_snapshot/oauth）运行配置收口到唯一全局弹窗——
    // 页签强制 primary，运行配置页签不渲染；isPiFamilyApiKey 继续限定 使用中/启用 的隐藏
    const isPiFamily = profile.agent === 'pi' || profile.agent === 'omp';
    const isPiFamilyApiKey = isPiFamily && profile.authKind === 'api_key';
    const activeTab = isPiFamily
      ? 'primary'
      : (cardTabs[profile.id] ?? 'primary');
    // 049：Pi 家族接入/移出标题中的 agent 目录（OMP = ~/.omp/agent，Pi = ~/.pi/agent）
    const piFamilyDirLabel =
      profile.agent === 'omp' ? '~/.omp/agent/auth.json' : '~/.pi/agent/auth.json';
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
              049/C033-2A：所有 Pi/OMP 卡页签强制 primary，运行配置页签不渲染（仅留静态类型标签） */}
          <div className="flex flex-wrap items-center justify-between gap-2 border-b border-sky-200/60 pb-2.5 dark:border-slate-800/80">
            <div className="flex items-center gap-1">
              {!isPiFamily ? (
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
              {activeTab === 'primary' && profile.authKind === 'api_key' ? (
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
                {profile.isActiveDefault && !isPiFamilyApiKey ? (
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
              <h3 className="text-base font-semibold text-slate-900 dark:text-slate-100">
                {profile.name}
              </h3>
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

          {/* S4：Antigravity 副号新建后尚未通过检测 → 引导重新拉起登录终端 / 点「检测」 */}
          {profile.agent === 'antigravity' &&
          !(checkStatus === 'valid' || checkStatus === 'ok') ? (
            <div className="mt-3 flex flex-wrap items-center justify-between gap-2 rounded-xl border border-violet-500/30 bg-violet-500/5 px-3 py-2.5 text-xs text-violet-700 dark:border-violet-400/30 dark:bg-violet-500/10 dark:text-violet-300">
              <span className="min-w-0 flex-1 leading-relaxed">
                {t('该 Antigravity 账号尚未通过登录检测：可重新拉起原版 agy 登录终端完成官方授权，完成后点击「检测」刷新邮箱。')}
              </span>
              <button
                type="button"
                disabled={isBusy}
                onClick={() => handleLaunchAgyLoginTerminal(profile)}
                className="inline-flex shrink-0 items-center gap-1 rounded-lg border border-violet-500/35 bg-violet-500/10 px-2.5 py-1.5 text-[11px] font-semibold text-violet-700 transition-colors hover:bg-violet-500/20 disabled:opacity-50 dark:text-violet-300"
              >
                <Terminal className="h-3.5 w-3.5" />
                {t('重新拉起登录终端')}
              </button>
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
              {buildRuntimeSummaryItems(profile.runtimeSettings).map(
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
                disabled={isBusy}
                onClick={() => handleRefreshQuota(profile)}
                title={t('刷新配额')}
                className="inline-flex items-center gap-1 rounded-lg border border-sky-200/80 bg-white/85 px-2 py-1 text-[11px] whitespace-nowrap font-medium text-slate-700 transition-colors hover:bg-white disabled:opacity-50 dark:border-slate-700 dark:bg-slate-800/80 dark:text-slate-200 dark:hover:bg-slate-800"
              >
                {isBusy && busyAction === 'quota' ? (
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
                onLaunchWithProfile(profile.agent, profile.id)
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

            {/* 049：Pi/OMP API 卡隐藏「启用(设为默认)」按钮（生效 = 接入，运行配置收口到全局弹窗） */}
            {!isPiFamilyApiKey ? (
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

  /** I-074（052）：常驻「全局运行配置」卡（Pi/OMP API 分组网格第一张固定渲染） */
  const renderPiFamilyGlobalCard = (agent: 'pi' | 'omp') => (
    <PiGlobalRuntimeCard
      agent={agent}
      title={`⚙️ ${AGENTS[agent].shortLabel} 全局运行配置`}
      data={piFamilyRuntimeData[agent]}
      loading={piFamilyRuntimeLoading[agent]}
      onOpenEdit={() => setGlobalRuntimeAgent(agent)}
    />
  );

  /**
   * S2（037）：双分区渲染（与仪表盘同构）：分区标题头（含数量徽标）
   * → 逐平台分组头（AgentBrandIcon + 平台名 + 数量）→ 组内完整功能卡片 grid。
   * I-074（052）：showPiFamilyGlobalCard=true（仅第三方 API 接入分区）时，Pi/OMP
   * 分组网格第一张固定渲染常驻「全局运行配置」卡。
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
              {groups.reduce((total, group) => total + group.items.length, 0)}{' '}
              {t('个账户')}
            </span>
          </div>
          <span className="text-[11px] text-slate-500 dark:text-slate-400">
            {t(subtitle)}
          </span>
        </div>
        <div className="mt-4 space-y-5">
          {groups.map((group) => (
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
                {/* I-074（052）：Pi/OMP 网格第一张固定渲染常驻「全局运行配置」卡（API 卡片依次排在其后） */}
                {showPiFamilyGlobalCard &&
                (group.agent === 'pi' || group.agent === 'omp')
                  ? renderPiFamilyGlobalCard(group.agent)
                  : null}
                {group.items.map((profile) => renderProfileCard(profile))}
              </div>
            </div>
          ))}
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
          {!isApiFirstSelected ? (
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

          {/* 063/D-017（T218）：五家零拷贝平台页签不再提供「导入本机当前鉴权」旧快照入口 */}
          {!isZeroCopySelected ? (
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
                authGroups,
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
                {flatOrdered.map((profile) => {
                  const isBusy = busyId === profile.id;
                  const agentInstalled = isAgentInstalled(profile.agent);
                  const notInstalledHint = t('本机未安装 {binary}，仅保留预设，安装后即可启用', {
                    binary: AGENTS[profile.agent].binary,
                  });
                  const canQueryQuota = canQueryProfileQuota(profile);
                  // 049/C033-2A：所有 Pi/OMP 卡隐藏单卡运行配置 ⚙️；
                  // isPiFamilyApiKey 继续限定 使用中徽标/启用按钮 的隐藏（仅 api_key）
                  const isPiFamily =
                    profile.agent === 'pi' || profile.agent === 'omp';
                  const isPiFamilyApiKey =
                    isPiFamily && profile.authKind === 'api_key';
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
                          {profile.isActiveDefault && !isPiFamilyApiKey ? (
                            <span className="inline-flex items-center gap-0.5 rounded border border-emerald-500/35 bg-emerald-500/15 px-1.5 py-0.5 text-[10px] font-semibold text-emerald-700 dark:text-emerald-300">
                              <Sparkles className="h-2.5 w-2.5" />
                              {t('使用中')}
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
                              disabled={isBusy}
                              onClick={() => handleRefreshQuota(profile)}
                              title={t('刷新配额')}
                              className="inline-flex items-center gap-1 rounded-md border border-sky-200/80 bg-white/85 px-2 py-1 text-[11px] font-medium text-slate-700 hover:bg-white disabled:opacity-50 dark:border-slate-700 dark:bg-slate-800 dark:text-slate-200 dark:hover:bg-slate-700"
                            >
                              {isBusy && busyAction === 'quota' ? (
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
                              onLaunchWithProfile(profile.agent, profile.id)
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

                          {/* 049：Pi/OMP API 卡隐藏「启用(设为默认)」按钮（生效 = 接入，与卡片视图同源） */}
                          {!isPiFamilyApiKey ? (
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

                          {profile.authKind === 'api_key' ? (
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
                              049/C033-2A：所有 Pi/OMP 卡（含快照/OAuth）收口到唯一全局运行配置弹窗，单卡 ⚙️ 不再展示 */}
                          {!isPiFamily ? (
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

                          <button
                            type="button"
                            disabled={isBusy}
                            onClick={() => setDeletingProfile(profile)}
                            title={t('删除')}
                            className="rounded-md p-1.5 text-slate-400 hover:bg-rose-500/10 hover:text-rose-500"
                          >
                            <Trash2 className="h-3.5 w-3.5" />
                          </button>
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
