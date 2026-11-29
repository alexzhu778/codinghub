import React, { useEffect, useState } from 'react';
import {
  AlertCircle,
  Eye,
  EyeOff,
  KeyRound,
  Loader2,
  ShieldCheck,
  Trash2,
  X,
} from 'lucide-react';
import { api, ApiError, getStoredToken, setStoredToken } from '../api/client';
import { useT } from '../i18n';
import { useToast } from './Toast';

interface AuthTokenModalProps {
  open: boolean;
  onSaved: () => void;
  onClose: () => void;
  onCleared?: () => void;
}

export function AuthTokenModal({
  open,
  onSaved,
  onClose,
  onCleared,
}: AuthTokenModalProps) {
  const t = useT();
  const toast = useToast();
  const [token, setToken] = useState('');
  const [hasSavedToken, setHasSavedToken] = useState(false);
  const [showToken, setShowToken] = useState(false);
  const [verifying, setVerifying] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    if (open) {
      const stored = getStoredToken();
      setToken(stored);
      setHasSavedToken(Boolean(stored));
      setShowToken(false);
      setVerifying(false);
      setError(null);
    }
  }, [open]);

  if (!open) return null;

  const handleClearToken = () => {
    setStoredToken('');
    setToken('');
    setHasSavedToken(false);
    setError(null);
    onCleared?.();
    toast.info(t('已清除本地令牌'), t('可输入新令牌重新验证，或关闭弹窗'));
  };

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    const candidate = token.trim();
    if (!candidate) {
      setError(t('请输入访问令牌'));
      return;
    }

    const previousToken = getStoredToken();
    setVerifying(true);
    setError(null);
    setStoredToken(candidate);

    try {
      await api.getOverview({ skipUnauthorizedHandler: true });
      setHasSavedToken(true);
      toast.success(t('访问令牌验证通过'), t('已保存至当前浏览器'));
      onSaved();
    } catch (err) {
      // 校验失败时回滚本地存储，避免覆盖原有的可用令牌
      setStoredToken(previousToken);
      setHasSavedToken(Boolean(previousToken));
      if (err instanceof ApiError && err.status === 401) {
        setError(t('访问令牌无效，请检查启动参数 --token 或 AGENT_PANEL_TOKEN'));
      } else {
        setError(
          err instanceof ApiError
            ? err.message
            : t('校验失败，请确认服务端运行状态后重试'),
        );
      }
    } finally {
      setVerifying(false);
    }
  };

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-slate-950/70 p-4 backdrop-blur-sm">
      <div className="w-full max-w-lg rounded-2xl border border-sky-200/80 bg-white/95 p-5 shadow-2xl shadow-sky-950/15 backdrop-blur-md dark:border-slate-800 dark:bg-slate-900">
        <div className="flex items-start justify-between gap-3">
          <div className="flex items-center gap-3">
            <div className="flex h-9 w-9 shrink-0 items-center justify-center rounded-xl bg-indigo-500/15 text-indigo-600 dark:bg-indigo-500/15 dark:text-indigo-400">
              <ShieldCheck className="h-5 w-5" />
            </div>
            <div>
              <h3 className="text-base font-semibold text-slate-900 dark:text-slate-100">
                {t('访问令牌验证（Access Token）')}
              </h3>
              <p className="mt-0.5 text-xs text-slate-500 dark:text-slate-400">
                {t('当前服务端通过 --token / AGENT_PANEL_TOKEN 启用了令牌鉴权，请完成验证')}
              </p>
            </div>
          </div>
          <button
            type="button"
            disabled={verifying}
            onClick={onClose}
            aria-label={t('关闭弹窗')}
            className="rounded-lg p-1 text-slate-400 transition-colors hover:bg-sky-50 hover:text-slate-600 disabled:opacity-50 dark:hover:bg-slate-800 dark:hover:text-slate-200"
          >
            <X className="h-4 w-4" />
          </button>
        </div>

        <form onSubmit={handleSubmit} className="mt-4 space-y-4">
          <div>
            <label
              htmlFor="auth-access-token-input"
              className="mb-1.5 block text-xs font-medium text-slate-700 dark:text-slate-300"
            >
              {t('访问令牌')}
            </label>
            <div className="relative">
              <KeyRound className="pointer-events-none absolute left-3 top-2.5 h-4 w-4 text-slate-400" />
              <input
                id="auth-access-token-input"
                type={showToken ? 'text' : 'password'}
                value={token}
                onChange={(e) => {
                  setToken(e.target.value);
                  if (error) setError(null);
                }}
                disabled={verifying}
                placeholder={t('输入启动时配置的 --token / AGENT_PANEL_TOKEN')}
                autoFocus
                autoComplete="off"
                spellCheck={false}
                className="w-full rounded-lg border border-sky-200/80 bg-white/90 py-2 pl-9 pr-10 font-mono text-sm text-slate-900 outline-none transition-colors focus:border-indigo-500 focus:ring-2 focus:ring-indigo-500/20 disabled:opacity-60 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
              />
              <button
                type="button"
                onClick={() => setShowToken((prev) => !prev)}
                disabled={verifying}
                aria-label={showToken ? t('隐藏令牌') : t('显示令牌')}
                title={showToken ? t('隐藏令牌') : t('显示令牌')}
                className="absolute right-2 top-1.5 rounded-md p-1 text-slate-400 transition-colors hover:bg-sky-50 hover:text-slate-600 disabled:opacity-50 dark:hover:bg-slate-800 dark:hover:text-slate-200"
              >
                {showToken ? (
                  <EyeOff className="h-4 w-4" />
                ) : (
                  <Eye className="h-4 w-4" />
                )}
              </button>
            </div>
            <p className="mt-1.5 text-[11px] text-slate-500 dark:text-slate-400">
              {t('令牌仅保存在当前浏览器 localStorage，后续请求将自动附带 Bearer Authorization 请求头。')}
            </p>
          </div>

          {error ? (
            <div
              role="alert"
              className="flex items-start gap-2 rounded-xl border border-rose-500/30 bg-rose-500/10 px-3 py-2.5 text-xs text-rose-600 dark:text-rose-400"
            >
              <AlertCircle className="mt-0.5 h-4 w-4 shrink-0" />
              <span className="leading-relaxed">{error}</span>
            </div>
          ) : null}

          <div className="flex flex-wrap items-center justify-between gap-2 pt-1">
            <div>
              {hasSavedToken ? (
                <button
                  type="button"
                  disabled={verifying}
                  onClick={handleClearToken}
                  className="inline-flex items-center gap-1.5 rounded-lg border border-rose-200/80 bg-rose-50/70 px-3 py-2 text-xs font-medium text-rose-600 transition-colors hover:bg-rose-100/80 disabled:opacity-50 dark:border-rose-500/25 dark:bg-rose-500/10 dark:text-rose-400 dark:hover:bg-rose-500/20"
                >
                  <Trash2 className="h-3.5 w-3.5" />
                  {t('清除本地令牌')}
                </button>
              ) : null}
            </div>

            <div className="flex items-center gap-2">
              <button
                type="button"
                disabled={verifying}
                onClick={onClose}
                className="rounded-lg border border-sky-200/80 bg-white px-3.5 py-2 text-sm font-medium text-slate-600 transition-colors hover:bg-sky-50 disabled:opacity-50 dark:border-slate-700 dark:bg-slate-800 dark:text-slate-300 dark:hover:bg-slate-700"
              >
                {t('取消')}
              </button>
              <button
                type="submit"
                disabled={verifying || !token.trim()}
                className="inline-flex items-center gap-2 rounded-lg bg-indigo-600 px-4 py-2 text-sm font-medium text-white transition-colors hover:bg-indigo-500 disabled:opacity-50"
              >
                {verifying ? (
                  <Loader2 className="h-4 w-4 animate-spin" />
                ) : null}
                {verifying ? t('验证中...') : t('保存并验证')}
              </button>
            </div>
          </div>
        </form>
      </div>
    </div>
  );
}
