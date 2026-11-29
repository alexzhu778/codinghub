import { useCallback, useEffect, useState } from 'react';
import {
  CheckCircle2,
  Copy,
  ExternalLink,
  GitBranch,
  KeyRound,
  Loader2,
  PencilLine,
  Plus,
  RefreshCw,
  ShieldCheck,
  Trash2,
  TriangleAlert,
  X,
} from 'lucide-react';
import { api, ApiError } from '../api/client';
import { useT } from '../i18n';
import { formatDateTime } from '../constants/agents';
import type {
  GitHubAccountSummary,
  GitHubDeviceStartResponse,
} from '../types/api';
import { copyTextToClipboard } from '../utils/clipboard';
import { ConfirmModal } from '../components/ConfirmModal';
import { useToast } from '../components/Toast';

// 065/S3（I-048）：独立非 Agent「GitHub 鉴权」页 —— 仅服务宿主机 git push / 建仓 /
// 多 GitHub 账号切换。物理隔离红线：GitHub 账号不是 AI Agent（绝不进入 AgentKind /
// AGENT_ORDER / profiles / instances / 多开或换 Agent 列表），与 Copilot OAuth 物理分离。

type AddModalTab = 'device' | 'pat';

interface BusyAction {
  id: string;
  action: 'activate' | 'verify';
}

function authKindBadge(authKind: string): { label: string; cls: string } {
  if (authKind === 'device_flow') {
    return {
      label: 'Device Flow',
      cls: 'border-indigo-500/25 bg-indigo-500/10 text-indigo-700 dark:text-indigo-300',
    };
  }
  if (authKind === 'pat') {
    return {
      label: 'PAT',
      cls: 'border-sky-500/25 bg-sky-500/10 text-sky-700 dark:text-sky-300',
    };
  }
  return {
    label: authKind,
    cls: 'border-slate-400/30 bg-slate-400/10 text-slate-600 dark:text-slate-300',
  };
}

