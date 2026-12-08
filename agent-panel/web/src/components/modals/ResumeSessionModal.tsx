import React, { useCallback, useEffect, useState } from 'react';
import {
  ArrowLeftRight,
  Copy,
  FolderOpen,
  History,
  Info,
  Loader2,
  RefreshCw,
  ShieldCheck,
  X,
} from 'lucide-react';
import { api, ApiError } from '../../api/client';
import { AGENTS, getAgentMeta } from '../../constants/agents';
import type {
  AgentKind,
  DiscoveredSession,
  EngineLaunchMeta,
  InstanceView,
  ProfileSummary,
  QuotaWindow,
} from '../../types/api';
import { copyTextToClipboard } from '../../utils/clipboard';
import { AgentBadge } from '../AgentBadge';
import { AgentBrandIcon } from '../AgentIcons';
import { PlanTierBadge } from '../QuotaBars';
import { useToast } from '../Toast';
import { translateText, useT } from '../../i18n';

export type ResumeSessionModalTarget =
  | { mode: 'resume'; session: DiscoveredSession }
  | { mode: 'switch'; instance: InstanceView };

interface ResumeSessionModalProps {
  target: ResumeSessionModalTarget | null;
  onClose: () => void;
  onSuccess: (instance: InstanceView) => void;
}

const INSTANCE_NAME_RE = /^[a-z0-9-_]+$/;

function getAuthKindLabel(authKind: ProfileSummary['authKind']): string {
  if (authKind === 'oauth') return translateText('OAuth 账号');
  if (authKind === 'live_snapshot') return translateText('本机快照');
  return translateText('API 预设');
}

// 053/T191（I-075）：Antigravity 专项——仅保留自家 Gemini 池子窗口（忽略 Claude / GPT /
// 第三方池），彻底消除被外部池 0% 拖成 0% 的现象。识别依据：后端 agy_quota_daemon
// 窗口 group 为 `GEMINI MODELS`（claude/gpt 池为 `CLAUDE AND GPT MODELS`，逐模型杂项为
// `other_models`），窗口 id 经 group_slug 归一化后以 `gemini` 开头（如 gemini-5h / gemini-weekly）。
function isAgyGeminiPoolWindow(win: QuotaWindow): boolean {
  const group = (win.group ?? '').trim().toLowerCase();
  const id = win.id.toLowerCase();
  return group.includes('gemini') || id.startsWith('gemini');
}

/** 5h 窗口识别：claude five_hour · codex primary_5h · kimi kimi_5h · agy gemini-5h 等 */
function isFiveHourQuotaWindow(win: QuotaWindow): boolean {
  const id = win.id.toLowerCase();
  return id.includes('5h') || id.includes('five_hour') || id.includes('five-hour');
}

/** 周窗口识别：claude seven_day · codex secondary_weekly · kimi kimi_7d · agy gemini-weekly 等 */
function isWeeklyQuotaWindow(win: QuotaWindow): boolean {
  const id = win.id.toLowerCase();
  return id.includes('week') || id.includes('7d') || id.includes('seven_day');
}

const clampPercent = (v: number): number => Math.max(0, Math.min(100, v));

const formatQuotaPct = (v: number): string =>
  Number.isInteger(v) ? `${v}%` : `${v.toFixed(1)}%`;

/** 配额徽标配色（与既有额度阈值一致：≥50 绿 / ≥20 黄 / 其余红） */
const quotaChipClass = (pct: number): string =>
  pct >= 50
    ? 'border-emerald-500/30 bg-emerald-500/10 text-emerald-700 dark:border-emerald-500/25 dark:bg-emerald-500/15 dark:text-emerald-300'
    : pct >= 20
      ? 'border-amber-500/30 bg-amber-500/10 text-amber-700 dark:border-amber-500/25 dark:bg-amber-500/15 dark:text-amber-300'
      : 'border-rose-500/30 bg-rose-500/10 text-rose-700 dark:border-rose-500/25 dark:bg-rose-500/15 dark:text-rose-300';

/**
 * 053/T191（I-075）：过滤后的双窗口视图——5h 额度 + 周额度；两者皆缺（单窗口/余额型）
 * 时回退为过滤后窗口的最低余量。antigravity 先按 Gemini 池子过滤（仅自家池，不回退
 * 第三方池）。
 */
