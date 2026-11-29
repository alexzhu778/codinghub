import { useCallback, useEffect, useState } from 'react';
import {
  Activity,
  Archive,
  CheckCircle2,
  Gauge,
  Globe,
  KeyRound,
  Loader2,
  RefreshCw,
  Rocket,
  Settings,
  Sparkles,
  TerminalSquare,
  XCircle,
} from 'lucide-react';
import { api, ApiError } from '../api/client';
import { useT } from '../i18n';
import { AGENT_ORDER, AGENTS } from '../constants/agents';
import type {
  AgentKind,
  CliStatus,
  GlobalRuntimeSettingsResponse,
  OverviewResponse,
  ProfileSummary,
} from '../types/api';
import { AgentBadge } from '../components/AgentBadge';
import { AgentBrandIcon } from '../components/AgentIcons';
import { OAuthLoginModal } from '../components/modals/OAuthLoginModal';
import { RuntimeSettingsModal } from '../components/modals/RuntimeSettingsModal';
import { PiGlobalRuntimeCard } from '../components/PiGlobalRuntimeCard';
import { PlanTierBadge, QuotaBars } from '../components/QuotaBars';
import { useToast } from '../components/Toast';
import { ApiVendorBanner } from '../components/VendorBrandBadge';
import { partitionAndGroupProfiles } from '../utils/profileOrdering';
import type { ProfileAgentGroup } from '../utils/profileOrdering';

interface OverviewPageProps {
  onNavigateProfiles: (agent: AgentKind) => void;
  onLaunchInstance: (agent: AgentKind, profileId?: string) => void;
  onHealthSync: (herdrConnected: boolean, version: string) => void;
}

/**
 * 统一配额能力判定：平台原生支持远程配额查询，或档案本身为第三方 API Key。
 * 后端 quota 已按 base_url 路由查询智谱/DeepSeek/Moonshot 额度，
 * 因此 pi/opencode/kimi 等平台下的 API Key 档案同样解锁配额 UI。
 */
export function canQueryProfileQuota(profile: ProfileSummary): boolean {
  return Boolean(
    AGENTS[profile.agent]?.supportsQuota || profile.authKind === 'api_key',
  );
}

/** S5 ⚙️ 入口平台白名单：与后端 profiles.rs runtime_capabilities 匹配臂一致
 *（claude/codex/pi/omp/opencode/grok；S3（035）增补 antigravity 文件级运行配置；043 增补 kimi；其余平台后端拒绝运行配置调优）。 */
const RUNTIME_SETTINGS_AGENTS: ReadonlySet<AgentKind> = new Set([
  'antigravity',
  'claude',
  'codex',
  'pi',
  'omp',
  'opencode',
  'grok',
  'kimi',
]);

// S2（037）秒开轻缓存：模块级记忆最近一次总览/档案快照；切回本页用缓存作初值，
// 有缓存时 loading 初值 false → 0ms 瞬出无转圈，两路请求在后台静默刷新。
let cachedOverview: OverviewResponse | null = null;
let cachedProfiles: ProfileSummary[] | null = null;

