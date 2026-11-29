import { useCallback, useEffect, useState } from 'react';
import {
  Activity,
  Archive,
  CheckCircle2,
  Copy,
  Database,
  Globe,
  KeyRound,
  Loader2,
  LogOut,
  RefreshCw,
  RotateCcw,
  ShieldCheck,
  Terminal,
  XCircle,
} from 'lucide-react';
import { api, ApiError, getStoredToken, setStoredToken } from '../api/client';
import { useT } from '../i18n';
import { formatDateTime } from '../constants/agents';
import type { BackupRecord, OverviewResponse } from '../types/api';
import { copyTextToClipboard } from '../utils/clipboard';
import { AgentBadge } from '../components/AgentBadge';
import { AgentBrandIcon } from '../components/AgentIcons';
import { ConfirmModal } from '../components/ConfirmModal';
import { useToast } from '../components/Toast';

export interface SettingsPageProps {
  authEnabled: boolean | null;
  tokenRevision?: number;
  onOpenAuthModal: () => void;
  onRefreshHealth?: () => void;
  onTokenCleared?: () => void;
}

export function SettingsPage({
  authEnabled,
  tokenRevision = 0,
  onOpenAuthModal,
  onRefreshHealth,
  onTokenCleared,
}: SettingsPageProps) {
  const t = useT();
  const toast = useToast();
  const [overview, setOverview] = useState<OverviewResponse | null>(null);
  const [backups, setBackups] = useState<BackupRecord[]>([]);
  const [loading, setLoading] = useState(true);
  const [hasStoredToken, setHasStoredToken] = useState(() =>
    Boolean(getStoredToken()),
  );

  const [restoreTarget, setRestoreTarget] = useState<BackupRecord | null>(null);
  const [restoring, setRestoring] = useState(false);

  useEffect(() => {
    setHasStoredToken(Boolean(getStoredToken()));
  }, [tokenRevision]);

  const loadData = useCallback(async () => {
    setLoading(true);
    setHasStoredToken(Boolean(getStoredToken()));
    onRefreshHealth?.();
    try {
      const [ov, bks] = await Promise.all([api.getOverview(), api.getBackups()]);
      setOverview(ov);
      setBackups(bks);
    } catch (err) {
      const msg = err instanceof ApiError ? err.message : t('加载设置与备份列表失败');
      toast.error(t('加载失败'), msg);
    } finally {
      setLoading(false);
    }
  }, [onRefreshHealth, toast]);

  useEffect(() => {
    loadData();
  }, [loadData]);

  const handleClearBrowserToken = () => {
    setStoredToken('');
    setHasStoredToken(false);
    onTokenCleared?.();
    toast.success(
      t('已清除浏览器本地令牌'),
      authEnabled === true
        ? t('后续访问受保护接口时需重新验证访问令牌')
        : undefined,
    );
  };

  const handleCopyUrl = async (url: string) => {
    const ok = await copyTextToClipboard(url);
    if (ok) {
      toast.success(t('已复制访问地址'), url);
    } else {
      toast.error(t('复制失败'), t('请手动复制访问地址'));
    }
  };

  const handleConfirmRestore = async () => {
    if (!restoreTarget) return;
    setRestoring(true);
    try {
      const res = await api.restoreBackup(restoreTarget.id);
      toast.success(
        t('备份已回滚恢复'),
        `${res.backup.agent} · ${formatDateTime(res.backup.createdAt)}`,
      );
      setRestoreTarget(null);
      await loadData();
    } catch (err) {
      const msg = err instanceof ApiError ? err.message : t('回滚备份失败');
      toast.error(t('回滚失败'), msg);
    } finally {
      setRestoring(false);
    }
  };

  return (
    <div className="space-y-6">
      {/* Header */}
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h1 className="text-xl font-semibold tracking-tight text-slate-900 dark:text-slate-100">
            {t('备份与设置')}
          </h1>
          <p className="mt-1 text-sm text-slate-500 dark:text-slate-400">
            {t('查看本机数据目录、herdr-core Socket 诊断、CLI 路径与历史鉴权配置回滚')}
          </p>
        </div>

        <button
          type="button"
          onClick={loadData}
          disabled={loading}
          className="inline-flex items-center gap-2 rounded-lg border border-sky-200/80 bg-white/80 px-3.5 py-2 text-sm font-medium text-slate-700 shadow-sm shadow-sky-900/[0.04] backdrop-blur-sm transition-colors hover:bg-white disabled:opacity-50 dark:border-slate-800 dark:bg-slate-900 dark:text-slate-200 dark:shadow-none dark:hover:bg-slate-800"
        >
          <RefreshCw className={`h-4 w-4 ${loading ? 'animate-spin' : ''}`} />
          {t('刷新诊断')}
        </button>
      </div>

      {/* System Diagnostics Grid */}
      <div className="grid grid-cols-1 gap-4 lg:grid-cols-2">
        {/* Data dir & herdr socket */}
        <div className="rounded-2xl border border-sky-200/70 bg-white/85 p-5 shadow-sm shadow-sky-900/[0.04] backdrop-blur-md dark:border-slate-800 dark:bg-slate-900/80">
          <div className="flex items-center gap-2 text-sm font-semibold text-slate-900 dark:text-slate-100">
            <Database className="h-4 w-4 text-indigo-500" />
            {t('运行环境与 herdr-core 诊断')}
          </div>

          <div className="mt-4 space-y-3 text-xs">
            <div className="rounded-xl border border-sky-200/60 bg-sky-50/55 p-3 dark:border-slate-800 dark:bg-slate-950/70">
              <div className="text-slate-600 dark:text-slate-400">{t('数据目录 (dataDir)')}</div>
              <div className="mt-1 break-all font-mono text-slate-800 dark:text-slate-200">
                {overview?.dataDir || '—'}
              </div>
            </div>

            <div className="rounded-xl border border-sky-200/60 bg-sky-50/55 p-3 dark:border-slate-800 dark:bg-slate-950/70">
              <div className="flex items-center justify-between">
                <span className="text-slate-600 dark:text-slate-400">
                  {t('herdr-core Socket 路径')}
                </span>
                <span
                  className={`inline-flex items-center gap-1 font-medium ${
                    overview?.herdr.connected
                      ? 'text-emerald-600 dark:text-emerald-400'
                      : 'text-rose-500'
                  }`}
                >
                  <Activity className="h-3.5 w-3.5" />
                  {overview?.herdr.connected ? t('已连接') : t('未连接')}
                </span>
              </div>
              <div className="mt-1 break-all font-mono text-slate-800 dark:text-slate-200">
                {overview?.herdr.socketPath || '—'}
              </div>
              {overview?.herdr.message ? (
                <p className="mt-1.5 text-[11px] text-slate-600 dark:text-slate-400">
                  {overview.herdr.message}
                </p>
              ) : null}
            </div>

            {/* LAN Access & IP Allowlist */}
            <div className="rounded-xl border border-sky-200/60 bg-sky-50/55 p-3 dark:border-slate-800 dark:bg-slate-950/70">
              <div className="flex items-center justify-between gap-2">
                <span className="inline-flex items-center gap-1.5 text-slate-600 dark:text-slate-400">
                  <Globe className="h-3.5 w-3.5 text-indigo-500" />
                  <span>{t('局域网访问与 IP 白名单')}</span>
                </span>
                <span className="font-mono text-[11px] text-slate-700 dark:text-slate-300">
                  {overview?.network
                    ? `${overview.network.bindHost}:${overview.network.port}`
                    : '—'}
                </span>
              </div>

              {overview?.network?.accessUrls?.length ? (
                <div className="mt-2 space-y-1.5">
                  <div className="text-[11px] text-slate-600 dark:text-slate-400">
                    {t('可访问 URL')}
                  </div>
                  <div className="space-y-1">
                    {overview.network.accessUrls.map((url) => (
                      <div
                        key={url}
                        className="flex items-center justify-between gap-2 rounded-lg border border-sky-200/70 bg-white/85 px-2.5 py-1 dark:border-slate-800 dark:bg-slate-900"
                      >
                        <span className="truncate font-mono text-[11px] text-slate-800 dark:text-slate-200">
                          {url}
                        </span>
                        <button
                          type="button"
                          onClick={() => handleCopyUrl(url)}
                          title={t('复制地址')}
                          className="inline-flex shrink-0 items-center gap-1 rounded px-1.5 py-0.5 text-[11px] font-medium text-indigo-600 transition-colors hover:bg-indigo-50 dark:text-indigo-400 dark:hover:bg-indigo-500/10"
                        >
                          <Copy className="h-3 w-3" />
                          {t('复制')}
                        </button>
                      </div>
                    ))}
                  </div>
                </div>
              ) : null}

              <div className="mt-2.5">
                <div className="text-[11px] text-slate-600 dark:text-slate-400">
                  {t('允许网段 (CIDR)')}
                </div>
                <div className="mt-1 flex flex-wrap gap-1.5">
                  {overview?.network?.allowedCidrs?.length ? (
                    overview.network.allowedCidrs.map((cidr) => (
                      <span
                        key={cidr}
                        className="rounded-md border border-emerald-500/20 bg-emerald-500/10 px-2 py-0.5 font-mono text-[11px] text-emerald-700 dark:text-emerald-300"
                      >
                        {cidr}
                      </span>
                    ))
                  ) : (
                    <span className="font-mono text-[11px] text-slate-400">—</span>
                  )}
                </div>
              </div>
            </div>

            {/* Access Token Status Card */}
            <div className="rounded-xl border border-sky-200/60 bg-sky-50/55 p-3 dark:border-slate-800 dark:bg-slate-950/70">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <span className="inline-flex items-center gap-1.5 font-medium text-slate-700 dark:text-slate-300">
                  <KeyRound className="h-3.5 w-3.5 text-indigo-500" />
                  <span>{t('访问控制模式')}</span>
                </span>

                {authEnabled === true ? (
                  <span className="inline-flex items-center gap-1 rounded-full border border-emerald-500/25 bg-emerald-500/10 px-2 py-0.5 text-[11px] font-medium text-emerald-700 dark:text-emerald-300">
                    <ShieldCheck className="h-3 w-3" />
                    {t('已启用可选令牌（--token）')}
                  </span>
                ) : authEnabled === false ? (
                  <span className="inline-flex items-center gap-1 rounded-full border border-sky-500/25 bg-sky-500/10 px-2 py-0.5 text-[11px] font-medium text-sky-700 dark:text-sky-300">
                    <ShieldCheck className="h-3 w-3" />
                    {t('局域网白名单直连（免令牌）')}
                  </span>
                ) : (
                  <span className="inline-flex items-center gap-1 rounded-full border border-slate-300/60 bg-slate-200/50 px-2 py-0.5 text-[11px] font-medium text-slate-600 dark:border-slate-700 dark:bg-slate-800 dark:text-slate-400">
                    {t('状态检测中')}
                  </span>
                )}
              </div>

              {authEnabled === true ? (
                <>
                  <div className="mt-2.5 flex items-center justify-between gap-2 rounded-lg border border-sky-200/70 bg-white/85 px-2.5 py-2 dark:border-slate-800 dark:bg-slate-900">
                    <span className="text-[11px] text-slate-600 dark:text-slate-400">
                      {t('浏览器本地令牌状态')}
                    </span>
                    {hasStoredToken ? (
                      <span className="inline-flex items-center gap-1 rounded-md bg-emerald-500/10 px-2 py-0.5 text-[11px] font-medium text-emerald-700 dark:text-emerald-300">
                        <CheckCircle2 className="h-3 w-3" />
                        {t('已保存（受保护隐藏）')}
                      </span>
                    ) : (
                      <span className="inline-flex items-center gap-1 rounded-md bg-slate-500/10 px-2 py-0.5 text-[11px] font-medium text-slate-600 dark:text-slate-400">
                        {t('未保存')}
                      </span>
                    )}
                  </div>

                  <div className="mt-3 flex flex-wrap items-center gap-2">
                    <button
                      type="button"
                      onClick={onOpenAuthModal}
                      className="inline-flex items-center gap-1.5 rounded-lg bg-indigo-600 px-3 py-1.5 text-xs font-medium text-white transition-colors hover:bg-indigo-500"
                    >
                      <KeyRound className="h-3.5 w-3.5" />
                      {t('配置 / 更换访问令牌')}
                    </button>
                    <button
                      type="button"
                      disabled={!hasStoredToken}
                      onClick={handleClearBrowserToken}
                      className="inline-flex items-center gap-1.5 rounded-lg border border-sky-200/80 bg-white/90 px-3 py-1.5 text-xs font-medium text-slate-700 transition-colors hover:border-rose-300 hover:bg-rose-50 hover:text-rose-600 disabled:cursor-not-allowed disabled:opacity-50 dark:border-slate-700 dark:bg-slate-900 dark:text-slate-300 dark:hover:border-rose-500/40 dark:hover:bg-rose-500/10 dark:hover:text-rose-400"
                    >
                      <LogOut className="h-3.5 w-3.5" />
                      {t('清除浏览器令牌')}
                    </button>
                  </div>
                </>
              ) : (
                <div className="mt-2.5 space-y-2">
                  <p className="text-[11px] leading-relaxed text-slate-600 dark:text-slate-400">
                    {t('当前默认不要求 Bearer Token，仅通过上方来源 IP CIDR 白名单保护（便于日常直连及后续作为页面组件并入')}{' '}
                    <code className="rounded bg-sky-100/80 px-1 py-0.5 font-mono text-[10px] text-slate-700 dark:bg-slate-800 dark:text-slate-300">
                      multi_cli
                    </code>
                    {t('）。如需开启访问令牌，可在启动时传入')}{' '}
                    <code className="rounded bg-sky-100/80 px-1 py-0.5 font-mono text-[10px] text-slate-700 dark:bg-slate-800 dark:text-slate-300">
                      --token
                    </code>
                    {t('。')}
                  </p>
                  {hasStoredToken ? (
                    <button
                      type="button"
                      onClick={handleClearBrowserToken}
                      className="inline-flex items-center gap-1.5 rounded-lg border border-sky-200/80 bg-white/90 px-2.5 py-1 text-[11px] font-medium text-slate-700 transition-colors hover:border-rose-300 hover:bg-rose-50 hover:text-rose-600 dark:border-slate-700 dark:bg-slate-900 dark:text-slate-300 dark:hover:border-rose-500/40 dark:hover:bg-rose-500/10 dark:hover:text-rose-400"
                    >
                      <LogOut className="h-3 w-3" />
                      {t('清除浏览器旧令牌缓存')}
                    </button>
                  ) : null}
                </div>
              )}
            </div>
          </div>
        </div>

        {/* CLI Detection Grid */}
        <div className="rounded-2xl border border-sky-200/70 bg-white/85 p-5 shadow-sm shadow-sky-900/[0.04] backdrop-blur-md dark:border-slate-800 dark:bg-slate-900/80">
          <div className="flex items-center justify-between gap-2">
            <div className="flex items-center gap-2 text-sm font-semibold text-slate-900 dark:text-slate-100">
              <Terminal className="h-4 w-4 text-emerald-500" />
              {t('本机 CLI 可执行文件检测')}
            </div>
            {overview?.clis?.length ? (
              <span className="font-mono text-[11px] text-slate-500 dark:text-slate-400">
                {t('{ready}/{total} 就绪', {
                  ready: overview.clis.filter((c) => c.installed).length,
                  total: overview.clis.length,
                })}
              </span>
            ) : null}
          </div>

          <div className="mt-4">
            {loading && !overview ? (
              <div className="flex items-center justify-center rounded-xl border border-sky-200/60 bg-sky-50/55 py-10 text-xs text-slate-500 dark:border-slate-800 dark:bg-slate-950/70 dark:text-slate-400">
                <Loader2 className="mr-2 h-4 w-4 animate-spin" />
                {t('检测中...')}
              </div>
            ) : overview?.clis?.length ? (
              <div className="grid grid-cols-1 gap-2 sm:grid-cols-2">
                {overview.clis.map((cli) => (
                  <div
                    key={cli.binary}
                    className="flex items-center justify-between gap-2 rounded-xl border border-sky-200/60 bg-sky-50/55 px-3 py-2.5 text-xs dark:border-slate-800 dark:bg-slate-950/70"
                  >
                    <div className="min-w-0">
                      <div className="flex items-center gap-1.5">
                        <AgentBrandIcon agent={cli.name} size={15} />
                        <span className="truncate font-medium text-slate-800 dark:text-slate-200">
                          {cli.name}
                        </span>
                        <code className="rounded bg-sky-100/80 px-1.5 py-0.5 font-mono text-[10px] text-slate-700 dark:bg-slate-800 dark:text-slate-300">
                          {cli.binary}
                        </code>
                      </div>
                      <div
                        className="mt-1 truncate font-mono text-[10px] text-slate-600 dark:text-slate-400"
                        title={cli.path || t('未在 PATH 中找到')}
                      >
                        {cli.path || t('未在 PATH 中找到')}
                      </div>
                    </div>

                    {cli.installed ? (
                      <span className="inline-flex shrink-0 items-center gap-1 rounded-full bg-emerald-500/10 px-2 py-0.5 text-[11px] font-medium text-emerald-600 dark:text-emerald-400">
                        <CheckCircle2 className="h-3 w-3" />
                        {t('就绪')}
                      </span>
                    ) : (
                      <span className="inline-flex shrink-0 items-center gap-1 rounded-full bg-rose-500/10 px-2 py-0.5 text-[11px] font-medium text-rose-500">
                        <XCircle className="h-3 w-3" />
                        {t('缺失')}
                      </span>
                    )}
                  </div>
                ))}
              </div>
            ) : (
              <div className="rounded-xl border border-sky-200/60 bg-sky-50/55 py-10 text-center text-xs text-slate-500 dark:border-slate-800 dark:bg-slate-950/70 dark:text-slate-400">
                {t('暂无 CLI 检测数据')}
              </div>
            )}
          </div>
        </div>
      </div>

      {/* Backups Table */}
      <div className="rounded-2xl border border-sky-200/70 bg-white/85 shadow-sm shadow-sky-900/[0.04] backdrop-blur-md dark:border-slate-800 dark:bg-slate-900/80">
        <div className="flex items-center justify-between border-b border-sky-200/70 px-5 py-4 dark:border-slate-800">
          <div className="flex items-center gap-2">
            <Archive className="h-4 w-4 text-indigo-500" />
            <h2 className="text-sm font-semibold text-slate-900 dark:text-slate-100">
              {t('默认配置切换自动备份记录')}
            </h2>
          </div>
          <span className="font-mono text-xs text-slate-500 dark:text-slate-400">
            {t('共 {count} 条', { count: backups.length })}
          </span>
        </div>

        {loading && backups.length === 0 ? (
          <div className="flex items-center justify-center py-12 text-sm text-slate-500 dark:text-slate-400">
            <Loader2 className="mr-2 h-4 w-4 animate-spin" />
            {t('加载备份记录...')}
          </div>
        ) : backups.length === 0 ? (
          <div className="px-6 py-12 text-center text-xs text-slate-600 dark:text-slate-400">
            {t('暂无备份记录。每次在「鉴权管理」切换系统默认鉴权时，都会自动在此生成可回滚备份。')}
          </div>
        ) : (
          <div className="overflow-x-auto">
            <table className="w-full text-left text-xs">
              <thead className="border-b border-sky-200/70 bg-sky-50/65 text-slate-600 dark:border-slate-800 dark:bg-slate-950/60 dark:text-slate-400">
                <tr>
                  <th className="px-5 py-3 font-medium">{t('备份时间')}</th>
                  <th className="px-4 py-3 font-medium">{t('平台')}</th>
                  <th className="px-4 py-3 font-medium">{t('触发原因')}</th>
                  <th className="px-4 py-3 font-medium">{t('包含文件')}</th>
                  <th className="px-5 py-3 text-right font-medium">{t('操作')}</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-sky-100/90 dark:divide-slate-800/80">
                {backups.map((b) => (
                  <tr
                    key={b.id}
                    className="transition-colors hover:bg-sky-50/55 dark:hover:bg-slate-800/40"
                  >
                    <td className="whitespace-nowrap px-5 py-3.5 font-mono text-slate-700 dark:text-slate-300">
                      {formatDateTime(b.createdAt)}
                    </td>
                    <td className="whitespace-nowrap px-4 py-3.5">
                      <AgentBadge agent={b.agent} />
                    </td>
                    <td className="px-4 py-3.5 text-slate-700 dark:text-slate-300">
                      <div>{b.reason}</div>
                      <div className="mt-0.5 max-w-xs truncate font-mono text-[10px] text-slate-500 dark:text-slate-400">
                        {b.backupDir}
                      </div>
                    </td>
                    <td className="px-4 py-3.5">
                      <span className="font-mono text-slate-700 dark:text-slate-300">
                        {t('{count} 个文件', { count: b.files.length })}
                      </span>
                      {b.files.length > 0 ? (
                        <div className="mt-0.5 max-w-xs truncate font-mono text-[10px] text-slate-500 dark:text-slate-400">
                          {b.files.join(', ')}
                        </div>
                      ) : null}
                    </td>
                    <td className="whitespace-nowrap px-5 py-3.5 text-right">
                      <button
                        type="button"
                        onClick={() => setRestoreTarget(b)}
                        className="inline-flex items-center gap-1.5 rounded-lg border border-sky-200/80 bg-white/85 px-2.5 py-1.5 text-xs font-medium text-slate-700 transition-colors hover:border-amber-500/40 hover:bg-amber-500/10 hover:text-amber-700 dark:border-slate-700 dark:bg-slate-800 dark:text-slate-200 dark:hover:text-amber-300"
                      >
                        <RotateCcw className="h-3.5 w-3.5" />
                        {t('回滚恢复')}
                      </button>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
      </div>

      <ConfirmModal
        open={Boolean(restoreTarget)}
        title={t('确认回滚到此备份快照？')}
        description={t('将把 {agent} 的系统默认配置文件恢复至 {time} 的备份状态（共 {count} 个文件）。', {
          agent: restoreTarget?.agent ?? '',
          time: formatDateTime(restoreTarget?.createdAt),
          count: restoreTarget?.files.length ?? 0,
        })}
        confirmLabel={t('确认回滚恢复')}
        danger={false}
        loading={restoring}
        onConfirm={handleConfirmRestore}
        onCancel={() => setRestoreTarget(null)}
      />
    </div>
  );
}