function getDualWindowPercents(
  profile: ProfileSummary,
  agent: AgentKind | null,
): { fiveHour: number | null; weekly: number | null; fallbackLowest: number | null } {
  const all = profile.quota?.supported ? profile.quota.windows : [];
  const windows =
    agent === 'antigravity' ? all.filter(isAgyGeminiPoolWindow) : all;
  const fiveHour = windows.find(isFiveHourQuotaWindow) ?? null;
  const weekly = windows.find(isWeeklyQuotaWindow) ?? null;
  if (!fiveHour && !weekly) {
    return {
      fiveHour: null,
      weekly: null,
      fallbackLowest:
        windows.length > 0
          ? Math.min(...windows.map((w) => clampPercent(w.remainingPercent)))
          : null,
    };
  }
  return {
    fiveHour: fiveHour !== null ? clampPercent(fiveHour.remainingPercent) : null,
    weekly: weekly !== null ? clampPercent(weekly.remainingPercent) : null,
    fallbackLowest: null,
  };
}

/** 053/T191（I-075）：下拉后缀展示过滤后的 5h + 周双窗口（如 `Max · 5h 82% · 周 64%`） */
function formatQuotaOptionSuffix(
  profile: ProfileSummary,
  agent: AgentKind | null,
): string {
  const parts: string[] = [];
  if (profile.quota?.planTier) {
    parts.push(profile.quota.planTier);
  }
  const dual = getDualWindowPercents(profile, agent);
  if (dual.fiveHour !== null) {
    parts.push(`5h ${formatQuotaPct(dual.fiveHour)}`);
  }
  if (dual.weekly !== null) {
    // 053 静态锚点原文模板形状：`周 ${formatQuotaPct(dual.weekly)}`（i18n 后等价为 {pct} 占位符插值）
    parts.push(translateText('周 {pct}', { pct: formatQuotaPct(dual.weekly) }));
  }
  if (
    dual.fiveHour === null &&
    dual.weekly === null &&
    dual.fallbackLowest !== null
  ) {
    parts.push(translateText('余量 {pct}', { pct: formatQuotaPct(dual.fallbackLowest) }));
  }
  return parts.length > 0 ? ` · ${parts.join(' · ')}` : '';
}

function resolveAgentKind(raw?: string | null): AgentKind | null {
  if (!raw) return null;
  if (raw in AGENTS) {
    return raw as AgentKind;
  }
  return null;
}