export function GitHubAccountsPage() {
  const t = useT();
  const toast = useToast();
  const [accounts, setAccounts] = useState<GitHubAccountSummary[]>([]);
  const [loading, setLoading] = useState(true);

  // 新增弹窗（双标签：浏览器设备码登录 / 粘贴 PAT 令牌）
  const [addModalOpen, setAddModalOpen] = useState(false);
  const [addTab, setAddTab] = useState<AddModalTab>('device');
  const [addLabel, setAddLabel] = useState('');
  const [addPatToken, setAddPatToken] = useState('');
  const [addGitUserName, setAddGitUserName] = useState('');
  const [addGitUserEmail, setAddGitUserEmail] = useState('');
  const [addError, setAddError] = useState<string | null>(null);
  const [creating, setCreating] = useState(false);

  // 设备码授权等待态（受控递归 setTimeout 轮询：弹窗关闭 / 组件卸载立即清理，零 setInterval）
  const [deviceSession, setDeviceSession] =
    useState<GitHubDeviceStartResponse | null>(null);
  const [deviceError, setDeviceError] = useState<string | null>(null);
  const [copiedUserCode, setCopiedUserCode] = useState(false);

  // Git 署名编辑
  const [editing, setEditing] = useState<GitHubAccountSummary | null>(null);
  const [editGitUserName, setEditGitUserName] = useState('');
  const [editGitUserEmail, setEditGitUserEmail] = useState('');
  const [savingSignature, setSavingSignature] = useState(false);

  // 删除确认 + 卡片级操作（启用 / 验证权限）
  const [deleteTarget, setDeleteTarget] = useState<GitHubAccountSummary | null>(
    null,
  );
  const [deleting, setDeleting] = useState(false);
  const [busy, setBusy] = useState<BusyAction | null>(null);

  const loadAccounts = useCallback(async () => {
    setLoading(true);
    try {
      const rows = await api.listGitHubAccounts();
      setAccounts(rows);
    } catch (err) {
      const msg = err instanceof ApiError
        ? err.message
        : t('加载 GitHub 账号列表失败');
      toast.error(t('加载失败'), msg);
    } finally {
      setLoading(false);
    }
  }, [toast]);

  useEffect(() => {
    void loadAccounts();
  }, [loadAccounts]);

  // 设备码授权轮询：受控递归 window.setTimeout（按后端 interval 秒），弹窗关闭或组件
  // 卸载时 effect cleanup 立即 clearTimeout —— 严禁 setInterval（契约红线）。
  useEffect(() => {
    if (!deviceSession) return;
    let cancelled = false;
    let timer: number | null = null;
    const intervalMs = Math.max(1, deviceSession.interval) * 1000;
    const poll = async () => {
      try {
        const status = await api.getGitHubDeviceFlowStatus(
          deviceSession.sessionId,
        );
        if (cancelled) return;
        if (status.status === 'completed') {
          setDeviceSession(null);
          setAddModalOpen(false);
          resetAddForm();
          toast.success(
            t('GitHub 账号授权成功'),
            status.account
              ? t('@{login} 已入库（{count} 项权限）', {
                  login: status.account.login,
                  count: status.account.scopes.length,
                })
              : undefined,
          );
          void loadAccounts();
          return;
        }
        if (status.status === 'expired' || status.status === 'failed') {
          // C051-2a：置 deviceSession = null 后渲染切回表单分支（仅渲染 addError），
          // 错误必须写入 addError 才能在回表单后可见；deviceError 同步清空防死状态残留。
          setAddError(
            status.error ??
              (status.status === 'expired'
                ? t('设备码已过期，请关闭后重新发起授权')
                : t('GitHub 授权被拒绝或失败，请重试')),
          );
          setDeviceError(null);
          setDeviceSession(null);
          return;
        }
        // pending：按 interval 续期下一轮（受控递归 setTimeout）
        timer = window.setTimeout(() => {
          void poll();
        }, intervalMs);
      } catch (err) {
        if (cancelled) return;
        // C051-2a：同上——回表单分支后仅 addError 可见，异常原因必须落在表单错误横幅。
        setAddError(
          err instanceof ApiError ? err.message : t('轮询设备码授权状态失败'),
        );
        setDeviceError(null);
        setDeviceSession(null);
      }
    };
    timer = window.setTimeout(() => {
      void poll();
    }, intervalMs);
    return () => {
      cancelled = true;
      if (timer !== null) {
        window.clearTimeout(timer);
      }
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [deviceSession, toast, loadAccounts]);

  const resetAddForm = useCallback(() => {
    setAddTab('device');
    setAddLabel('');
    setAddPatToken('');
    setAddGitUserName('');
    setAddGitUserEmail('');
    setAddError(null);
    setDeviceSession(null);
    setDeviceError(null);
    setCreating(false);
  }, []);

  const closeAddModal = useCallback(() => {
    // 弹窗关闭即中止等待中的设备码会话（后端取消 + 前端 cleanup clearTimeout）
    if (deviceSession) {
      void api
        .cancelGitHubDeviceFlow(deviceSession.sessionId)
        .catch(() => {
          // 会话由后端过期自清理；取消失败静默
        });
    }
    setAddModalOpen(false);
    resetAddForm();
  }, [deviceSession, resetAddForm]);

  const openAddModal = useCallback(() => {
    resetAddForm();
    setAddModalOpen(true);
  }, [resetAddForm]);

  const handleStartDeviceFlow = async () => {
    const label = addLabel.trim();
    if (!label) {
      setAddError(t('请填写账号备注名'));
      return;
    }
    setAddError(null);
    setCreating(true);
    try {
      const session = await api.startGitHubDeviceFlow({
        label,
        gitUserName: addGitUserName.trim() || undefined,
        gitUserEmail: addGitUserEmail.trim() || undefined,
      });
      setDeviceSession(session);
    } catch (err) {
      setAddError(
        err instanceof ApiError ? err.message : t('启动设备码授权失败'),
      );
    } finally {
      setCreating(false);
    }
  };

  const handleCreatePat = async () => {
    const label = addLabel.trim();
    const token = addPatToken.trim();
    if (!label) {
      setAddError(t('请填写账号备注名'));
      return;
    }
    if (!token) {
      setAddError(t('请粘贴 GitHub PAT 令牌（Classic / Fine-grained）'));
      return;
    }
    setAddError(null);
    setCreating(true);
    try {
      const account = await api.createGitHubAccount({
        label,
        token,
        gitUserName: addGitUserName.trim() || undefined,
        gitUserEmail: addGitUserEmail.trim() || undefined,
      });
      toast.success(
        t('GitHub 账号已录入'),
        t('@{login}（{count} 项权限）', { login: account.login, count: account.scopes.length }),
      );
      setAddModalOpen(false);
      resetAddForm();
      await loadAccounts();
    } catch (err) {
      setAddError(
        err instanceof ApiError
          ? err.message
          : t('PAT 验活失败，请检查令牌后重试'),
      );
    } finally {
      setCreating(false);
    }
  };

  const handleCopyUserCode = async (userCode: string) => {
    const ok = await copyTextToClipboard(userCode);
    if (ok) {
      setCopiedUserCode(true);
      window.setTimeout(() => {
        setCopiedUserCode(false);
      }, 2000);
      toast.success(t('设备验证码已复制'), t('请粘贴到 GitHub 授权页'));
    } else {
      toast.error(t('复制失败'), t('请手动选中验证码复制'));
    }
  };

  const handleActivate = async (account: GitHubAccountSummary) => {
    setBusy({ id: account.id, action: 'activate' });
    try {
      await api.activateGitHubAccount(account.id);
      toast.success(
        t('已启用为默认 GitHub 账号'),
        t('@{login}（宿主机 git 凭据已更新）', { login: account.login }),
      );
      await loadAccounts();
    } catch (err) {
      toast.error(
        t('启用失败'),
        err instanceof ApiError ? err.message : t('激活 GitHub 账号失败'),
      );
    } finally {
      setBusy(null);
    }
  };

  const handleVerify = async (account: GitHubAccountSummary) => {
    setBusy({ id: account.id, action: 'verify' });
    try {
      const refreshed = await api.verifyGitHubAccount(account.id);
      if (refreshed.lastError) {
        // C051-2b：后端验活失败时返回 HTTP 200 但已落库 lastError（api/github.rs），
        // 绝不误报绿色「验证通过」——以 lastError 弹错误 Toast。
        toast.error('验证失败', refreshed.lastError);
      } else {
        // 069/S2：标题保持原中文串字面量（065 C051-2b 测试锚点），英文态由 Toast 显示点 t() 翻译
        toast.success(
          '验证通过',
          t('@{login}（{count} 项权限 · {hint}）', {
            login: refreshed.login,
            count: refreshed.scopes.length,
            hint: refreshed.tokenHint,
          }),
        );
      }
      await loadAccounts();
    } catch (err) {
      toast.error(
        t('验证失败'),
        err instanceof ApiError ? err.message : t('GitHub 令牌验活失败'),
      );
      await loadAccounts();
    } finally {
      setBusy(null);
    }
  };

  const handleDelete = async () => {
    if (!deleteTarget) return;
    setDeleting(true);
    try {
      await api.deleteGitHubAccount(deleteTarget.id);
      toast.success(
        t('GitHub 账号已删除'),
        deleteTarget.isActive
          ? t('宿主机 git-credentials 残留凭据已一并清除')
          : undefined,
      );
      setDeleteTarget(null);
      await loadAccounts();
    } catch (err) {
      toast.error(
        t('删除失败'),
        err instanceof ApiError ? err.message : t('删除 GitHub 账号失败'),
      );
    } finally {
      setDeleting(false);
    }
  };

  const openSignatureModal = (account: GitHubAccountSummary) => {
    setEditing(account);
    setEditGitUserName(account.gitUserName ?? '');
    setEditGitUserEmail(account.gitUserEmail ?? '');
  };

  const handleSaveSignature = async () => {
    if (!editing) return;
    setSavingSignature(true);
    try {
      await api.updateGitHubAccount(editing.id, {
        gitUserName: editGitUserName.trim(),
        gitUserEmail: editGitUserEmail.trim(),
      });
      toast.success(t('Git 署名已更新'), t('@{login}', { login: editing.login }));
      setEditing(null);
      await loadAccounts();
    } catch (err) {
      toast.error(
        t('更新失败'),
        err instanceof ApiError ? err.message : t('更新 Git 署名失败'),
      );
    } finally {
      setSavingSignature(false);
    }
  };

  return (
    <div className="space-y-5">
      {/* 页头 + 非 Agent 隔离徽章 */}
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <div className="flex items-center gap-2.5">
            <h1 className="text-xl font-semibold tracking-tight text-slate-900 dark:text-slate-100">
              {t('GitHub 鉴权')}
            </h1>
            <span className="inline-flex items-center gap-1 rounded-full border border-emerald-500/25 bg-emerald-500/10 px-2 py-0.5 text-[11px] font-medium text-emerald-700 dark:text-emerald-300">
              <ShieldCheck className="h-3 w-3" />
              {t('非 Agent · 与 Copilot 独立')}
            </span>
          </div>
          <p className="mt-1 text-sm text-slate-500 dark:text-slate-400">
            {t('管理 GitHub 账号（PAT / Device Flow）与宿主机 Git 凭据切换')}
          </p>
        </div>

        <div className="flex items-center gap-2">
          <button
            type="button"
            onClick={() => void loadAccounts()}
            disabled={loading}
            className="inline-flex items-center gap-2 rounded-lg border border-sky-200/80 bg-white/80 px-3.5 py-2 text-sm font-medium text-slate-700 shadow-sm shadow-sky-900/[0.04] backdrop-blur-sm transition-colors hover:bg-white disabled:opacity-50 dark:border-slate-800 dark:bg-slate-900 dark:text-slate-200 dark:shadow-none dark:hover:bg-slate-800"
          >
            <RefreshCw className={`h-4 w-4 ${loading ? 'animate-spin' : ''}`} />
            {t('刷新列表')}
          </button>
          <button
            type="button"
            onClick={openAddModal}
            className="inline-flex items-center gap-2 rounded-lg bg-indigo-600 px-3.5 py-2 text-sm font-medium text-white transition-colors hover:bg-indigo-500"
          >
            <Plus className="h-4 w-4" />
            {t('新增 GitHub 账号')}
          </button>
        </div>
      </div>

      {/* 独立非 Agent 说明横幅 */}
      <div className="flex items-start gap-3 rounded-xl border border-indigo-300/50 bg-indigo-50/70 p-4 dark:border-indigo-500/20 dark:bg-indigo-500/[0.07]">
        <GitBranch className="mt-0.5 h-5 w-5 shrink-0 text-indigo-500" />
        <p className="text-sm leading-relaxed text-indigo-900 dark:text-indigo-200">
          {t('独立非 Agent 工具鉴权——仅用于宿主机')}{' '}
          <code className="rounded bg-indigo-500/10 px-1 font-mono text-[12px]">git push</code>{' '}
          {t('/ 仓库管理与多 GitHub 账号切换，与 Copilot AI Agent 完全物理隔离，绝不出现在多开或换 Agent 列表中。')}
        </p>
      </div>

      {/* 账号卡片网格 */}
      {loading && accounts.length === 0 ? (
        <div className="flex items-center justify-center gap-2 rounded-xl border border-sky-200/70 bg-white/85 py-14 text-sm text-slate-500 dark:border-slate-800 dark:bg-slate-900/80 dark:text-slate-400">
          <Loader2 className="h-4 w-4 animate-spin" />
          {t('正在加载 GitHub 账号列表……')}
        </div>
      ) : accounts.length === 0 ? (
        <div className="flex flex-col items-center gap-3 rounded-xl border border-dashed border-sky-300/70 bg-white/60 py-14 dark:border-slate-700 dark:bg-slate-900/50">
          <GitBranch className="h-8 w-8 text-slate-400 dark:text-slate-600" />
          <p className="text-sm text-slate-500 dark:text-slate-400">
            {t('尚未录入任何 GitHub 账号')}
          </p>
          <button
            type="button"
            onClick={openAddModal}
            className="inline-flex items-center gap-1.5 rounded-lg bg-indigo-600 px-3 py-1.5 text-xs font-medium text-white transition-colors hover:bg-indigo-500"
          >
            <Plus className="h-3.5 w-3.5" />
            {t('新增 GitHub 账号')}
          </button>
        </div>
      ) : (
        <div className="grid grid-cols-1 gap-4 lg:grid-cols-2">
          {accounts.map((account) => {
            const badge = authKindBadge(account.authKind);
            const activating =
              busy?.id === account.id && busy.action === 'activate';
            const verifying =
              busy?.id === account.id && busy.action === 'verify';
            return (
              <div
                key={account.id}
                className="rounded-2xl border border-sky-200/70 bg-white/85 p-4 shadow-sm shadow-sky-900/[0.04] backdrop-blur-md dark:border-slate-800 dark:bg-slate-900/80"
              >
                {/* 卡片头：label + @login + 使用中绿标 */}
                <div className="flex items-start justify-between gap-2">
                  <div className="min-w-0">
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="truncate text-sm font-semibold text-slate-900 dark:text-slate-100">
                        {account.label}
                      </span>
                      <span
                        className={`inline-flex shrink-0 items-center gap-0.5 rounded-md border px-1.5 py-0.5 font-mono text-[11px] ${badge.cls}`}
                      >
                        <KeyRound className="h-3 w-3" />
                        {badge.label}
                      </span>
                      {account.isActive ? (
                        <span className="inline-flex shrink-0 items-center gap-1 rounded-full border border-emerald-500/25 bg-emerald-500/10 px-2 py-0.5 text-[11px] font-medium text-emerald-700 dark:text-emerald-300">
                          <CheckCircle2 className="h-3 w-3" />
                          {t('使用中')}
                        </span>
                      ) : null}
                    </div>
                    <div className="mt-1 truncate font-mono text-xs text-slate-600 dark:text-slate-400">
                      @{account.login}
                      {account.displayName ? ` · ${account.displayName}` : ''}
                    </div>
                  </div>
                  <span className="shrink-0 rounded-md bg-slate-500/10 px-1.5 py-0.5 font-mono text-[11px] text-slate-500 dark:text-slate-400">
                    {account.tokenHint}
                  </span>
                </div>

                {/* 权限 scopes */}
                <div className="mt-3">
                  <div className="text-[11px] text-slate-500 dark:text-slate-400">
                    {t('权限 scopes')}
                  </div>
                  <div className="mt-1 flex flex-wrap gap-1.5">
                    {account.scopes.length ? (
                      account.scopes.map((scope) => (
                        <span
                          key={scope}
                          className="rounded-md border border-emerald-500/20 bg-emerald-500/10 px-2 py-0.5 font-mono text-[11px] text-emerald-700 dark:text-emerald-300"
                        >
                          {scope}
                        </span>
                      ))
                    ) : (
                      <span className="font-mono text-[11px] text-slate-400">
                        —
                      </span>
                    )}
                  </div>
                </div>

                {/* Git 署名 */}
                <div className="mt-3 grid grid-cols-1 gap-1.5 text-[11px] sm:grid-cols-2">
                  <div className="rounded-lg border border-sky-200/60 bg-sky-50/55 px-2.5 py-1.5 dark:border-slate-800 dark:bg-slate-950/70">
                    <span className="text-slate-500 dark:text-slate-400">
                      git user.name
                    </span>
                    <div className="truncate font-mono text-slate-800 dark:text-slate-200">
                      {account.gitUserName || t('未配置')}
                    </div>
                  </div>
                  <div className="rounded-lg border border-sky-200/60 bg-sky-50/55 px-2.5 py-1.5 dark:border-slate-800 dark:bg-slate-950/70">
                    <span className="text-slate-500 dark:text-slate-400">
                      git user.email
                    </span>
                    <div className="truncate font-mono text-slate-800 dark:text-slate-200">
                      {account.gitUserEmail || t('未配置')}
                    </div>
                  </div>
                </div>

                <div className="mt-2 text-[11px] text-slate-400 dark:text-slate-500">
                  {t('录入于 {created} · 上次验活 {verified}', {
                    created: formatDateTime(account.createdAt),
                    verified: formatDateTime(account.lastVerifiedAt),
                  })}
                </div>
                {account.lastError ? (
                  <div className="mt-2 flex items-start gap-1.5 rounded-lg border border-amber-500/25 bg-amber-500/10 px-2.5 py-1.5 text-[11px] text-amber-700 dark:text-amber-300">
                    <TriangleAlert className="mt-0.5 h-3 w-3 shrink-0" />
                    <span className="min-w-0 break-all">{account.lastError}</span>
                  </div>
                ) : null}

                {/* 操作钮：启用(设为默认) / 验证权限 / 编辑署名 / 删除 */}
                <div className="mt-3 flex flex-wrap items-center gap-2 border-t border-sky-200/60 pt-3 dark:border-slate-800">
                  <button
                    type="button"
                    disabled={account.isActive || activating || verifying}
                    onClick={() => void handleActivate(account)}
                    className="inline-flex items-center gap-1.5 rounded-lg bg-indigo-600 px-2.5 py-1.5 text-xs font-medium text-white transition-colors hover:bg-indigo-500 disabled:cursor-not-allowed disabled:opacity-40"
                    title={
                      account.isActive
                        ? t('当前已在使用中')
                        : t('写入宿主机 git 凭据并设为默认')
                    }
                  >
                    {activating ? (
                      <Loader2 className="h-3.5 w-3.5 animate-spin" />
                    ) : (
                      <ShieldCheck className="h-3.5 w-3.5" />
                    )}
                    {t('启用(设为默认)')}
                  </button>
                  <button
                    type="button"
                    disabled={activating || verifying}
                    onClick={() => void handleVerify(account)}
                    className="inline-flex items-center gap-1.5 rounded-lg border border-sky-200/80 bg-white/70 px-2.5 py-1.5 text-xs font-medium text-slate-700 transition-colors hover:bg-white disabled:opacity-40 dark:border-slate-700 dark:bg-slate-800 dark:text-slate-200 dark:hover:bg-slate-700"
                  >
                    {verifying ? (
                      <Loader2 className="h-3.5 w-3.5 animate-spin" />
                    ) : (
                      <RefreshCw className="h-3.5 w-3.5" />
                    )}
                    {t('验证权限')}
                  </button>
                  <button
                    type="button"
                    onClick={() => openSignatureModal(account)}
                    className="inline-flex items-center gap-1.5 rounded-lg border border-sky-200/80 bg-white/70 px-2.5 py-1.5 text-xs font-medium text-slate-700 transition-colors hover:bg-white dark:border-slate-700 dark:bg-slate-800 dark:text-slate-200 dark:hover:bg-slate-700"
                  >
                    <PencilLine className="h-3.5 w-3.5" />
                    {t('编辑署名')}
                  </button>
                  <button
                    type="button"
                    onClick={() => setDeleteTarget(account)}
                    className="inline-flex items-center gap-1.5 rounded-lg border border-rose-500/30 bg-rose-500/10 px-2.5 py-1.5 text-xs font-medium text-rose-600 transition-colors hover:bg-rose-500/20 dark:text-rose-400"
                  >
                    <Trash2 className="h-3.5 w-3.5" />
                    {t('删除')}
                  </button>
                </div>
              </div>
            );
          })}
        </div>
      )}

      {/* 新增 GitHub 账号弹窗（双标签：浏览器设备码登录 / 粘贴 PAT 令牌） */}
      {addModalOpen ? (
        <div className="fixed inset-0 z-50 flex items-center justify-center bg-slate-950/70 p-4 backdrop-blur-sm">
          <div className="w-full max-w-md rounded-2xl border border-slate-200 bg-white p-5 shadow-2xl dark:border-slate-800 dark:bg-slate-900">
            <div className="flex items-start justify-between gap-3">
              <div>
                <h3 className="text-base font-semibold text-slate-900 dark:text-slate-100">
                  {t('新增 GitHub 账号')}
                </h3>
                <p className="mt-1 text-xs text-slate-500 dark:text-slate-400">
                  {t('非 Agent 凭据：仅用于宿主机 Git 操作，与 Copilot 无关')}
                </p>
              </div>
              <button
                type="button"
                onClick={closeAddModal}
                className="rounded-lg p-1 text-slate-400 hover:bg-slate-100 hover:text-slate-600 dark:hover:bg-slate-800 dark:hover:text-slate-200"
              >
                <X className="h-4 w-4" />
              </button>
            </div>

            {/* 双标签 */}
            <div className="mt-4 grid grid-cols-2 gap-1 rounded-xl bg-slate-100/80 p-1 dark:bg-slate-800/70">
              <button
                type="button"
                disabled={Boolean(deviceSession)}
                onClick={() => setAddTab('device')}
                className={`rounded-lg px-3 py-1.5 text-xs font-medium transition-colors disabled:opacity-50 ${
                  addTab === 'device'
                    ? 'bg-white text-slate-900 shadow-sm dark:bg-slate-900 dark:text-slate-100'
                    : 'text-slate-500 hover:text-slate-700 dark:text-slate-400 dark:hover:text-slate-200'
                }`}
              >
                {t('浏览器设备码登录')}
              </button>
              <button
                type="button"
                disabled={Boolean(deviceSession)}
                onClick={() => setAddTab('pat')}
                className={`rounded-lg px-3 py-1.5 text-xs font-medium transition-colors disabled:opacity-50 ${
                  addTab === 'pat'
                    ? 'bg-white text-slate-900 shadow-sm dark:bg-slate-900 dark:text-slate-100'
                    : 'text-slate-500 hover:text-slate-700 dark:text-slate-400 dark:hover:text-slate-200'
                }`}
              >
                {t('粘贴 PAT 令牌')}
              </button>
            </div>

            {deviceSession ? (
              /* 设备码等待页：userCode + 复制 + 打开授权链接 + 受控 setTimeout 轮询 */
              <div className="mt-4 space-y-3">
                <p className="text-xs leading-relaxed text-slate-600 dark:text-slate-400">
                  {t('请在浏览器打开 GitHub 授权页并输入以下设备验证码，本页将自动等待授权结果（每 {interval} 秒检查一次，有效期约 {minutes} 分钟）。', {
                    interval: Math.max(1, deviceSession.interval),
                    minutes: Math.max(1, Math.round(deviceSession.expiresIn / 60)),
                  })}
                </p>
                <div className="flex items-center justify-between gap-2 rounded-xl border border-indigo-300/60 bg-indigo-50/70 px-3 py-3 dark:border-indigo-500/25 dark:bg-indigo-500/10">
                  <span className="font-mono text-xl font-bold tracking-[0.35em] text-indigo-700 dark:text-indigo-300">
                    {deviceSession.userCode}
                  </span>
                  <button
                    type="button"
                    onClick={() => void handleCopyUserCode(deviceSession.userCode)}
                    className="inline-flex shrink-0 items-center gap-1.5 rounded-lg bg-indigo-600 px-2.5 py-1.5 text-xs font-medium text-white transition-colors hover:bg-indigo-500"
                  >
                    {copiedUserCode ? (
                      <CheckCircle2 className="h-3.5 w-3.5" />
                    ) : (
                      <Copy className="h-3.5 w-3.5" />
                    )}
                    {copiedUserCode ? t('已复制') : t('复制')}
                  </button>
                </div>
                <a
                  href={deviceSession.verificationUri}
                  target="_blank"
                  rel="noopener noreferrer"
                  className="flex items-center justify-center gap-1.5 rounded-lg border border-sky-300/70 bg-white/80 px-3 py-2 text-xs font-medium text-indigo-600 transition-colors hover:bg-indigo-50 dark:border-slate-700 dark:bg-slate-800 dark:text-indigo-400 dark:hover:bg-slate-700"
                >
                  <ExternalLink className="h-3.5 w-3.5" />
                  {t('打开 GitHub 授权页（{uri}）', { uri: deviceSession.verificationUri })}
                </a>
                <div className="flex items-center justify-center gap-2 text-xs text-slate-500 dark:text-slate-400">
                  <Loader2 className="h-3.5 w-3.5 animate-spin" />
                  {t('等待你在 GitHub 页面完成授权……')}
                </div>
                {deviceError ? (
                  <div className="flex items-start gap-1.5 rounded-lg border border-rose-500/30 bg-rose-500/10 px-2.5 py-2 text-xs text-rose-600 dark:text-rose-400">
                    <TriangleAlert className="mt-0.5 h-3.5 w-3.5 shrink-0" />
                    <span className="min-w-0 break-all">{deviceError}</span>
                  </div>
                ) : null}
                <button
                  type="button"
                  onClick={closeAddModal}
                  className="w-full rounded-lg border border-slate-200 bg-white px-3 py-2 text-xs font-medium text-slate-600 transition-colors hover:bg-slate-50 dark:border-slate-700 dark:bg-slate-800 dark:text-slate-300 dark:hover:bg-slate-700"
                >
                  {t('取消授权并关闭')}
                </button>
              </div>
            ) : (
              /* 表单：label + Git 署名（共用）+ 标签页专属输入 */
              <div className="mt-4 space-y-3">
                <div>
                  <label className="text-xs font-medium text-slate-600 dark:text-slate-400">
                    {t('账号备注名')}
                  </label>
                  <input
                    value={addLabel}
                    onChange={(e) => setAddLabel(e.target.value)}
                    placeholder={t('如：work / personal')}
                    className="mt-1 w-full rounded-lg border border-slate-200 bg-white px-3 py-2 text-sm text-slate-900 outline-none transition-colors focus:border-indigo-400 dark:border-slate-700 dark:bg-slate-800 dark:text-slate-100"
                  />
                </div>

                {addTab === 'pat' ? (
                  <div>
                    <label className="text-xs font-medium text-slate-600 dark:text-slate-400">
                      {t('PAT 令牌（Classic / Fine-grained，录入后即验活）')}
                    </label>
                    <input
                      type="password"
                      value={addPatToken}
                      onChange={(e) => setAddPatToken(e.target.value)}
                      placeholder="ghp_… / github_pat_…"
                      autoComplete="off"
                      className="mt-1 w-full rounded-lg border border-slate-200 bg-white px-3 py-2 font-mono text-sm text-slate-900 outline-none transition-colors focus:border-indigo-400 dark:border-slate-700 dark:bg-slate-800 dark:text-slate-100"
                    />
                    <p className="mt-1 text-[11px] text-slate-400 dark:text-slate-500">
                      {t('令牌仅加密入库（AES-256-GCM），任何界面与响应绝不回显明文。')}
                    </p>
                  </div>
                ) : (
                  <div className="rounded-lg border border-sky-200/70 bg-sky-50/60 px-3 py-2.5 text-[11px] leading-relaxed text-slate-600 dark:border-slate-800 dark:bg-slate-950/60 dark:text-slate-400">
                    {t('点击下方按钮后，面板将向 GitHub 发起 RFC 8628 设备码授权，并在本页展示设备验证码；完成浏览器授权后自动入库（独立 client_id，与 Copilot 登录完全分离）。')}
                  </div>
                )}

                <details className="rounded-lg border border-slate-200/80 px-3 py-2 dark:border-slate-700">
                  <summary className="cursor-pointer text-xs font-medium text-slate-600 dark:text-slate-400">
                    {t('Git 署名（可选：写入宿主机 ~/.gitconfig 的 user.name / user.email）')}
                  </summary>
                  <div className="mt-2 space-y-2">
                    <input
                      value={addGitUserName}
                      onChange={(e) => setAddGitUserName(e.target.value)}
                      placeholder={t('git user.name（留空则不改）')}
                      className="w-full rounded-lg border border-slate-200 bg-white px-3 py-2 text-sm text-slate-900 outline-none transition-colors focus:border-indigo-400 dark:border-slate-700 dark:bg-slate-800 dark:text-slate-100"
                    />
                    <input
                      value={addGitUserEmail}
                      onChange={(e) => setAddGitUserEmail(e.target.value)}
                      placeholder={t('git user.email（留空则不改）')}
                      className="w-full rounded-lg border border-slate-200 bg-white px-3 py-2 text-sm text-slate-900 outline-none transition-colors focus:border-indigo-400 dark:border-slate-700 dark:bg-slate-800 dark:text-slate-100"
                    />
                  </div>
                </details>

                {addError ? (
                  <div className="flex items-start gap-1.5 rounded-lg border border-rose-500/30 bg-rose-500/10 px-2.5 py-2 text-xs text-rose-600 dark:text-rose-400">
                    <TriangleAlert className="mt-0.5 h-3.5 w-3.5 shrink-0" />
                    <span className="min-w-0 break-all">{addError}</span>
                  </div>
                ) : null}

                {addTab === 'pat' ? (
                  <button
                    type="button"
                    disabled={creating}
                    onClick={() => void handleCreatePat()}
                    className="inline-flex w-full items-center justify-center gap-2 rounded-lg bg-indigo-600 px-3 py-2.5 text-sm font-medium text-white transition-colors hover:bg-indigo-500 disabled:opacity-60"
                  >
                    {creating ? (
                      <Loader2 className="h-4 w-4 animate-spin" />
                    ) : (
                      <KeyRound className="h-4 w-4" />
                    )}
                    {t('验活并录入')}
                  </button>
                ) : (
                  <button
                    type="button"
                    disabled={creating}
                    onClick={() => void handleStartDeviceFlow()}
                    className="inline-flex w-full items-center justify-center gap-2 rounded-lg bg-indigo-600 px-3 py-2.5 text-sm font-medium text-white transition-colors hover:bg-indigo-500 disabled:opacity-60"
                  >
                    {creating ? (
                      <Loader2 className="h-4 w-4 animate-spin" />
                    ) : (
                      <GitBranch className="h-4 w-4" />
                    )}
                    {t('开始设备码授权')}
                  </button>
                )}
              </div>
            )}
          </div>
        </div>
      ) : null}

      {/* 编辑 Git 署名弹窗 */}
      {editing ? (
        <div className="fixed inset-0 z-50 flex items-center justify-center bg-slate-950/70 p-4 backdrop-blur-sm">
          <div className="w-full max-w-md rounded-2xl border border-slate-200 bg-white p-5 shadow-2xl dark:border-slate-800 dark:bg-slate-900">
            <div className="flex items-start justify-between gap-3">
              <div>
                <h3 className="text-base font-semibold text-slate-900 dark:text-slate-100">
                  {t('编辑 Git 署名')}
                </h3>
                <p className="mt-1 font-mono text-xs text-slate-500 dark:text-slate-400">
                  {t('@{login} · 写入宿主机 ~/.gitconfig', { login: editing.login })}
                </p>
              </div>
              <button
                type="button"
                onClick={() => setEditing(null)}
                className="rounded-lg p-1 text-slate-400 hover:bg-slate-100 hover:text-slate-600 dark:hover:bg-slate-800 dark:hover:text-slate-200"
              >
                <X className="h-4 w-4" />
              </button>
            </div>
            <div className="mt-4 space-y-3">
              <div>
                <label className="text-xs font-medium text-slate-600 dark:text-slate-400">
                  git user.name
                </label>
                <input
                  value={editGitUserName}
                  onChange={(e) => setEditGitUserName(e.target.value)}
                  placeholder={t('留空则清除该署名')}
                  className="mt-1 w-full rounded-lg border border-slate-200 bg-white px-3 py-2 text-sm text-slate-900 outline-none transition-colors focus:border-indigo-400 dark:border-slate-700 dark:bg-slate-800 dark:text-slate-100"
                />
              </div>
              <div>
                <label className="text-xs font-medium text-slate-600 dark:text-slate-400">
                  git user.email
                </label>
                <input
                  value={editGitUserEmail}
                  onChange={(e) => setEditGitUserEmail(e.target.value)}
                  placeholder={t('留空则清除该署名')}
                  className="mt-1 w-full rounded-lg border border-slate-200 bg-white px-3 py-2 text-sm text-slate-900 outline-none transition-colors focus:border-indigo-400 dark:border-slate-700 dark:bg-slate-800 dark:text-slate-100"
                />
              </div>
            </div>
            <div className="mt-5 flex items-center justify-end gap-2.5">
              <button
                type="button"
                onClick={() => setEditing(null)}
                className="rounded-lg border border-slate-200 bg-white px-3.5 py-2 text-sm font-medium text-slate-700 transition-colors hover:bg-slate-50 dark:border-slate-700 dark:bg-slate-800 dark:text-slate-300 dark:hover:bg-slate-700"
              >
                {t('取消')}
              </button>
              <button
                type="button"
                disabled={savingSignature}
                onClick={() => void handleSaveSignature()}
                className="inline-flex items-center gap-2 rounded-lg bg-indigo-600 px-3.5 py-2 text-sm font-medium text-white transition-colors hover:bg-indigo-500 disabled:opacity-60"
              >
                {savingSignature ? (
                  <Loader2 className="h-4 w-4 animate-spin" />
                ) : null}
                {t('保存署名')}
              </button>
            </div>
          </div>
        </div>
      ) : null}

      {/* 删除确认弹窗 */}
      <ConfirmModal
        open={deleteTarget !== null}
        title={t('删除 GitHub 账号')}
        description={
          deleteTarget
            ? `${t('确认删除「{label}」（@{login})？该操作不可撤销。', {
                label: deleteTarget.label,
                login: deleteTarget.login,
              })}${
                deleteTarget.isActive
                  ? t('该账号当前为使用中默认账号，删除后宿主机 git-credentials 残留凭据将自动清除。')
                  : ''
              }`
            : ''
        }
        confirmLabel={t('确认删除')}
        loading={deleting}
        onConfirm={() => void handleDelete()}
        onCancel={() => setDeleteTarget(null)}
      />
    </div>
  );
}