export function OverviewPage({
  onNavigateProfiles,
  onLaunchInstance,
  onHealthSync,
}: OverviewPageProps) {
  const t = useT();
  const toast = useToast();
  const [overview, setOverview] = useState<OverviewResponse | null>(
    cachedOverview,
  );
  const [profiles, setProfiles] = useState<ProfileSummary[]>(
    cachedProfiles ?? [],
  );
  // S2（037）：有缓存时 loading 初值 false（切页 0ms 瞬出无转圈）；冷启动仍走整页 loading
  const [loading, setLoading] = useState(
    cachedProfiles === null || cachedOverview === null,
  );
  const [refreshingAllQuotas, setRefreshingAllQuotas] = useState(false);
  const [busyProfileId, setBusyProfileId] = useState<string | null>(null);
  const [quotaFilter, setQuotaFilter] = useState<AgentKind | 'all'>('all');
  const [oauthModalAgent, setOAuthModalAgent] = useState<AgentKind | null>(null);
  const [runtimeSettingsProfileId, setRuntimeSettingsProfileId] = useState<
    string | null
  >(null);
  /** 049：当前打开全局运行配置弹窗的 agent（null = 关闭）；Pi/OMP 分组标题右侧唯一全局入口 */
  const [globalRuntimeAgent, setGlobalRuntimeAgent] = useState<'pi' | 'omp' | null>(
    null,
  );
  /** I-074（052）：Pi/OMP 全局运行配置摘要（常驻卡展示；静默加载，失败置 null 绝不弹 toast） */
  const [piFamilyRuntimeData, setPiFamilyRuntimeData] = useState<{
    pi: GlobalRuntimeSettingsResponse | null;
    omp: GlobalRuntimeSettingsResponse | null;
  }>({ pi: null, omp: null });
  const [piFamilyRuntimeLoading, setPiFamilyRuntimeLoading] = useState<{
    pi: boolean;
    omp: boolean;
  }>({ pi: false, omp: false });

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

  // S2（037）秒开解耦：两路独立并发，不 Promise.all 互等——
  // 路 A：档案列表先到先上屏（全部账号与配额卡片 ~2ms 可见），完成即解除整页 loading；
  // 路 B：系统总览独立到货（refresh=true 穿透后端 30s 缓存），统计区/CLI 矩阵未到时
  // 渲染层已有「—」轻占位，不挡整页。
  const loadOverview = useCallback((forceRefresh = false) => {
    if (forceRefresh) {
      // 手动刷新：点亮顶栏旋转图标（路 A 到货后统一收尾 setLoading(false)）
      setLoading(true);
    }
    // 路 A：档案列表（完成即上屏 + 更新缓存 + 解除整页 loading）
    api
      .listProfiles()
      .then((profileList) => {
        // 049（T177/D-016）：ZCode 收口——前端全站隐藏 zcode 档案（存量数据后端仍返回）
        const visibleProfiles = profileList.filter((p) => p.agent !== 'zcode');
        cachedProfiles = visibleProfiles;
        setProfiles(visibleProfiles);
        setLoading(false);
      })
      .catch((err) => {
        const msg =
          err instanceof ApiError ? err.message : t('无法获取鉴权档案列表');
        toast.error(t('加载档案失败'), msg);
        setLoading(false); // 路 A 失败也收尾，防手动刷新后旋转图标卡死（loading 仅由路 A 触碰）
      });
    // 路 B：系统总览（独立完成即上屏 + 更新缓存 + 同步 herdr 健康态）
    api
      .getOverview({ refresh: forceRefresh })
      .then((data) => {
        cachedOverview = data;
        setOverview(data);
        onHealthSync(data.herdr.connected, data.version);
      })
      .catch((err) => {
        const msg =
          err instanceof ApiError ? err.message : t('无法获取系统总览数据');
        toast.error(t('加载总览失败'), msg);
      });
    // I-074（052）：总览加载（含手动刷新、OAuth/运行配置/全局弹窗保存后回调、
    // 接入/移出等既有刷新时机）顺带静默刷新 Pi/OMP 全局运行配置摘要
    void refreshPiFamilyRuntime();
  }, [onHealthSync, refreshPiFamilyRuntime, toast]);

  useEffect(() => {
    loadOverview();
  }, [loadOverview]);

  const mergeUpdatedProfiles = (updatedList: ProfileSummary[]) => {
    const byId = new Map(updatedList.map((p) => [p.id, p]));
    setProfiles((prev) => prev.map((p) => byId.get(p.id) ?? p));
  };

  const handleRefreshAllQuotas = async () => {
    const targetProfiles = profiles.filter(
      (p) =>
        (quotaFilter === 'all' || p.agent === quotaFilter) &&
        canQueryProfileQuota(p),
    );
    if (targetProfiles.length === 0) {
      toast.info(t('暂无支持配额查询的账号档案'));
      return;
    }

    setRefreshingAllQuotas(true);
    try {
      const updated = await api.refreshAllQuotas(
        quotaFilter === 'all' ? undefined : { agent: quotaFilter },
      );
      mergeUpdatedProfiles(updated);
      toast.success(
        t('配额刷新完成'),
        t('已按需更新 {count} 个账户的配额快照', { count: updated.length }),
      );
    } catch (err) {
      const msg = err instanceof ApiError ? err.message : t('批量刷新配额失败');
      toast.error(t('刷新配额失败'), msg);
    } finally {
      setRefreshingAllQuotas(false);
    }
  };

  const handleRefreshSingleQuota = async (profile: ProfileSummary) => {
    setBusyProfileId(profile.id);
    try {
      const updated = await api.refreshProfileQuota(profile.id);
      setProfiles((prev) =>
        prev.map((p) => (p.id === updated.id ? updated : p)),
      );
      if (updated.quota?.error && !updated.quota?.windows.length) {
        toast.warning(t('配额查询提示 · {name}', { name: profile.name }), updated.quota.error);
      } else {
        toast.success(t('已刷新配额 · {name}', { name: profile.name }));
      }
    } catch (err) {
      const msg = err instanceof ApiError ? err.message : t('查询配额失败');
      toast.error(t('刷新配额失败'), msg);
    } finally {
      setBusyProfileId(null);
    }
  };

  const handleActivateProfile = async (profile: ProfileSummary) => {
    setBusyProfileId(profile.id);
    try {
      const res = await api.activateProfile(profile.id);
      toast.success(
        t('已启用 {name}（设为系统默认）', { name: res.profile.name }),
        res.backupId ? t('已自动备份原配置 ({id})', { id: res.backupId }) : undefined,
      );
      await loadOverview();
    } catch (err) {
      const msg = err instanceof ApiError ? err.message : t('切换默认鉴权失败');
      toast.error(t('切换失败'), msg);
    } finally {
      setBusyProfileId(null);
    }
  };

  /** 048：Pi 家族多厂商共存——接入/移出（沿用静默刷新，防回顶）；049 起后端按卡 agent 分派 Pi/OMP，文案按 agent 取 */
  const handleTogglePiLive = async (profile: ProfileSummary) => {
    const attaching = profile.piLiveEnabled !== true;
    const familyLabel = AGENTS[profile.agent].shortLabel;
    setBusyProfileId(profile.id);
    try {
      if (attaching) {
        const res = await api.attachPiProfile(profile.id);
        toast.success(
          t('已接入 {family} · {name}', { family: familyLabel, name: res.profile.name }),
          res.backupId ? t('已自动备份原配置 ({id})', { id: res.backupId }) : undefined,
        );
      } else {
        const res = await api.detachPiProfile(profile.id);
        toast.success(
          t('已移出 {family} · {name}', { family: familyLabel, name: res.profile.name }),
          res.backupId ? t('已自动备份原配置 ({id})', { id: res.backupId }) : undefined,
        );
      }
      await loadOverview();
    } catch (err) {
      const msg =
        err instanceof ApiError
          ? err.message
          : attaching
            ? t('接入 {family} 失败', { family: familyLabel })
            : t('移出 {family} 失败', { family: familyLabel });
      toast.error(
        attaching
          ? t('接入 {family} 失败', { family: familyLabel })
          : t('移出 {family} 失败', { family: familyLabel }),
        msg,
      );
    } finally {
      setBusyProfileId(null);
    }
  };

  const findCli = (agent: AgentKind): CliStatus | undefined => {
    if (!overview) return undefined;
    const meta = AGENTS[agent];
    return overview.clis.find(
      (c) =>
        c.name.toLowerCase() === agent ||
        c.binary.toLowerCase() === meta.binary.toLowerCase(),
    );
  };

  const oauthProfiles = profiles.filter((p) => p.authKind === 'oauth');

  const countByAgent = (kind: AgentKind) =>
    profiles.filter((p) => p.agent === kind).length;

  const quotaAgentTabs = AGENT_ORDER.filter(
    (kind) => countByAgent(kind) > 0 || quotaFilter === kind,
  );

  const hasQuotaCapableProfiles = profiles.some(
    (p) =>
      (quotaFilter === 'all' || p.agent === quotaFilter) &&
      canQueryProfileQuota(p),
  );

  // S2（037）：上下分区改用共用 profileOrdering.partitionAndGroupProfiles（quotaFilter 先过滤、
  // AGENT_ORDER 平台序、组内分别应用官方鉴权/API 稳定排序链，与账号库完全同源、空组不输出）
  const { authGroups, apiGroups } = partitionAndGroupProfiles(
    profiles,
    quotaFilter,
  );
  // I-074（052）：Pi/OMP 分组在匹配筛选（'all'/pi/omp）时永远存在——0 张 API 卡也不坍缩
  // 为空态，供常驻「全局运行配置」卡固定网格第一张；合成空组不影响 authGroups/行源
  const piFamilyApiGroups: ProfileAgentGroup[] = [...apiGroups];
  if (quotaFilter === 'all' || quotaFilter === 'pi' || quotaFilter === 'omp') {
    for (const kind of ['pi', 'omp'] as const) {
      if (quotaFilter !== 'all' && quotaFilter !== kind) continue;
      if (!piFamilyApiGroups.some((group) => group.agent === kind)) {
        piFamilyApiGroups.push({ agent: kind, items: [] });
      }
    }
    piFamilyApiGroups.sort(
      (a, b) => AGENT_ORDER.indexOf(a.agent) - AGENT_ORDER.indexOf(b.agent),
    );
  }
  const authVisibleGroups = authGroups.map((group) => group.agent);
  const apiVisibleGroups = piFamilyApiGroups.map((group) => group.agent);

  const runtimeSettingsProfile =
    profiles.find((p) => p.id === runtimeSettingsProfileId) ?? null;

  const activeMatrixPlatforms = AGENT_ORDER.filter((kind) => {
    const cli = findCli(kind);
    const activeDefault = overview?.activeDefaults?.[kind] ?? null;
    const profileCount = overview?.counts.profilesByAgent?.[kind] ?? 0;
    return Boolean(
      cli?.installed || profileCount > 0 || activeDefault?.detectedLive,
    );
  });

  const standbyMatrixPlatforms = AGENT_ORDER.filter(
    (kind) => !activeMatrixPlatforms.includes(kind),
  );

  const renderAgentGroup = (
    kind: AgentKind,
    groupProfiles: ProfileSummary[],
    showOAuthAction: boolean,
    variant: 'auth' | 'api',
  ) => {
    const meta = AGENTS[kind];
    // S2（037）：组内顺序已由 profileOrdering.partitionAndGroupProfiles 按 AGENT_ORDER
    // + 各自比较器（官方鉴权/API 稳定排序链）排定，此处不再本地重排
    const orderedProfiles = groupProfiles;

    return (
      <div key={kind} className="space-y-3">
        <div className="flex items-center justify-between gap-2">
          <div className="flex items-center gap-2">
            <span className="flex h-7 w-7 items-center justify-center rounded-lg border border-sky-200/70 bg-sky-50/75 dark:border-slate-800 dark:bg-slate-950">
              <AgentBrandIcon agent={kind} size={20} />
            </span>
            <AgentBadge agent={kind} />
            <span className="font-mono text-xs text-slate-500 dark:text-slate-400">
              {t('{count} 个档案', { count: groupProfiles.length })}
            </span>
          </div>
          <div className="flex items-center gap-2">
            {/* 052/I-074：原分组标题右侧「⚙️ 全局运行配置」文字钮已由 Pi/OMP API 分组
               网格第一张常驻卡取代（卡片标题保留 ⚙️ 字面锚点，免双入口冗余） */}
            {showOAuthAction &&
            (meta.supportsWebOAuth || meta.supportsOAuthImport) ? (
              <button
                type="button"
                onClick={() => setOAuthModalAgent(kind)}
                className="inline-flex items-center gap-1 rounded-md px-2 py-1 text-[11px] font-medium text-violet-600 transition-colors hover:bg-violet-500/10 dark:text-violet-300"
              >
                <Globe className="h-3 w-3" />
                {meta.supportsWebOAuth ? t('OAuth 登录') : t('导入 OAuth')}
              </button>
            ) : null}
            <button
              type="button"
              onClick={() => onNavigateProfiles(kind)}
              className="inline-flex items-center gap-1 rounded-md px-2 py-1 text-[11px] font-medium text-slate-600 transition-colors hover:bg-sky-100/70 dark:text-slate-300 dark:hover:bg-slate-800"
            >
              {t('管理档案')}
            </button>
          </div>
        </div>

        <div
          className={
            variant === 'api'
              ? 'grid grid-cols-1 gap-2.5 sm:grid-cols-2 lg:grid-cols-3 xl:grid-cols-4'
              : 'grid grid-cols-1 gap-3 md:grid-cols-2 xl:grid-cols-3'
          }
        >
          {/* I-074（052）：Pi/OMP API 分组网格第一张固定渲染常驻「全局运行配置」卡
            （0 张 API 卡也展示，所有第三方 API 卡片依次排在其后） */}
          {variant === 'api' && (kind === 'pi' || kind === 'omp') ? (
            <PiGlobalRuntimeCard
              agent={kind}
              title={`⚙️ ${AGENTS[kind].shortLabel} 全局运行配置`}
              data={piFamilyRuntimeData[kind]}
              loading={piFamilyRuntimeLoading[kind]}
              compact
              onOpenEdit={() => setGlobalRuntimeAgent(kind)}
            />
          ) : null}
          {orderedProfiles.map((profile) => {
            const isBusy = busyProfileId === profile.id;
            // I-041：复用同一安装判定（overview.clis 按 name/binary 匹配），未安装禁激活/多开
            const agentInstalled = findCli(profile.agent)?.installed ?? true;
            const notInstalledHint = t('本机未安装 {binary}，仅保留预设，安装后即可启用', {
              binary: AGENTS[profile.agent].binary,
            });
            // 049/C033-2A：所有 Pi/OMP 卡（含快照/OAuth）隐藏单卡运行配置 ⚙️；
            // isPiFamilyApiKey 继续限定 使用中徽标/启用按钮 的隐藏（仅 api_key）
            const isPiFamily = profile.agent === 'pi' || profile.agent === 'omp';
            const isPiFamilyApiKey = isPiFamily && profile.authKind === 'api_key';
            // 049：Pi 家族接入/移出标题中的 agent 目录（OMP = ~/.omp/agent，Pi = ~/.pi/agent）
            const piFamilyDirLabel =
              profile.agent === 'omp'
                ? '~/.omp/agent/auth.json'
                : '~/.pi/agent/auth.json';
            const authLabel =
              profile.authKind === 'oauth'
                ? 'OAuth'
                : profile.authKind === 'live_snapshot'
                  ? t('实机快照')
                  : 'API Key';
            const authPillClass =
              profile.authKind === 'oauth'
                ? 'border-violet-500/30 bg-violet-500/10 text-violet-700 dark:text-violet-300'
                : profile.authKind === 'live_snapshot'
                  ? 'border-sky-500/30 bg-sky-500/10 text-sky-700 dark:text-sky-300'
                  : 'border-amber-500/30 bg-amber-500/10 text-amber-700 dark:text-amber-300';

            const statusDotClass =
              profile.lastCheckStatus === 'valid' ||
              profile.lastCheckStatus === 'ok'
                ? 'bg-emerald-500'
                : profile.lastCheckStatus === 'warning'
                  ? 'bg-amber-500'
                  : profile.lastCheckStatus === 'error'
                    ? 'bg-rose-500'
                    : 'bg-slate-400';

            const emailOrHint =
              profile.quota?.accountEmail || profile.credentialHint;

            return (
              <div
                key={profile.id}
                className={`flex flex-col justify-between rounded-xl border transition-all ${
                  variant === 'api' ? 'p-3' : 'p-3.5'
                } ${
                  profile.isActiveDefault
                    ? 'border-emerald-500/40 bg-emerald-50/50 ring-1 ring-emerald-500/15 dark:border-emerald-500/35 dark:bg-slate-950/80'
                    : 'border-sky-200/60 bg-sky-50/55 hover:border-sky-300/80 dark:border-slate-800 dark:bg-slate-950/60 dark:hover:border-slate-700'
                }`}
              >
                <div className="space-y-3">
                  {/* I-073（052）：第三方 API 卡片标题行上方厂商标识条（OAuth/快照卡不渲染） */}
                  {profile.authKind === 'api_key' && (
                    <ApiVendorBanner profile={profile} compact />
                  )}
                  {/* Top Account Row */}
                  <div className="flex flex-wrap items-start justify-between gap-2">
                    <div className="min-w-0 flex-1">
                      <div className="flex flex-wrap items-center gap-1.5">
                        <h3 className="truncate text-sm font-semibold text-slate-900 dark:text-slate-100">
                          {profile.name}
                        </h3>
                        {/* 049：Pi/OMP API 卡隐藏「使用中」徽标（生效态以已接入绿标呈现） */}
                        {profile.isActiveDefault && !isPiFamilyApiKey ? (
                          <span className="inline-flex items-center gap-1 rounded-md border border-emerald-500/35 bg-emerald-500/15 px-1.5 py-0.5 text-[10px] font-semibold text-emerald-700 dark:text-emerald-300">
                            <Sparkles className="h-2.5 w-2.5" />
                            {t('使用中')}
                          </span>
                        ) : null}
                        {/* 048/049：Pi 家族多厂商共存态——Pi/OMP API Key 卡显示已接入徽标（文案按 agent 取） */}
                        {isPiFamilyApiKey && profile.piLiveEnabled === true ? (
                          <span className="inline-flex items-center rounded-md border border-emerald-500/35 bg-emerald-500/15 px-1.5 py-0.5 text-[10px] font-medium text-emerald-700 dark:text-emerald-300">
                            {t('已接入 {family}', { family: AGENTS[profile.agent].shortLabel })}
                          </span>
                        ) : null}
                        <PlanTierBadge
                          tier={profile.quota?.planTier}
                          redundantLabels={[
                            profile.agent,
                            AGENTS[profile.agent].label,
                            AGENTS[profile.agent].shortLabel,
                          ]}
                        />
                        <span
                          className={`rounded-md border px-1.5 py-0.5 text-[10px] font-medium ${authPillClass}`}
                        >
                          {authLabel}
                        </span>
                        {!agentInstalled ? (
                          <span className="inline-flex items-center rounded-md border border-slate-300/70 bg-slate-100 px-1.5 py-0.5 text-[10px] font-medium text-slate-500 dark:border-slate-700 dark:bg-slate-800/70 dark:text-slate-400">
                            {t('未安装')}
                          </span>
                        ) : null}
                      </div>
                      <p className="mt-1 truncate font-mono text-[11px] text-slate-600 dark:text-slate-400">
                        {emailOrHint || '—'}
                      </p>
                    </div>
                  </div>

                  {/* Quota Bars */}
                  <QuotaBars
                    quota={profile.quota}
                    agentSupportsQuota={canQueryProfileQuota(profile)}
                  />

                  {/* Token / Check Status */}
                  <div className="flex items-center gap-2 text-[11px] text-slate-600 dark:text-slate-400">
                    <span
                      className={`h-2 w-2 shrink-0 rounded-full ${statusDotClass}`}
                    />
                    <span className="truncate">
                      {profile.lastCheckMessage
                        ? profile.lastCheckMessage
                        : profile.authKind === 'api_key'
                          ? profile.model
                            ? t('默认模型: {model}', { model: profile.model })
                            : t('API Key 模式就绪')
                          : t('凭证已加密托管（可按需检测）')}
                    </span>
                  </div>
                </div>

                {/* S2（039）Quick Action Buttons：底栏收紧（gap-1.5 + 紧凑刷新按钮），右侧组顺序 [⚙️][多开][使用中/启用]，样式与 ProfilesPage 逐字对齐 */}
                <div className="mt-3.5 flex flex-wrap items-center justify-between gap-1.5 border-t border-sky-200/60 pt-3 dark:border-slate-800">
                  {canQueryProfileQuota(profile) ? (
                    <button
                      type="button"
                      disabled={isBusy}
                      onClick={() => handleRefreshSingleQuota(profile)}
                      className="inline-flex items-center gap-1.5 rounded-lg border border-sky-200/80 bg-white/85 px-2 py-1 text-[11px] whitespace-nowrap font-medium text-slate-700 transition-colors hover:bg-white disabled:opacity-50 dark:border-slate-700 dark:bg-slate-900 dark:text-slate-200 dark:hover:bg-slate-800"
                    >
                      {isBusy ? (
                        <Loader2 className="h-3 w-3 animate-spin" />
                      ) : (
                        <Gauge className="h-3 w-3 text-indigo-500" />
                      )}
                      {t('刷新配额')}
                    </button>
                  ) : (
                    <span className="text-[11px] text-slate-400 dark:text-slate-500">
                      {t('无配额接口')}
                    </span>
                  )}

                  <div className="flex flex-wrap items-center gap-1">
                    {/* 049/C033-2A：所有 Pi/OMP 卡（含快照/OAuth）收口到唯一全局运行配置弹窗，单卡 ⚙️ 不再展示 */}
                    {!isPiFamily && RUNTIME_SETTINGS_AGENTS.has(profile.agent) ? (
                      <button
                        type="button"
                        onClick={() => setRuntimeSettingsProfileId(profile.id)}
                        title={t('运行配置')}
                        aria-label={t('运行配置 · {name}', { name: profile.name })}
                        className="inline-flex items-center justify-center rounded-lg border border-slate-200/80 bg-white/85 px-2 py-1 text-slate-600 transition-colors hover:bg-slate-100/80 disabled:opacity-50 dark:border-slate-700 dark:bg-slate-900 dark:text-slate-300 dark:hover:bg-slate-800"
                      >
                        <Settings className="h-3 w-3" />
                      </button>
                    ) : null}

                    <button
                      type="button"
                      disabled={isBusy || !agentInstalled}
                      onClick={() =>
                        onLaunchInstance(profile.agent, profile.id)
                      }
                      title={agentInstalled ? undefined : notInstalledHint}
                      className="inline-flex items-center gap-1 rounded-lg border border-indigo-500/30 bg-indigo-500/10 px-2 py-1 text-[11px] whitespace-nowrap font-medium text-indigo-600 transition-colors hover:bg-indigo-500/20 disabled:opacity-50 dark:text-indigo-300"
                    >
                      <Rocket className="h-3 w-3" />
                      {t('多开')}
                    </button>

                    {/* 048/049：Pi 家族多厂商共存——Pi/OMP API Key 卡在「使用中/启用」旁提供接入/移出紧凑按钮 */}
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
                          {t('移出 {family}', { family: AGENTS[profile.agent].shortLabel })}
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
                          {t('接入 {family}', { family: AGENTS[profile.agent].shortLabel })}
                        </button>
                      )
                    ) : null}

                    {/* 049：Pi/OMP API 卡隐藏「启用(设为默认)」按钮（生效 = 接入，运行配置收口到全局弹窗） */}
                    {!isPiFamilyApiKey ? (
                      <button
                        type="button"
                        disabled={isBusy || profile.isActiveDefault || !agentInstalled}
                        onClick={() => handleActivateProfile(profile)}
                        title={agentInstalled ? undefined : notInstalledHint}
                        className={`inline-flex items-center gap-1 rounded-lg px-2.5 py-1 text-[11px] whitespace-nowrap font-medium transition-colors ${
                          profile.isActiveDefault
                            ? 'cursor-default border border-emerald-500/30 bg-emerald-500/10 text-emerald-700 dark:text-emerald-300'
                            : 'bg-emerald-600 text-white hover:bg-emerald-500 disabled:opacity-50'
                        }`}
                      >
                        {profile.isActiveDefault
                          ? t('使用中')
                          : t('启用(设为默认)')}
                      </button>
                    ) : null}
                  </div>
                </div>
              </div>
            );
          })}
        </div>
      </div>
    );
  };

  const renderQuotaPartition = (config: {
    title: string;
    subtitle: string;
    icon: typeof Globe;
    iconClass: string;
    groups: ProfileAgentGroup[];
    emptyHint: string;
    showOAuthAction: boolean;
    variant: 'auth' | 'api';
  }) => {
    const PartitionIcon = config.icon;

    return (
      <div className="rounded-2xl border border-sky-200/70 bg-white/70 p-4 shadow-sm shadow-sky-900/[0.04] backdrop-blur-md dark:border-slate-800 dark:bg-slate-900/70">
        <div className="flex flex-wrap items-center justify-between gap-2 border-b border-sky-200/60 pb-3 dark:border-slate-800/80">
          <div className="flex items-center gap-2">
            <span
              className={`flex h-7 w-7 items-center justify-center rounded-lg border ${config.iconClass}`}
            >
              <PartitionIcon className="h-4 w-4" />
            </span>
            <h3 className="text-sm font-semibold text-slate-800 dark:text-slate-200">
              {config.title}
            </h3>
            <span className="rounded-full border border-sky-200/70 bg-sky-50/70 px-2 py-0.5 font-mono text-[11px] text-slate-600 dark:border-slate-800 dark:bg-slate-950 dark:text-slate-400">
              {t('{count} 个账户', {
                count: config.groups.reduce(
                  (total, group) => total + group.items.length,
                  0,
                ),
              })}
            </span>
          </div>
          <span className="text-[11px] text-slate-500 dark:text-slate-400">
            {config.subtitle}
          </span>
        </div>

        {config.groups.length === 0 ? (
          <div className="mt-3 rounded-xl border border-dashed border-sky-200/80 bg-sky-50/55 px-4 py-3 text-xs text-slate-600 dark:border-slate-800 dark:bg-slate-950/40 dark:text-slate-400">
            {config.emptyHint}
          </div>
        ) : (
          <div className="mt-4 space-y-5">
            {config.groups.map((group) =>
              renderAgentGroup(
                group.agent,
                group.items,
                config.showOAuthAction,
                config.variant,
              ),
            )}
          </div>
        )}
      </div>
    );
  };

  return (
    <div className="space-y-6">
      {/* Header */}
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h1 className="text-xl font-semibold tracking-tight text-slate-900 dark:text-slate-100">
            {t('总览看板')}
          </h1>
          <p className="mt-1 text-sm text-slate-500 dark:text-slate-400">
            {t('多平台 CLI 鉴权账户、实时配额窗口与 herdr-core 隔离实例控制面')}
          </p>
        </div>

        <button
          type="button"
          onClick={() => loadOverview(true)}
          disabled={loading}
          className="inline-flex items-center gap-2 rounded-lg border border-sky-200/80 bg-white/80 px-3.5 py-2 text-sm font-medium text-slate-700 shadow-sm shadow-sky-900/[0.04] backdrop-blur-sm transition-colors hover:bg-white disabled:opacity-50 dark:border-slate-800 dark:bg-slate-900 dark:text-slate-200 dark:shadow-none dark:hover:bg-slate-800"
        >
          <RefreshCw className={`h-4 w-4 ${loading ? 'animate-spin' : ''}`} />
          {t('刷新状态')}
        </button>
      </div>

      {/* 4 Summary Stat Cards */}
      <div className="grid grid-cols-1 gap-4 sm:grid-cols-2 xl:grid-cols-4">
        <div className="rounded-2xl border border-sky-200/70 bg-white/85 p-4 shadow-sm shadow-sky-900/[0.04] backdrop-blur-md dark:border-slate-800 dark:bg-slate-900/80">
          <div className="flex items-center justify-between">
            <span className="text-xs font-medium text-slate-600 dark:text-slate-400">
              {t('总鉴权档案数')}
            </span>
            <KeyRound className="h-4 w-4 text-indigo-500" />
          </div>
          <div className="mt-2.5 font-mono text-2xl font-semibold text-slate-900 dark:text-slate-100">
            {overview ? overview.counts.profilesTotal : '—'}
          </div>
          <p className="mt-1 text-xs text-slate-500 dark:text-slate-400">
            {oauthProfiles.length > 0
              ? t('含 {count} 个 OAuth 账号 · AES-256-GCM 托管', { count: oauthProfiles.length })
              : t('支持网页 OAuth 登录 · AES-256-GCM 托管')}
          </p>
        </div>

        <div className="rounded-2xl border border-sky-200/70 bg-white/85 p-4 shadow-sm shadow-sky-900/[0.04] backdrop-blur-md dark:border-slate-800 dark:bg-slate-900/80">
          <div className="flex items-center justify-between">
            <span className="text-xs font-medium text-slate-600 dark:text-slate-400">
              {t('运行中实例数')}
            </span>
            <TerminalSquare className="h-4 w-4 text-sky-500" />
          </div>
          <div className="mt-2.5 font-mono text-2xl font-semibold text-slate-900 dark:text-slate-100">
            {overview ? overview.counts.runningInstances : '—'}
          </div>
          <p className="mt-1 text-xs text-slate-500 dark:text-slate-400">{t('独立环境目录隔离运行')}</p>
        </div>

        <div className="rounded-2xl border border-sky-200/70 bg-white/85 p-4 shadow-sm shadow-sky-900/[0.04] backdrop-blur-md dark:border-slate-800 dark:bg-slate-900/80">
          <div className="flex items-center justify-between">
            <span className="text-xs font-medium text-slate-600 dark:text-slate-400">
              {t('自动备份数')}
            </span>
            <Archive className="h-4 w-4 text-emerald-500" />
          </div>
          <div className="mt-2.5 font-mono text-2xl font-semibold text-slate-900 dark:text-slate-100">
            {overview ? overview.counts.backupsTotal : '—'}
          </div>
          <p className="mt-1 text-xs text-slate-500 dark:text-slate-400">{t('切换默认配置前自动留存')}</p>
        </div>

        <div className="rounded-2xl border border-sky-200/70 bg-white/85 p-4 shadow-sm shadow-sky-900/[0.04] backdrop-blur-md dark:border-slate-800 dark:bg-slate-900/80">
          <div className="flex items-center justify-between">
            <span className="text-xs font-medium text-slate-600 dark:text-slate-400">
              {t('herdr-core 引擎')}
            </span>
            <Activity
              className={`h-4 w-4 ${
                overview?.herdr.connected ? 'text-emerald-500' : 'text-rose-500'
              }`}
            />
          </div>
          <div className="mt-2.5 flex items-center gap-2">
            <span
              className={`h-2.5 w-2.5 rounded-full ${
                overview?.herdr.connected
                  ? 'bg-emerald-500 shadow-[0_0_8px_rgba(16,185,129,0.7)]'
                  : overview
                    ? 'bg-rose-500'
                    : 'bg-slate-400'
              }`}
            />
            <span className="text-lg font-semibold text-slate-900 dark:text-slate-100">
              {overview
                ? overview.herdr.connected
                  ? t('已就绪')
                  : t('未连接')
                : t('检测中')}
            </span>
          </div>
          <p className="mt-1 truncate font-mono text-[11px] text-slate-500 dark:text-slate-400">
            {overview?.herdr.socketPath || t('等待探测 Socket')}
          </p>
        </div>
      </div>

      {/* Centerpiece: Accounts & Remaining Quotas Overview */}
      <section className="rounded-2xl border border-sky-200/70 bg-white/85 p-5 shadow-sm shadow-sky-900/[0.04] backdrop-blur-md dark:border-slate-800 dark:bg-slate-900/80">
        <div className="flex flex-wrap items-center justify-between gap-3">
          <div>
            <div className="flex flex-wrap items-center gap-2.5">
              <h2 className="text-base font-semibold text-slate-900 dark:text-slate-100">
                {t('各平台账户与剩余配额总览')}
              </h2>
              <span className="rounded-full border border-sky-200/70 bg-sky-50/65 px-2.5 py-0.5 font-mono text-[11px] font-medium text-slate-700 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-300">
                {t('共 {count} 个账户', { count: profiles.length })}
              </span>
              <span className="rounded-full border border-emerald-500/25 bg-emerald-500/10 px-2.5 py-0.5 text-[11px] font-medium text-emerald-700 dark:text-emerald-300">
                {t('按需刷新 · 零后台轮询')}
              </span>
            </div>
            <p className="mt-1 text-xs text-slate-600 dark:text-slate-400">
              {t('直观查看各平台账户订阅等级、剩余额度窗口与重置倒计时，一键切换默认或启动独立多开实例')}
            </p>
          </div>

          <button
            type="button"
            onClick={handleRefreshAllQuotas}
            disabled={
              refreshingAllQuotas || loading || !hasQuotaCapableProfiles
            }
            title={
              !hasQuotaCapableProfiles
                ? t('当前筛选范围内暂无支持配额查询的账号')
                : t('手动按需刷新配额')
            }
            className="inline-flex items-center gap-2 rounded-lg bg-indigo-600 px-3.5 py-2 text-xs font-medium text-white shadow-sm transition-colors hover:bg-indigo-500 disabled:opacity-50"
          >
            <RefreshCw
              className={`h-3.5 w-3.5 ${
                refreshingAllQuotas ? 'animate-spin' : ''
              }`}
            />
            {refreshingAllQuotas ? t('正在刷新配额...') : t('手动刷新全部配额')}
          </button>
        </div>

        {/* Agent Filter Pills (Row 2+, auto-wraps cleanly across multiple rows for 12-14+ platforms) */}
        <div className="mt-4 flex flex-wrap items-center gap-2 border-y border-sky-200/60 py-3.5 dark:border-slate-800/80">
          <button
            type="button"
            onClick={() => setQuotaFilter('all')}
            className={`inline-flex items-center gap-1.5 rounded-lg px-3 py-1.5 text-xs font-medium transition-colors ${
              quotaFilter === 'all'
                ? 'bg-white text-blue-700 shadow-sm shadow-sky-900/5 ring-1 ring-sky-300/80 dark:bg-indigo-600 dark:text-white dark:shadow-none dark:ring-0'
                : 'bg-sky-50/70 text-slate-700 ring-1 ring-sky-200/60 hover:bg-white/90 dark:bg-slate-800/80 dark:text-slate-300 dark:ring-0 dark:hover:bg-slate-800'
            }`}
          >
            {t('全部')}
            <span
              className={`rounded-full px-1.5 py-0.2 font-mono text-[10px] ${
                quotaFilter === 'all'
                  ? 'bg-sky-100 text-blue-700 dark:bg-white/20 dark:text-white'
                  : 'bg-sky-100/90 text-slate-700 dark:bg-slate-700 dark:text-slate-300'
              }`}
            >
              {profiles.length}
            </span>
          </button>

          {quotaAgentTabs.map((kind) => {
            const meta = AGENTS[kind];
            const count = countByAgent(kind);
            const active = quotaFilter === kind;
            return (
              <button
                key={kind}
                type="button"
                onClick={() => setQuotaFilter(kind)}
                className={`inline-flex items-center gap-1.5 rounded-lg px-3 py-1.5 text-xs font-medium transition-colors ${
                  active
                    ? 'bg-white text-blue-700 shadow-sm shadow-sky-900/5 ring-1 ring-sky-300/80 dark:bg-indigo-600 dark:text-white dark:shadow-none dark:ring-0'
                    : 'bg-sky-50/70 text-slate-700 ring-1 ring-sky-200/60 hover:bg-white/90 dark:bg-slate-800/80 dark:text-slate-300 dark:ring-0 dark:hover:bg-slate-800'
                }`}
              >
                <AgentBrandIcon agent={kind} size={15} />
                {meta.shortLabel === 'Agy' ? 'Antigravity' : meta.shortLabel}
                <span
                  className={`rounded-full px-1.5 py-0.2 font-mono text-[10px] ${
                    active
                      ? 'bg-sky-100 text-blue-700 dark:bg-white/20 dark:text-white'
                      : 'bg-sky-100/90 text-slate-700 dark:bg-slate-700 dark:text-slate-300'
                  }`}
                >
                  {count}
                </span>
              </button>
            );
          })}
        </div>

        {/* Grouped Accounts & Quota Cards */}
        {loading && profiles.length === 0 ? (
          <div className="flex items-center justify-center py-12 text-sm text-slate-500 dark:text-slate-400">
            <Loader2 className="mr-2 h-4 w-4 animate-spin" />
            {t('正在读取各平台账户档案与配额快照...')}
          </div>
        ) : authVisibleGroups.length === 0 && apiVisibleGroups.length === 0 ? (
          <div className="mt-5 flex flex-wrap items-center justify-between gap-4 rounded-xl border border-dashed border-sky-200/80 bg-sky-50/55 px-5 py-6 dark:border-slate-800 dark:bg-slate-950/40">
            <div>
              <div className="text-sm font-medium text-slate-800 dark:text-slate-200">
                {t('暂未配置任何平台鉴权账号')}
              </div>
              <p className="mt-1 text-xs text-slate-600 dark:text-slate-400">
                {t('可通过下方 12 平台矩阵快速发起 OAuth 登录、导入本机登录态或新建 API 预设。')}
              </p>
            </div>
            <div className="flex flex-wrap items-center gap-2">
              <button
                type="button"
                onClick={() => setOAuthModalAgent('antigravity')}
                className="inline-flex items-center gap-1.5 rounded-lg border border-violet-500/30 bg-violet-500/10 px-3 py-1.5 text-xs font-medium text-violet-700 hover:bg-violet-500/20 dark:text-violet-300"
              >
                <Globe className="h-3.5 w-3.5" />
                {t('OAuth 登录 / 导入')}
              </button>
              <button
                type="button"
                onClick={() => onNavigateProfiles('claude')}
                className="inline-flex items-center gap-1.5 rounded-lg bg-indigo-600 px-3 py-1.5 text-xs font-medium text-white hover:bg-indigo-500"
              >
                <KeyRound className="h-3.5 w-3.5" />
                {t('前往账号库')}
              </button>
            </div>
          </div>
        ) : (
          <div className="mt-5 space-y-5">
            {/* S5 上分区：官方鉴权登录（OAuth / 实机快照） */}
            {renderQuotaPartition({
              title: t('官方鉴权登录（OAuth / 实机快照）'),
              subtitle: t('官方 OAuth 账号与本机登录态快照，支持按需刷新订阅配额'),
              icon: Globe,
              iconClass:
                'border-violet-500/35 bg-violet-500/10 text-violet-600 dark:text-violet-300',
              groups: authGroups,
              emptyHint: t('当前筛选范围内暂无官方鉴权登录档案，可发起 OAuth 登录或导入本机登录态。'),
              showOAuthAction: true,
              variant: 'auth',
            })}
            {/* S5 下分区：第三方 API 供应商（API Key）；I-074（052）：Pi/OMP 分组
               永远存在（合成空组 + 常驻卡固定第一张） */}
            {renderQuotaPartition({
              title: t('第三方 API 供应商（API Key）'),
              subtitle: t('第三方 API Key 预设按 base_url 路由查询剩余额度'),
              icon: KeyRound,
              iconClass:
                'border-amber-500/35 bg-amber-500/10 text-amber-600 dark:text-amber-300',
              groups: piFamilyApiGroups,
              emptyHint: t('当前筛选范围内暂无第三方 API 供应商档案，可在账号库新建 API 预设。'),
              showOAuthAction: false,
              variant: 'api',
            })}
          </div>
        )}
      </section>

      {/* 13 Agent CLI & Runtime Matrix */}
      {loading && !overview ? (
        <div className="flex items-center justify-center rounded-2xl border border-sky-200/70 bg-white/85 py-12 text-sm text-slate-500 shadow-sm shadow-sky-900/[0.04] backdrop-blur-md dark:border-slate-800 dark:bg-slate-900/80 dark:text-slate-400">
          <Loader2 className="mr-2 h-4 w-4 animate-spin" />
          {t('正在读取 {count} 平台运行状态...', { count: AGENT_ORDER.length })}
        </div>
      ) : (
        <div className="space-y-5">
          {activeMatrixPlatforms.length > 0 ? (
            <div className="grid grid-cols-1 gap-4 lg:grid-cols-2">
              {activeMatrixPlatforms.map((kind) => {
                const meta = AGENTS[kind];
                const cli = findCli(kind);
                const activeDefault = overview?.activeDefaults?.[kind] ?? null;
                const profileCount = overview?.counts.profilesByAgent?.[kind] ?? 0;
                const agentOAuth = oauthProfiles.filter((p) => p.agent === kind);
                const activeIsOAuth = Boolean(
                  activeDefault?.profileId &&
                    agentOAuth.some((p) => p.id === activeDefault.profileId),
                );

                return (
                  <div
                    key={kind}
                    className="flex flex-col justify-between rounded-2xl border border-sky-200/70 bg-white/85 p-5 shadow-sm shadow-sky-900/[0.04] backdrop-blur-md transition-colors hover:border-sky-300/80 dark:border-slate-800 dark:bg-slate-900/80 dark:hover:border-slate-700"
                  >
                    <div>
                      {/* Card Top Row */}
                      <div className="flex items-start justify-between gap-3">
                        <div className="flex items-center gap-3">
                          <div className="flex h-10 w-10 shrink-0 items-center justify-center rounded-xl border border-sky-200/70 bg-sky-50/75 dark:border-slate-800 dark:bg-slate-950">
                            <AgentBrandIcon agent={kind} size={20} />
                          </div>
                          <div>
                            <div className="flex flex-wrap items-center gap-2">
                              <h2 className="text-base font-semibold text-slate-900 dark:text-slate-100">
                                {meta.label}
                              </h2>
                              <span
                                className={`rounded-md border px-1.5 py-0.5 font-mono text-[11px] font-medium ${meta.badgeClass}`}
                              >
                                {meta.binary}
                              </span>
                            </div>
                            <p className="mt-0.5 text-xs text-slate-600 dark:text-slate-400">
                              {t(meta.description)}
                            </p>
                          </div>
                        </div>

                        {/* Profile Count */}
                        <span className="shrink-0 rounded-full border border-sky-200/70 bg-sky-50/65 px-2.5 py-1 font-mono text-xs font-medium text-slate-700 dark:border-slate-800 dark:bg-slate-950 dark:text-slate-300">
                          {t('{count} 个档案', { count: profileCount })}
                        </span>
                      </div>

                      {/* CLI & Active Default Details */}
                      <div className="mt-4 space-y-2.5 rounded-xl border border-sky-200/60 bg-sky-50/55 p-3.5 dark:border-slate-800/80 dark:bg-slate-950/70">
                        <div className="flex items-center justify-between gap-2 text-xs">
                          <span className="text-slate-600 dark:text-slate-400">
                            {t('CLI 安装状态')}
                          </span>
                          {cli?.installed ? (
                            <span className="inline-flex items-center gap-1 font-medium text-emerald-600 dark:text-emerald-400">
                              <CheckCircle2 className="h-3.5 w-3.5" />
                              {t('已安装')}
                            </span>
                          ) : (
                            <span className="inline-flex items-center gap-1 font-medium text-rose-500">
                              <XCircle className="h-3.5 w-3.5" />
                              {t('未检测到 {binary}', { binary: meta.binary })}
                            </span>
                          )}
                        </div>

                        {cli?.path ? (
                          <div className="flex items-center justify-between gap-3 text-xs">
                            <span className="shrink-0 text-slate-600 dark:text-slate-400">
                              {t('可执行路径')}
                            </span>
                            <span className="truncate font-mono text-[11px] text-slate-700 dark:text-slate-300">
                              {cli.path}
                            </span>
                          </div>
                        ) : null}

                        <div className="border-t border-sky-200/60 pt-2.5 dark:border-slate-800/80">
                          <div className="flex items-center justify-between gap-2 text-xs">
                            <span className="text-slate-600 dark:text-slate-400">
                              {t('当前默认鉴权')}
                            </span>
                            {activeDefault?.profileName ? (
                              <div className="flex items-center gap-1.5">
                                {activeIsOAuth ? (
                                  <span className="rounded border border-violet-500/35 bg-violet-500/10 px-1.5 py-0.5 text-[10px] font-medium text-violet-700 dark:text-violet-300">
                                    OAuth
                                  </span>
                                ) : null}
                                <span className="rounded-md border border-emerald-500/30 bg-emerald-500/10 px-2 py-0.5 text-[11px] font-medium text-emerald-700 dark:text-emerald-300">
                                  {activeDefault.profileName}
                                </span>
                              </div>
                            ) : activeDefault?.detectedLive ? (
                              <span className="rounded-md border border-amber-500/30 bg-amber-500/10 px-2 py-0.5 text-[11px] font-medium text-amber-700 dark:text-amber-300">
                                {t('检测到未归档本机登录态')}
                              </span>
                            ) : (
                              <span className="text-slate-500 dark:text-slate-400">
                                {t('未配置')}
                              </span>
                            )}
                          </div>
                          {activeDefault?.summary ? (
                            <p className="mt-1 truncate font-mono text-[11px] text-slate-600 dark:text-slate-400">
                              {activeDefault.summary}
                            </p>
                          ) : null}
                        </div>
                      </div>
                    </div>

                    {/* Quick Actions */}
                    <div className="mt-4 flex flex-wrap items-center justify-end gap-2">
                      {meta.supportsWebOAuth || meta.supportsOAuthImport ? (
                        <button
                          type="button"
                          onClick={() => setOAuthModalAgent(kind)}
                          className="inline-flex items-center gap-1.5 rounded-lg border border-violet-500/30 bg-violet-500/10 px-3 py-1.5 text-xs font-medium text-violet-700 transition-colors hover:bg-violet-500/20 dark:text-violet-300"
                        >
                          <Globe className="h-3.5 w-3.5" />
                          {meta.supportsWebOAuth ? t('OAuth 登录') : t('导入凭据')}
                        </button>
                      ) : null}
                      <button
                        type="button"
                        onClick={() => onNavigateProfiles(kind)}
                        className="inline-flex items-center gap-1.5 rounded-lg border border-sky-200/80 bg-white/85 px-3 py-1.5 text-xs font-medium text-slate-700 transition-colors hover:bg-white dark:border-slate-700 dark:bg-slate-800/80 dark:text-slate-200 dark:hover:bg-slate-800"
                      >
                        <KeyRound className="h-3.5 w-3.5" />
                        {t('管理鉴权')}
                      </button>
                      <button
                        type="button"
                        onClick={() => onLaunchInstance(kind)}
                        className="inline-flex items-center gap-1.5 rounded-lg bg-indigo-600 px-3 py-1.5 text-xs font-medium text-white transition-colors hover:bg-indigo-500"
                      >
                        <Rocket className="h-3.5 w-3.5" />
                        {t('启动多开实例')}
                      </button>
                    </div>
                  </div>
                );
              })}
            </div>
          ) : null}

          {standbyMatrixPlatforms.length > 0 ? (
            <section className="rounded-2xl border border-sky-200/70 bg-white/70 p-4 shadow-sm shadow-sky-900/[0.04] backdrop-blur-md dark:border-slate-800 dark:bg-slate-900/70">
              <div className="mb-3 flex flex-wrap items-center justify-between gap-2">
                <div className="flex items-center gap-2">
                  <h3 className="text-sm font-semibold text-slate-800 dark:text-slate-200">
                    {t('更多支持平台（未安装 CLI 且暂未配置账号）')}
                  </h3>
                  <span className="rounded-full border border-sky-200/70 bg-sky-50/70 px-2 py-0.5 font-mono text-[11px] text-slate-600 dark:border-slate-800 dark:bg-slate-950 dark:text-slate-400">
                    {t('{count} 个平台', { count: standbyMatrixPlatforms.length })}
                  </span>
                </div>
                <span className="text-[11px] text-slate-500 dark:text-slate-400">
                  {t('安装对应 CLI 或添加鉴权档案后将自动展开详细状态')}
                </span>
              </div>

              <div className="grid grid-cols-1 gap-3 sm:grid-cols-2 lg:grid-cols-3 xl:grid-cols-4">
                {standbyMatrixPlatforms.map((kind) => {
                  const meta = AGENTS[kind];
                  return (
                    <div
                      key={kind}
                      className="flex flex-col justify-between rounded-xl border border-sky-200/60 bg-sky-50/50 p-3.5 transition-colors hover:border-sky-300/80 dark:border-slate-800/80 dark:bg-slate-950/60 dark:hover:border-slate-700"
                    >
                      <div>
                        <div className="flex items-center justify-between gap-2">
                          <div className="flex min-w-0 items-center gap-2">
                            <span className="flex h-7 w-7 shrink-0 items-center justify-center rounded-lg border border-sky-200/70 bg-white/80 dark:border-slate-800 dark:bg-slate-900">
                              <AgentBrandIcon agent={kind} size={16} />
                            </span>
                            <span className="truncate text-xs font-semibold text-slate-800 dark:text-slate-200">
                              {meta.label}
                            </span>
                          </div>
                          <span
                            className={`shrink-0 rounded border px-1.5 py-0.5 font-mono text-[10px] font-medium ${meta.badgeClass}`}
                          >
                            {meta.binary}
                          </span>
                        </div>
                        <p className="mt-2 line-clamp-2 text-[11px] leading-relaxed text-slate-600 dark:text-slate-400">
                          {t(meta.description)}
                        </p>
                      </div>

                      <div className="mt-3 flex items-center justify-between gap-1.5 border-t border-sky-200/50 pt-2.5 dark:border-slate-800/70">
                        <span className="inline-flex items-center gap-1 text-[11px] text-slate-500 dark:text-slate-400">
                          <XCircle className="h-3 w-3 text-slate-400" />
                          {t('未安装')}
                        </span>
                        <div className="flex items-center gap-1.5">
                          {meta.supportsWebOAuth || meta.supportsOAuthImport ? (
                            <button
                              type="button"
                              onClick={() => setOAuthModalAgent(kind)}
                              className="rounded-md border border-violet-500/30 bg-violet-500/10 px-2 py-1 text-[11px] font-medium text-violet-700 hover:bg-violet-500/20 dark:text-violet-300"
                            >
                              {meta.supportsWebOAuth ? 'OAuth' : t('导入')}
                            </button>
                          ) : null}
                          <button
                            type="button"
                            onClick={() => onNavigateProfiles(kind)}
                            className="rounded-md border border-sky-200/80 bg-white/85 px-2 py-1 text-[11px] font-medium text-slate-700 hover:bg-white dark:border-slate-700 dark:bg-slate-800 dark:text-slate-200"
                          >
                            {t('配置')}
                          </button>
                        </div>
                      </div>
                    </div>
                  );
                })}
              </div>
            </section>
          ) : null}
        </div>
      )}

      <OAuthLoginModal
        open={Boolean(oauthModalAgent)}
        initialAgent={oauthModalAgent ?? 'antigravity'}
        onClose={() => setOAuthModalAgent(null)}
        onSuccess={() => loadOverview()}
      />

      {/* S5 ⚙️ 直达：与 ProfilesPage 全站一致的每卡运行配置编辑弹窗 */}
      {runtimeSettingsProfile ? (
        <RuntimeSettingsModal
          profile={runtimeSettingsProfile}
          open
          onClose={() => setRuntimeSettingsProfileId(null)}
          onSaved={loadOverview}
        />
      ) : null}

      {/* 049：Pi/OMP 唯一全局运行配置弹窗（分组标题右侧入口挂载；保存后静默刷新总览） */}
      {globalRuntimeAgent ? (
        <RuntimeSettingsModal
          open
          mode="global"
          globalAgent={globalRuntimeAgent}
          onClose={() => setGlobalRuntimeAgent(null)}
          onSaved={() => loadOverview()}
        />
      ) : null}
    </div>
  );
}