export function ResumeSessionModal({
  target,
  onClose,
  onSuccess,
}: ResumeSessionModalProps) {
  const toast = useToast();
  const t = useT();
  const [profiles, setProfiles] = useState<ProfileSummary[]>([]);
  const [loadingProfiles, setLoadingProfiles] = useState(false);
  const [profileId, setProfileId] = useState('');
  const [instanceName, setInstanceName] = useState('');
  const [sessionIdInput, setSessionIdInput] = useState('');
  const [fullAccess, setFullAccess] = useState(true);
  const [engineSpecs, setEngineSpecs] = useState<
    Partial<Record<AgentKind, EngineLaunchMeta>>
  >({});
  const [submitting, setSubmitting] = useState(false);
  // 053/T191（I-075）：后台静默刷新 / 手动刷新共用 loading 态（图标转圈）
  const [quotaRefreshing, setQuotaRefreshing] = useState(false);

  const isOpen = target !== null;
  const isSwitch = target?.mode === 'switch';
  const agent: AgentKind | null = target
    ? target.mode === 'resume'
      ? target.session.agent
      : resolveAgentKind(target.instance.agent)
    : null;
  const currentBoundProfileId =
    target?.mode === 'switch' ? target.instance.profileId ?? null : null;

  useEffect(() => {
    if (!target) return;
    setInstanceName('');
    setFullAccess(true);
    setSessionIdInput(
      target.mode === 'switch' ? target.instance.sessionId ?? '' : '',
    );
    let cancelled = false;
    api
      .getSystemEngines()
      .then((res) => {
        if (!cancelled) setEngineSpecs(res.engines ?? {});
      })
      .catch(() => {
        // 后端不可用或旧版后端时回退通用提示文本
      });
    return () => {
      cancelled = true;
    };
  }, [target]);

  useEffect(() => {
    if (!target || !agent) {
      setProfiles([]);
      setProfileId('');
      return;
    }

    let cancelled = false;
    setLoadingProfiles(true);
    api
      .listProfiles(agent)
      .then((list) => {
        if (cancelled) return;
        setProfiles(list);

        if (target.mode === 'switch') {
          const currentId = target.instance.profileId;
          const differentProfile = currentId
            ? list.find((p) => p.id !== currentId)
            : undefined;
          const fallback =
            differentProfile ??
            list.find((p) => p.isActiveDefault) ??
            list[0];
          setProfileId(fallback ? fallback.id : '');
        } else {
          const def = list.find((p) => p.isActiveDefault) ?? list[0];
          setProfileId(def ? def.id : '');
        }
      })
      .catch((err) => {
        if (cancelled) return;
        const msg = err instanceof ApiError ? err.message : t('加载鉴权列表失败');
        toast.error(t('加载 Profile 失败'), msg);
      })
      .finally(() => {
        if (!cancelled) setLoadingProfiles(false);
      });

    return () => {
      cancelled = true;
    };
  }, [target, agent, toast]);

  /** 053/T191（I-075）：把最新配额快照原地合并进当前 profiles（保持列表顺序，不重排下拉） */
  const mergeFreshQuotas = useCallback((freshList: ProfileSummary[]) => {
    const byId = new Map(freshList.map((p) => [p.id, p]));
    setProfiles((prev) => {
      if (prev.length === 0) return prev;
      return prev.map((p) => {
        const fresh = byId.get(p.id);
        return fresh ? { ...p, quota: fresh.quota ?? p.quota } : p;
      });
    });
  }, []);

  /** 053/T191（I-075）：静默刷新该平台最新配额（antigravity 走可用配额刷新接口
   *  /profiles/refresh-quotas，由后端短路到 tmux 监控会话；失败静默返回 false） */
  const refreshQuotasSilently = useCallback(
    async (agentKind: AgentKind): Promise<boolean> => {
      try {
        const freshList = await api.refreshAllQuotas({ agent: agentKind });
        mergeFreshQuotas(freshList);
        return true;
      } catch {
        return false;
      }
    },
    [mergeFreshQuotas],
  );

  // 053/T191（I-075）：弹窗打开缓存秒显后，后台静默刷新最新配额（不阻塞、失败静默）
  useEffect(() => {
    if (!target || !agent) return;
    let cancelled = false;
    setQuotaRefreshing(true);
    void refreshQuotasSilently(agent).finally(() => {
      if (!cancelled) setQuotaRefreshing(false);
    });
    return () => {
      cancelled = true;
    };
  }, [target, agent, refreshQuotasSilently]);

  /** 053/T191（I-075）：手动刷新钮——同一刷新通道；失败时才以 toast 提示 */
  const handleManualRefreshQuotas = async () => {
    if (!agent || quotaRefreshing) return;
    setQuotaRefreshing(true);
    const ok = await refreshQuotasSilently(agent);
    setQuotaRefreshing(false);
    if (!ok) {
      toast.error(t('刷新配额失败'), t('该平台配额接口暂不可用，请稍后重试'));
    }
  };

  if (!isOpen || !target) return null;

  const agentMeta = getAgentMeta(agent);
  const selectedProfile = profiles.find((p) => p.id === profileId) ?? null;
  const trimmedName = instanceName.trim();
  const nameValid =
    trimmedName.length === 0 || INSTANCE_NAME_RE.test(trimmedName);
  const selectedDualQuota = selectedProfile
    ? getDualWindowPercents(selectedProfile, agent)
    : null;
  const fullAccessFlag =
    (agent ? engineSpecs[agent]?.fullAccessHint?.trim() : '') ||
    t('跳过交互确认');

  const handleCopySessionId = async (sid: string) => {
    const ok = await copyTextToClipboard(sid);
    if (ok) {
      toast.success(t('已复制会话 ID'), sid);
    } else {
      toast.error(t('复制失败'), t('请手动复制会话 ID'));
    }
  };

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!profileId) {
      toast.warning(t('请选择鉴权 Profile'));
      return;
    }
    if (!isSwitch && !nameValid) {
      toast.warning(
        t('实例名称格式不合法'),
        t('仅允许小写字母、数字、连字符 - 与下划线 _'),
      );
      return;
    }

    setSubmitting(true);
    try {
      if (target.mode === 'resume') {
        const instance = await api.resumeSession({
          agent: target.session.agent,
          sessionId: target.session.sessionId,
          profileId,
          cwd: target.session.cwd,
          name: trimmedName || undefined,
          fullAccess,
        });
        onSuccess(instance);
      } else {
        const targetKey = target.instance.address || target.instance.name;
        const trimmedSid = sessionIdInput.trim();
        const instance = await api.switchInstanceProfile(targetKey, {
          profileId,
          sessionId: trimmedSid || undefined,
          fullAccess,
        });
        onSuccess(instance);
      }
    } catch (err) {
      const msg =
        err instanceof ApiError
          ? err.message
          : isSwitch
            ? t('换号续聊失败')
            : t('恢复会话失败');
      toast.error(isSwitch ? t('换号续聊失败') : t('恢复会话失败'), msg);
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-slate-950/70 p-4 backdrop-blur-sm">
      <div className="max-h-[90vh] w-full max-w-xl overflow-y-auto rounded-2xl border border-sky-200/70 bg-white/95 p-6 shadow-2xl shadow-sky-950/15 backdrop-blur-md dark:border-slate-800 dark:bg-slate-900/95 dark:shadow-none">
        {/* Header */}
        <div className="flex items-start justify-between gap-3">
          <div className="flex items-center gap-3">
            <div
              className={`flex h-9 w-9 shrink-0 items-center justify-center rounded-xl ${
                isSwitch
                  ? 'bg-indigo-500/15 text-indigo-600 dark:bg-indigo-500/15 dark:text-indigo-400'
                  : 'bg-sky-500/15 text-sky-600 dark:bg-sky-500/15 dark:text-sky-400'
              }`}
            >
              {isSwitch ? (
                <ArrowLeftRight className="h-5 w-5" />
              ) : (
                <History className="h-5 w-5" />
              )}
            </div>
            <div>
              <h3 className="text-base font-semibold text-slate-900 dark:text-slate-100">
                {isSwitch ? t('一键换号续聊') : t('选鉴权恢复历史会话')}
              </h3>
              <p className="mt-0.5 text-xs text-slate-500 dark:text-slate-400">
                {isSwitch
                  ? t('为运行中实例切换新的鉴权身份并接续当前对话上下文')
                  : t('使用指定 Profile 的独立鉴权目录拉起原历史会话')}
              </p>
            </div>
          </div>

          <button
            type="button"
            disabled={submitting}
            onClick={onClose}
            className="rounded-lg p-1 text-slate-400 transition-colors hover:bg-sky-100/70 hover:text-slate-600 dark:hover:bg-slate-800 dark:hover:text-slate-200"
          >
            <X className="h-4 w-4" />
          </button>
        </div>

        <form onSubmit={handleSubmit} className="mt-5 space-y-4">
          {/* Context Summary Card */}
          {target.mode === 'resume' ? (
            <div className="space-y-2 rounded-xl border border-sky-200/70 bg-sky-50/60 p-3.5 dark:border-slate-800 dark:bg-slate-950/70">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <div className="flex items-center gap-2">
                  <AgentBadge agent={target.session.agent} />
                  {typeof target.session.stepCount === 'number' ? (
                    <span className="rounded-md border border-sky-200/70 bg-white/80 px-2 py-0.5 font-mono text-[11px] text-slate-600 dark:border-slate-700 dark:bg-slate-900 dark:text-slate-300">
                      {t('{count} 步', { count: target.session.stepCount })}
                    </span>
                  ) : null}
                </div>
                <button
                  type="button"
                  onClick={() => handleCopySessionId(target.session.sessionId)}
                  title={t('点击复制完整 Session ID: {id}', { id: target.session.sessionId })}
                  className="inline-flex items-center gap-1 rounded-md border border-sky-200/70 bg-white/80 px-2 py-0.5 font-mono text-[11px] text-slate-600 transition-colors hover:border-sky-300 hover:text-slate-900 dark:border-slate-700 dark:bg-slate-900 dark:text-slate-300 dark:hover:text-slate-100"
                >
                  <span className="max-w-[180px] truncate">
                    {target.session.sessionId}
                  </span>
                  <Copy className="h-3 w-3 shrink-0" />
                </button>
              </div>

              <div className="text-sm font-medium text-slate-900 dark:text-slate-100">
                {target.session.title || t('（无标题会话）')}
              </div>

              <div className="flex items-center gap-1.5 text-xs text-slate-600 dark:text-slate-400">
                <FolderOpen className="h-3.5 w-3.5 shrink-0 text-slate-500" />
                <span className="truncate font-mono text-[11px]">
                  {target.session.cwd || '—'}
                </span>
              </div>
            </div>
          ) : (
            <div className="space-y-2 rounded-xl border border-sky-200/70 bg-sky-50/60 p-3.5 dark:border-slate-800 dark:bg-slate-950/70">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <div className="flex flex-wrap items-center gap-2">
                  <AgentBadge agent={target.instance.agent} />
                  <span className="font-mono text-sm font-semibold text-slate-900 dark:text-slate-100">
                    {target.instance.name}
                  </span>
                  {target.instance.address ? (
                    <span className="font-mono text-xs text-slate-500 dark:text-slate-400">
                      {target.instance.address}
                    </span>
                  ) : null}
                </div>
                {target.instance.profileName ? (
                  <span className="rounded-md border border-indigo-500/25 bg-indigo-500/10 px-2 py-0.5 text-[11px] font-medium text-indigo-700 dark:text-indigo-300">
                    {t('当前账号：{name}', { name: target.instance.profileName })}
                  </span>
                ) : null}
              </div>

              <div className="flex items-center gap-1.5 text-xs text-slate-600 dark:text-slate-400">
                <FolderOpen className="h-3.5 w-3.5 shrink-0 text-slate-500" />
                <span className="truncate font-mono text-[11px]">
                  {target.instance.cwd || '—'}
                </span>
              </div>
            </div>
          )}

          {/* Switch mode: Session ID field */}
          {isSwitch ? (
            <div>
              <div className="mb-1.5 flex items-center justify-between gap-2">
                <label className="text-xs font-medium text-slate-700 dark:text-slate-300">
                  {t('目标会话 ID（可选）')}
                </label>
                {target.instance.sessionId ? (
                  <span className="inline-flex items-center gap-1 rounded-full border border-emerald-500/30 bg-emerald-500/10 px-2 py-0.5 text-[10px] font-medium text-emerald-700 dark:text-emerald-300">
                    {t('已自动识别原生会话')}
                  </span>
                ) : null}
              </div>
              <input
                type="text"
                value={sessionIdInput}
                onChange={(e) => setSessionIdInput(e.target.value)}
                placeholder={t('留空自动反查原生会话 ID')}
                className="w-full rounded-lg border border-sky-200/80 bg-white/85 px-3 py-2 font-mono text-xs text-slate-900 outline-none focus:border-indigo-500 focus:ring-2 focus:ring-indigo-500/20 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
              />
              <p className="mt-1 text-[11px] text-slate-500 dark:text-slate-400">
                {t('留空将由后端按工作目录/进程自动反查原生会话 ID')}
              </p>
            </div>
          ) : null}

          {/* Profile Selector */}
          <div>
            <div className="mb-1.5 flex items-center justify-between gap-2">
              <div className="flex items-center gap-1.5">
                <label className="flex items-center gap-1.5 text-xs font-medium text-slate-700 dark:text-slate-300">
                  <AgentBrandIcon agent={agent} size={14} />
                  <span>
                    {isSwitch ? t('切换至目标鉴权 Profile') : t('选择鉴权 Profile')}
                  </span>
                  <span className="text-rose-500">*</span>
                </label>
                {/* 053/T191（I-075）：手动刷新配额钮（后台静默刷新进行中时转圈） */}
                <button
                  type="button"
                  onClick={() => void handleManualRefreshQuotas()}
                  disabled={quotaRefreshing}
                  title={t('刷新该平台最新配额')}
                  aria-label={t('刷新该平台最新配额')}
                  className="inline-flex h-5 w-5 items-center justify-center rounded text-slate-400 transition-colors hover:bg-sky-100/70 hover:text-slate-600 disabled:cursor-not-allowed disabled:opacity-50 dark:hover:bg-slate-800 dark:hover:text-slate-200"
                >
                  <RefreshCw
                    className={`h-3 w-3 ${quotaRefreshing ? 'animate-spin' : ''}`}
                  />
                </button>
              </div>
              {agentMeta ? (
                <span className="text-[11px] text-slate-500 dark:text-slate-400">
                  {agentMeta.label}
                </span>
              ) : null}
            </div>

            {loadingProfiles ? (
              <div className="flex items-center gap-2 rounded-lg border border-sky-200/80 bg-sky-50/60 px-3 py-2.5 text-xs text-slate-500 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-400">
                <Loader2 className="h-3.5 w-3.5 animate-spin" />
                {t('正在加载可用鉴权 Profile...')}
              </div>
            ) : profiles.length === 0 ? (
              <div className="rounded-lg border border-amber-500/35 bg-amber-500/10 px-3 py-2.5 text-xs text-amber-700 dark:text-amber-300">
                {t('当前 {agent} 尚无可用 Profile，请先在「鉴权管理」页面添加 OAuth 账号、导入本机快照或创建 API 预设。', { agent: agentMeta?.label ?? agent ?? t('该平台') })}
              </div>
            ) : (
              <>
                <select
                  value={profileId}
                  onChange={(e) => setProfileId(e.target.value)}
                  className="w-full rounded-lg border border-sky-200/80 bg-white/85 px-3 py-2 text-sm text-slate-900 outline-none focus:border-indigo-500 focus:ring-2 focus:ring-indigo-500/20 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
                >
                  {profiles.map((p) => {
                    const kindLabel = getAuthKindLabel(p.authKind);
                    const isCurrent =
                      isSwitch &&
                      currentBoundProfileId !== null &&
                      p.id === currentBoundProfileId;
                    const currentMark = isCurrent ? t(' (当前使用)') : '';
                    const quotaSuffix = formatQuotaOptionSuffix(p, agent);
                    return (
                      <option key={p.id} value={p.id}>
                        [{kindLabel}] {p.name}
                        {currentMark}
                        {quotaSuffix}
                      </option>
                    );
                  })}
                </select>

                {selectedProfile ? (
                  <div className="mt-2 flex flex-wrap items-center gap-2 text-[11px] text-slate-600 dark:text-slate-400">
                    {selectedProfile.credentialHint ? (
                      <span className="rounded bg-sky-100/70 px-1.5 py-0.5 font-mono text-slate-700 dark:bg-slate-800 dark:text-slate-300">
                        {selectedProfile.credentialHint}
                      </span>
                    ) : null}
                    {selectedProfile.model ? (
                      <span className="rounded bg-slate-100 px-1.5 py-0.5 font-mono text-slate-700 dark:bg-slate-800 dark:text-slate-300">
                        {selectedProfile.model}
                      </span>
                    ) : null}
                    <PlanTierBadge tier={selectedProfile.quota?.planTier} />
                    {/* 053/T191（I-075）：过滤后 5h + 周双窗口徽标（单窗口/余额型按实回退） */}
                    {selectedDualQuota?.fiveHour != null ? (
                      <span
                        className={`inline-flex items-center rounded-md border px-2 py-0.5 font-mono text-[11px] font-semibold ${quotaChipClass(selectedDualQuota.fiveHour)}`}
                      >
                        5h {formatQuotaPct(selectedDualQuota.fiveHour)}
                      </span>
                    ) : null}
                    {selectedDualQuota?.weekly != null ? (
                      <span
                        className={`inline-flex items-center rounded-md border px-2 py-0.5 font-mono text-[11px] font-semibold ${quotaChipClass(selectedDualQuota.weekly)}`}
                      >
                        周 {formatQuotaPct(selectedDualQuota.weekly)}
                      </span>
                    ) : null}
                    {selectedDualQuota != null &&
                    selectedDualQuota.fiveHour === null &&
                    selectedDualQuota.weekly === null &&
                    selectedDualQuota.fallbackLowest !== null ? (
                      <span
                        className={`inline-flex items-center rounded-md border px-2 py-0.5 font-mono text-[11px] font-semibold ${quotaChipClass(selectedDualQuota.fallbackLowest)}`}
                      >
                      {t('余量 {pct}', { pct: formatQuotaPct(selectedDualQuota.fallbackLowest) })}
                      </span>
                    ) : null}
                  </div>
                ) : null}
              </>
            )}
          </div>

          {/* Resume mode: Optional Instance Name */}
          {!isSwitch ? (
            <div>
              <label className="mb-1.5 block text-xs font-medium text-slate-700 dark:text-slate-300">
                {t('实例名称（可选）')}
              </label>
              <input
                type="text"
                value={instanceName}
                onChange={(e) => setInstanceName(e.target.value)}
                placeholder={t('留空自动生成，如 agy-r-1f64de')}
                className={`w-full rounded-lg border bg-white/85 px-3 py-2 font-mono text-sm text-slate-900 outline-none focus:ring-2 dark:bg-slate-950 dark:text-slate-100 ${
                  !nameValid
                    ? 'border-rose-500 focus:border-rose-500 focus:ring-rose-500/20'
                    : 'border-sky-200/80 focus:border-indigo-500 focus:ring-indigo-500/20 dark:border-slate-700'
                }`}
              />
              {!nameValid ? (
                <p className="mt-1 text-[11px] text-rose-500">
                  {t('仅允许小写字母、数字、连字符 - 与下划线 _（匹配 [a-z0-9-_]）')}
                </p>
              ) : null}
            </div>
          ) : null}

          {/* Full Access Checkbox */}
          <label className="flex cursor-pointer items-start gap-2.5 rounded-xl border border-sky-200/70 bg-white/70 p-3 transition-colors hover:bg-white dark:border-slate-800 dark:bg-slate-950/60 dark:hover:bg-slate-950">
            <input
              type="checkbox"
              checked={fullAccess}
              onChange={(e) => setFullAccess(e.target.checked)}
              className="mt-0.5 h-4 w-4 rounded border-slate-300 text-indigo-600 focus:ring-indigo-500"
            />
            <div className="min-w-0 flex-1">
              <div className="flex items-center gap-1.5 text-xs font-medium text-slate-800 dark:text-slate-200">
                <ShieldCheck className="h-3.5 w-3.5 text-indigo-500" />
                <span>{t('全权限模式（跳过交互审批）')}</span>
              </div>
              <p className="mt-0.5 font-mono text-[11px] text-slate-500 dark:text-slate-400">
                {t('自动附加参数：{flag}', { flag: fullAccessFlag })}
              </p>
            </div>
          </label>

          {/* Info Note */}
          {isSwitch ? (
            <div className="flex items-start gap-2 rounded-xl border border-amber-500/30 bg-amber-500/10 px-3.5 py-2.5 text-xs text-amber-800 dark:border-amber-500/25 dark:bg-amber-500/10 dark:text-amber-200">
              <Info className="mt-0.5 h-4 w-4 shrink-0 text-amber-600 dark:text-amber-400" />
              <span>
                {t('若目标终端为常驻 Shell 壳（如 Ovis 终端或面板新建壳），将在原壳内原地换号续聊（壳编号、Ovis 窗口与标签全部不变，看门狗无感）；若为裸进程终端则保留全部标签平滑重建。')}
              </span>
            </div>
          ) : (
            <div className="flex items-start gap-2 rounded-xl border border-sky-200/80 bg-sky-500/10 px-3.5 py-2.5 text-xs text-sky-800 dark:border-sky-500/25 dark:bg-sky-500/10 dark:text-sky-200">
              <Info className="mt-0.5 h-4 w-4 shrink-0 text-sky-600 dark:text-sky-400" />
              <span>
                {t('仅隔离鉴权凭据，共享本机历史会话目录，零反代直连。')}
              </span>
            </div>
          )}

          {/* Actions */}
          <div className="flex items-center justify-end gap-2.5 pt-2">
            <button
              type="button"
              disabled={submitting}
              onClick={onClose}
              className="rounded-lg border border-sky-200/80 bg-white/80 px-3.5 py-2 text-sm font-medium text-slate-700 transition-colors hover:bg-white dark:border-slate-700 dark:bg-slate-800 dark:text-slate-300 dark:hover:bg-slate-700"
            >
              {t('取消')}
            </button>
            <button
              type="submit"
              disabled={
                submitting ||
                loadingProfiles ||
                profiles.length === 0 ||
                !profileId ||
                (!isSwitch && !nameValid)
              }
              className="inline-flex items-center gap-2 rounded-lg bg-indigo-600 px-4 py-2 text-sm font-medium text-white transition-colors hover:bg-indigo-500 disabled:opacity-55"
            >
              {submitting ? (
                <Loader2 className="h-4 w-4 animate-spin" />
              ) : isSwitch ? (
                <ArrowLeftRight className="h-4 w-4" />
              ) : (
                <History className="h-4 w-4" />
              )}
              {isSwitch ? t('确认换号续聊') : t('恢复并启动实例')}
            </button>
          </div>
        </form>
      </div>
    </div>
  );
}
