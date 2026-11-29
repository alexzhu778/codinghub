import React, {
  createContext,
  useCallback,
  useContext,
  useMemo,
  useState,
} from 'react';
import { AlertTriangle, CheckCircle2, Info, X, XCircle } from 'lucide-react';
import { useT } from '../i18n';

export type ToastVariant = 'success' | 'error' | 'warning' | 'info';

interface ToastItem {
  id: number;
  variant: ToastVariant;
  title: string;
  description?: string;
}

interface ToastContextValue {
  showToast: (variant: ToastVariant, title: string, description?: string) => void;
  success: (title: string, description?: string) => void;
  error: (title: string, description?: string) => void;
  warning: (title: string, description?: string) => void;
  info: (title: string, description?: string) => void;
}

const ToastContext = createContext<ToastContextValue | null>(null);

let toastSeq = 1;

export function ToastProvider({ children }: { children: React.ReactNode }) {
  const t = useT();
  const [toasts, setToasts] = useState<ToastItem[]>([]);

  const dismiss = useCallback((id: number) => {
    setToasts((prev) => prev.filter((item) => item.id !== id));
  }, []);

  const showToast = useCallback(
    (variant: ToastVariant, title: string, description?: string) => {
      const id = toastSeq++;
      setToasts((prev) => [...prev.slice(-4), { id, variant, title, description }]);
      window.setTimeout(() => {
        dismiss(id);
      }, 4000);
    },
    [dismiss],
  );

  // 040/S2：记忆化 Context value——success/error/warning/info 均派生自 showToast，
  // showToast 引用稳定 ⇒ toast 对象引用仅在 showToast 变化时更新，消除 Toast 弹出
  // （toasts state 变化）导致全站 useToast() 消费者 effect 重跑与回顶抖动。
  const value: ToastContextValue = useMemo(
    () => ({
      showToast,
      success: (title, description) => showToast('success', title, description),
      error: (title, description) => showToast('error', title, description),
      warning: (title, description) => showToast('warning', title, description),
      info: (title, description) => showToast('info', title, description),
    }),
    [showToast],
  );

  return (
    <ToastContext.Provider value={value}>
      {children}
      <div
        aria-live="polite"
        className="pointer-events-none fixed bottom-4 right-4 z-50 flex w-full max-w-sm flex-col gap-2.5 px-4 sm:px-0"
      >
        {toasts.map((item) => {
          const styles = {
            success:
              'border-emerald-500/30 bg-white/95 text-slate-900 dark:bg-slate-900/95 dark:text-slate-100',
            error:
              'border-rose-500/35 bg-white/95 text-slate-900 dark:bg-slate-900/95 dark:text-slate-100',
            warning:
              'border-amber-500/35 bg-white/95 text-slate-900 dark:bg-slate-900/95 dark:text-slate-100',
            info:
              'border-indigo-500/35 bg-white/95 text-slate-900 dark:bg-slate-900/95 dark:text-slate-100',
          }[item.variant];

          const Icon = {
            success: CheckCircle2,
            error: XCircle,
            warning: AlertTriangle,
            info: Info,
          }[item.variant];

          const iconColor = {
            success: 'text-emerald-500',
            error: 'text-rose-500',
            warning: 'text-amber-500',
            info: 'text-indigo-500',
          }[item.variant];

          return (
            <div
              key={item.id}
              className={`pointer-events-auto flex items-start gap-3 rounded-xl border px-3.5 py-3 shadow-lg backdrop-blur-md transition-all ${styles}`}
            >
              <Icon className={`mt-0.5 h-4 w-4 shrink-0 ${iconColor}`} />
              <div className="min-w-0 flex-1">
                {/* 069/S2：显示点二次 t() —— 旧式中文原串 Toast（065 等测试锚定的字面量调用点）
                   在英文态同样命中词典；已 t() 过的文案（英文态）查词典未命中即原样透传，幂等安全 */}
                <p className="text-sm font-medium leading-snug">{t(item.title)}</p>
                {item.description ? (
                  <p className="mt-0.5 break-words text-xs text-slate-500 dark:text-slate-400">
                    {t(item.description)}
                  </p>
                ) : null}
              </div>
              <button
                type="button"
                onClick={() => dismiss(item.id)}
                className="rounded p-0.5 text-slate-400 transition-colors hover:bg-slate-100 hover:text-slate-600 dark:hover:bg-slate-800 dark:hover:text-slate-200"
                aria-label={t('关闭通知')}
              >
                <X className="h-3.5 w-3.5" />
              </button>
            </div>
          );
        })}
      </div>
    </ToastContext.Provider>
  );
}

export function useToast(): ToastContextValue {
  const ctx = useContext(ToastContext);
  if (!ctx) {
    throw new Error('useToast must be used within ToastProvider');
  }
  return ctx;
}
