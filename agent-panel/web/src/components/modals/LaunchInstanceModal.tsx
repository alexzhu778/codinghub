import React, { useEffect, useRef, useState } from 'react';
import { ChevronDown, FolderOpen, Info, Loader2, Rocket, ShieldCheck, X } from 'lucide-react';
import { api, ApiError } from '../../api/client';
import { AGENT_ORDER, AGENTS } from '../../constants/agents';
import type {
  ActiveProjectEntry,
  AgentKind,
  EngineLaunchMeta,
  InstanceView,
  ProfileSummary,
} from '../../types/api';
import { AgentBrandIcon } from '../AgentIcons';
import { useToast } from '../Toast';
import { useT } from '../../i18n';

interface LaunchInstanceModalProps {
  open: boolean;
  initialAgent?: AgentKind;
  initialProfileId?: string;
  onClose: () => void;
  onLaunched: (instance: InstanceView) => void;
}

const INSTANCE_NAME_RE = /^[a-z0-9-_]+$/;

export function LaunchInstanceModal({
  open,
  initialAgent = 'claude',
  initialProfileId,
  onClose,
  onLaunched,
}: LaunchInstanceModalProps) {
  const toast = useToast();
  const t = useT();
  const [agent, setAgent] = useState<AgentKind>(initialAgent);
  const [profiles, setProfiles] = useState<ProfileSummary[]>([]);
  const [loadingProfiles, setLoadingProfiles] = useState(false);
  const [profileId, setProfileId] = useState('');
  const [name, setName] = useState('');
  const [cwd, setCwd] = useState('');
  const [activeProjects, setActiveProjects] = useState<ActiveProjectEntry[]>([]);
  const [cwdDropdownOpen, setCwdDropdownOpen] = useState(false);
  const [cwdFilterActive, setCwdFilterActive] = useState(false);
  const cwdContainerRef = useRef<HTMLDivElement | null>(null);
  const [fullAccess, setFullAccess] = useState(true);
  const [engineSpecs, setEngineSpecs] = useState<
    Partial<Record<AgentKind, EngineLaunchMeta>>
  >({});
  const [extraArgsInput, setExtraArgsInput] = useState('');
  const [initialPrompt, setInitialPrompt] = useState('');
  const [submitting, setSubmitting] = useState(false);

  useEffect(() => {
    if (!open) return;
    setFullAccess(true);
    setCwdDropdownOpen(false);
    setCwdFilterActive(false);
    let cancelled = false;
    api
      .getSystemEngines()
      .then((res) => {
        if (!cancelled) setEngineSpecs(res.engines ?? {});
      })
      .catch(() => {
        // 后端不可用或旧版后端时回退通用提示文本
      });
    api
      .getActiveProjects()
      .then((res) => {
        if (!cancelled) setActiveProjects(res.projects ?? []);
      })
      .catch(() => {
        if (!cancelled) setActiveProjects([]);
      });
    return () => {
      cancelled = true;
    };
  }, [open]);

  useEffect(() => {
    if (!cwdDropdownOpen) return;
    const handleOutside = (e: MouseEvent) => {
      if (
        cwdContainerRef.current &&
        !cwdContainerRef.current.contains(e.target as Node)
      ) {
        setCwdDropdownOpen(false);
      }
    };
    document.addEventListener('mousedown', handleOutside);
    return () => {
      document.removeEventListener('mousedown', handleOutside);
    };
  }, [cwdDropdownOpen]);

  useEffect(() => {
    if (!open) return;
    setAgent(initialAgent);
    setName(`${initialAgent}-1`);
    setExtraArgsInput('');
    setInitialPrompt('');
  }, [open, initialAgent]);

  useEffect(() => {
    if (!open) return;
    let cancelled = false;
    setLoadingProfiles(true);
    api
      .listProfiles(agent)
      .then((list) => {
        if (cancelled) return;
        setProfiles(list);
        // 090/S2：OMP 免 DB Profile——宿主 ~/.omp/agent/ 中已录 API 多厂商同时生效；
        // 仅当显式传入并命中的历史卡才复用，否则留空走后端 POST /api/v1/instances/launch 宿主直启路径。
        if (agent === 'omp') {
          setProfileId(
            initialProfileId &&
              agent === initialAgent &&
              list.some((p) => p.id === initialProfileId)
              ? initialProfileId
              : '',
          );
          return;
        }
        if (
          initialProfileId &&
          agent === initialAgent &&
          list.some((p) => p.id === initialProfileId)
        ) {
          setProfileId(initialProfileId);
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
  }, [open, agent, initialAgent, initialProfileId, toast]);

  if (!open) return null;

  const trimmedName = name.trim();
  const nameValid = trimmedName.length > 0 && INSTANCE_NAME_RE.test(trimmedName);
  const selectedProfile = profiles.find((p) => p.id === profileId) ?? null;
  const fullAccessFlag =
    engineSpecs[agent]?.fullAccessHint?.trim() || t('跳过交互确认');

  const handleAgentSwitch = (next: AgentKind) => {
    setAgent(next);
    setName(`${next}-1`);
    setExtraArgsInput('');
    // 090/S2：切到 OMP 立即清空历史 profileId（避免刷新完成前误用上一平台的 DB Profile），
    // 其余平台由 profiles 加载 effect 选中默认档案（行为不变）
    if (next === 'omp') setProfileId('');
  };

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    // 090/S2：OMP 不强制绑定 DB Profile（宿主 ~/.omp/agent/ 直启），其余引擎行为保持 100% 不变
    if (agent !== 'omp' && !profileId) {
      toast.warning(t('请选择鉴权 Profile'));
      return;
    }
    if (!nameValid) {
      toast.warning(t('实例名称格式不合法'), t('仅允许小写字母、数字、连字符 - 与下划线 _'));
      return;
    }
    if (!cwd.trim()) {
      toast.warning(t('请填写工作目录 (cwd)'));
      return;
    }

    const extraArgs = extraArgsInput
      .split(/\s+/)
      .map((s) => s.trim())
      .filter(Boolean);

    setSubmitting(true);
    try {
      const launched = await api.launchInstance({
        agent,
        // 090/S2：OMP 未选择历史卡时省略 profileId → 后端走宿主 ~/.omp/agent/ 直启
        ...(profileId ? { profileId } : {}),
        name: trimmedName,
        cwd: cwd.trim(),
        fullAccess,
        extraArgs: extraArgs.length > 0 ? extraArgs : undefined,
        initialPrompt: initialPrompt.trim() || undefined,
      });
      toast.success(t('多开实例已启动'), `${launched.name} (${launched.address})`);
      onLaunched(launched);
      onClose();
    } catch (err) {
      const msg = err instanceof ApiError ? err.message : t('启动多开实例失败');
      toast.error(t('启动失败'), msg);
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-slate-950/75 p-4 backdrop-blur-sm">
      <div className="max-h-[90vh] w-full max-w-xl overflow-y-auto rounded-2xl border border-slate-200 bg-white p-6 shadow-2xl dark:border-slate-800 dark:bg-slate-900">
        <div className="flex items-start justify-between gap-3">
          <div className="flex items-center gap-3">
            <div className="flex h-9 w-9 items-center justify-center rounded-xl bg-indigo-500/10 text-indigo-500">
              <Rocket className="h-5 w-5" />
            </div>
            <div>
              <h3 className="text-base font-semibold text-slate-900 dark:text-slate-100">
                {t('启动独立鉴权多开实例')}
              </h3>
              <p className="mt-0.5 text-xs text-slate-500 dark:text-slate-400">
                {t('通过 herdr-core 注入隔离配置目录与指定 Profile，不污染系统默认设置')}
              </p>
            </div>
          </div>
          <button
            type="button"
            disabled={submitting}
            onClick={onClose}
            className="rounded-lg p-1 text-slate-400 hover:bg-slate-100 hover:text-slate-600 dark:hover:bg-slate-800 dark:hover:text-slate-200"
          >
            <X className="h-4 w-4" />
          </button>
        </div>

        <form onSubmit={handleSubmit} className="mt-5 space-y-4">
          {/* Agent Selector */}
          <div>
            <label className="mb-1.5 block text-xs font-medium text-slate-700 dark:text-slate-300">
              {t('Agent 平台')}
            </label>
            <div className="grid grid-cols-2 gap-2 sm:grid-cols-4">
              {AGENT_ORDER.map((kind) => {
                const meta = AGENTS[kind];
                const selected = agent === kind;
                return (
                  <button
                    key={kind}
                    type="button"
                    onClick={() => handleAgentSwitch(kind)}
                    className={`flex items-center justify-center gap-1.5 rounded-lg border px-2.5 py-2 text-xs font-medium transition-colors ${
                      selected
                        ? 'border-indigo-500 bg-indigo-500/10 text-indigo-600 dark:text-indigo-300'
                        : 'border-slate-200 bg-slate-50 text-slate-600 hover:bg-slate-100 dark:border-slate-800 dark:bg-slate-950 dark:text-slate-400 dark:hover:bg-slate-800'
                    }`}
                  >
                    <AgentBrandIcon agent={kind} size={14} />
                    <span className="truncate">
                      {meta.shortLabel === 'Agy' ? 'Antigravity' : meta.shortLabel}
                    </span>
                  </button>
                );
              })}
            </div>
          </div>

          {/* Profile Selector（090/S2：OMP 免 DB Profile，改为宿主直启说明卡片） */}
          <div>
            {agent === 'omp' ? (
              <>
                <label className="mb-1.5 block text-xs font-medium text-slate-700 dark:text-slate-300">
                  {t('鉴权来源：宿主 ~/.omp/agent/（免 DB Profile）')}
                </label>
                <div className="flex items-start gap-2 rounded-lg border border-sky-500/30 bg-sky-500/10 px-3 py-2.5 text-xs leading-relaxed text-sky-800 dark:border-sky-400/30 dark:bg-sky-500/10 dark:text-sky-200">
                  <Info className="mt-0.5 h-3.5 w-3.5 shrink-0" />
                  <span>
                    {t('OMP 直接使用宿主 ~/.omp/agent/ 中已录入的全部 API（多厂商同时生效），无需绑定单个 DB Profile；确认实例名称与工作目录后直接点「启动实例」即可。')}
                  </span>
                </div>
              </>
            ) : (
              <>
                <label className="mb-1.5 block text-xs font-medium text-slate-700 dark:text-slate-300">
                  {t('绑定鉴权 Profile')} <span className="text-rose-500">*</span>
                </label>
                {loadingProfiles ? (
              <div className="flex items-center gap-2 rounded-lg border border-slate-200 bg-slate-50 px-3 py-2 text-xs text-slate-500 dark:border-slate-700 dark:bg-slate-950">
                <Loader2 className="h-3.5 w-3.5 animate-spin" />
                {t('正在加载可用鉴权...')}
              </div>
            ) : profiles.length === 0 ? (
              <div className="rounded-lg border border-amber-500/30 bg-amber-500/10 px-3 py-2.5 text-xs text-amber-700 dark:text-amber-300">
                {t('当前 {agent} 尚无可用 Profile，请先在「鉴权管理」导入本机登录态或新建 API 预设。', { agent: AGENTS[agent].label })}
              </div>
            ) : (
              <>
                <select
                  value={profileId}
                  onChange={(e) => setProfileId(e.target.value)}
                  className="w-full rounded-lg border border-slate-200 bg-slate-50 px-3 py-2 text-sm text-slate-900 outline-none focus:border-indigo-500 focus:ring-2 focus:ring-indigo-500/20 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
                >
                  {profiles.map((p) => {
                    const kindLabel =
                      p.authKind === 'oauth'
                        ? t('OAuth 账号')
                        : p.authKind === 'live_snapshot'
                          ? t('本机快照')
                          : t('API 预设');
                    const defaultMark = p.isActiveDefault ? t(' · 使用中') : '';
                    return (
                      <option key={p.id} value={p.id}>
                        [{kindLabel}] {p.name}
                        {defaultMark}
                      </option>
                    );
                  })}
                </select>
                {selectedProfile ? (
                  <div className="mt-1.5 flex flex-wrap items-center gap-2 text-[11px] text-slate-500 dark:text-slate-400">
                    <span className="font-mono">{selectedProfile.credentialHint}</span>
                    {selectedProfile.model ? (
                      <span className="rounded bg-slate-100 px-1.5 py-0.5 font-mono dark:bg-slate-800">
                        {selectedProfile.model}
                      </span>
                    ) : null}
                    {selectedProfile.baseUrl ? (
                      <span className="truncate font-mono">{selectedProfile.baseUrl}</span>
                    ) : null}
                  </div>
                ) : null}
              </>
            )}
              </>
            )}
          </div>

          <div className="grid gap-4 sm:grid-cols-2">
            <div>
              <label className="mb-1.5 block text-xs font-medium text-slate-700 dark:text-slate-300">
                {t('实例名称')} <span className="text-rose-500">*</span>
              </label>
              <input
                type="text"
                value={name}
                onChange={(e) => setName(e.target.value)}
                placeholder="claude-worker-1"
                required
                className={`w-full rounded-lg border bg-slate-50 px-3 py-2 font-mono text-sm text-slate-900 outline-none focus:ring-2 dark:bg-slate-950 dark:text-slate-100 ${
                  trimmedName && !nameValid
                    ? 'border-rose-500 focus:border-rose-500 focus:ring-rose-500/20'
                    : 'border-slate-200 focus:border-indigo-500 focus:ring-indigo-500/20 dark:border-slate-700'
                }`}
              />
              <p
                className={`mt-1 text-[11px] ${
                  trimmedName && !nameValid
                    ? 'text-rose-500'
                    : 'text-slate-400'
                }`}
              >
                {t('合法格式：小写字母、数字、-、_（匹配 [a-z0-9-_]）')}
              </p>
            </div>

            <div ref={cwdContainerRef} className="relative">
              <label className="mb-1.5 block text-xs font-medium text-slate-700 dark:text-slate-300">
                {t('工作目录 (cwd)')} <span className="text-rose-500">*</span>
              </label>
              <div className="relative">
                <input
                  type="text"
                  value={cwd}
                  onChange={(e) => {
                    setCwd(e.target.value);
                    setCwdFilterActive(true);
                    if (activeProjects.length > 0) setCwdDropdownOpen(true);
                  }}
                  onFocus={() => {
                    if (activeProjects.length > 0) {
                      setCwdFilterActive(false);
                      setCwdDropdownOpen(true);
                    }
                  }}
                  onKeyDown={(e) => {
                    if (e.key === 'Escape') {
                      setCwdDropdownOpen(false);
                    }
                  }}
                  placeholder="/path/to/my-repo"
                  required
                  className={`w-full rounded-lg border border-slate-200 bg-slate-50 py-2 pl-3 font-mono text-sm text-slate-900 outline-none focus:border-indigo-500 focus:ring-2 focus:ring-indigo-500/20 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100 ${
                    activeProjects.length > 0 ? 'pr-9' : 'pr-3'
                  }`}
                />
                {activeProjects.length > 0 && (
                  <button
                    type="button"
                    aria-label={t('选择活跃项目目录')}
                    onMouseDown={(e) => e.preventDefault()}
                    onClick={() => {
                      setCwdFilterActive(false);
                      setCwdDropdownOpen((prev) => !prev);
                    }}
                    className="absolute inset-y-0 right-1.5 my-auto flex h-7 w-7 items-center justify-center rounded text-slate-400 transition-colors hover:bg-slate-200/70 hover:text-slate-700 dark:hover:bg-slate-800 dark:hover:text-slate-200"
                  >
                    <ChevronDown
                      className={`h-4 w-4 transition-transform ${
                        cwdDropdownOpen ? 'rotate-180' : ''
                      }`}
                    />
                  </button>
                )}
              </div>
              {cwdDropdownOpen && activeProjects.length > 0 && (() => {
                const query = cwd.trim().toLowerCase();
                const filtered =
                  cwdFilterActive && query.length > 0
                    ? activeProjects.filter(
                        (p) =>
                          p.path.toLowerCase().includes(query) ||
                          (p.name ?? '').toLowerCase().includes(query),
                      )
                    : activeProjects;
                return (
                  <div
                    role="listbox"
                    data-testid="active-projects-dropdown"
                    className="absolute left-0 right-0 z-20 mt-1 max-h-52 overflow-y-auto rounded-lg border border-slate-200 bg-white shadow-lg dark:border-slate-700 dark:bg-slate-900"
                  >
                    <div className="flex items-center justify-between border-b border-slate-100 px-2.5 py-1.5 text-[11px] font-medium text-slate-500 dark:border-slate-800 dark:text-slate-400">
                      <span className="inline-flex items-center gap-1">
                        <FolderOpen className="h-3 w-3" />
                        {t('活跃项目')}
                      </span>
                      <span>{filtered.length}</span>
                    </div>
                    {filtered.length === 0 ? (
                      <div className="px-3 py-2 text-xs text-slate-500 dark:text-slate-400">
                        {t('无匹配的活跃项目，将使用手动输入路径')}
                      </div>
                    ) : (
                      <div className="py-1">
                        {filtered.map((proj) => {
                          const selected = cwd.trim() === proj.path;
                          return (
                            <button
                              key={proj.path}
                              type="button"
                              role="option"
                              aria-selected={selected}
                              onMouseDown={(e) => e.preventDefault()}
                              onClick={() => {
                                setCwd(proj.path);
                                setCwdFilterActive(false);
                                setCwdDropdownOpen(false);
                              }}
                              className={`flex w-full flex-col gap-0.5 px-3 py-1.5 text-left transition-colors hover:bg-indigo-50 dark:hover:bg-indigo-950/40 ${
                                selected ? 'bg-indigo-50/70 dark:bg-indigo-950/30' : ''
                              }`}
                            >
                              {(proj.name || proj.mode) && (
                                <span className="flex items-center gap-1.5 text-xs font-medium text-slate-800 dark:text-slate-200">
                                  {proj.name && <span className="truncate">{proj.name}</span>}
                                  {proj.mode && (
                                    <span className="rounded bg-slate-100 px-1 py-0.5 font-mono text-[10px] text-slate-600 dark:bg-slate-800 dark:text-slate-300">
                                      {proj.mode}
                                    </span>
                                  )}
                                </span>
                              )}
                              <span className="truncate font-mono text-xs text-slate-600 dark:text-slate-400">
                                {proj.path}
                              </span>
                            </button>
                          );
                        })}
                      </div>
                    )}
                  </div>
                );
              })()}
            </div>
          </div>

          <div>
            <label className="mb-1.5 block text-xs font-medium text-slate-700 dark:text-slate-300">
              {t('附加 CLI 参数（空格分隔，可选）')}
            </label>
            <input
              type="text"
              value={extraArgsInput}
              onChange={(e) => setExtraArgsInput(e.target.value)}
              placeholder={t('例如：--model sonnet')}
              className="w-full rounded-lg border border-slate-200 bg-slate-50 px-3 py-2 font-mono text-sm text-slate-900 outline-none focus:border-indigo-500 focus:ring-2 focus:ring-indigo-500/20 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
            />
          </div>

          {/* Full Access Checkbox */}
          <label className="flex cursor-pointer items-start gap-2.5 rounded-xl border border-slate-200 bg-slate-50/70 p-3 transition-colors hover:bg-slate-50 dark:border-slate-800 dark:bg-slate-950/60 dark:hover:bg-slate-950">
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

          <div>
            <label className="mb-1.5 block text-xs font-medium text-slate-700 dark:text-slate-300">
              {t('首条任务提示词（可选）')}
            </label>
            <textarea
              rows={2}
              value={initialPrompt}
              onChange={(e) => setInitialPrompt(e.target.value)}
              placeholder={t('实例就绪后自动发送的初始任务指令')}
              className="w-full rounded-lg border border-slate-200 bg-slate-50 px-3 py-2 text-sm text-slate-900 outline-none focus:border-indigo-500 focus:ring-2 focus:ring-indigo-500/20 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
            />
          </div>

          <div className="flex items-center justify-end gap-2.5 pt-2">
            <button
              type="button"
              disabled={submitting}
              onClick={onClose}
              className="rounded-lg border border-slate-200 px-3.5 py-2 text-sm font-medium text-slate-600 hover:bg-slate-50 dark:border-slate-700 dark:text-slate-300 dark:hover:bg-slate-800"
            >
              {t('取消')}
            </button>
            <button
              type="submit"
              disabled={submitting || (agent !== 'omp' && profiles.length === 0) || !nameValid}
              className="inline-flex items-center gap-2 rounded-lg bg-indigo-600 px-4 py-2 text-sm font-medium text-white transition-colors hover:bg-indigo-500 disabled:opacity-60"
            >
              {submitting ? <Loader2 className="h-4 w-4 animate-spin" /> : null}
              {t('启动实例')}
            </button>
          </div>
        </form>
      </div>
    </div>
  );
}
