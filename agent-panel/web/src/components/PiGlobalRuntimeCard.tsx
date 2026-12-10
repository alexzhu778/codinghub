import { Loader2, Settings2, Sparkles } from 'lucide-react';
import { useT } from '../i18n';
import { AgentBrandIcon } from './AgentIcons';
import type { GlobalRuntimeSettingsResponse } from '../types/api';

export interface PiGlobalRuntimeCardProps {
  /** 目标 CLI（088/D4：OMP 退出配置体系后仅剩 pi） */
  agent: 'pi';
  /** 卡片标题（两页固定传 `⚙️ ${AGENTS[agent].shortLabel} 全局运行配置`） */
  title: string;
  /** 全局运行配置摘要（静默加载失败/未到货时为 null → 各行显示占位） */
  data: GlobalRuntimeSettingsResponse | null;
  loading?: boolean;
  /** 紧凑形态：仪表盘 4 列 API 卡片网格（小内距 + 小字号） */
  compact?: boolean;
  /** 打开既有 RuntimeSettingsModal mode="global" 全局弹窗 */
  onOpenEdit: () => void;
}

/** token 数 → 600K / 1M / 原样数字（与 ProfilesPage formatCompactTokens 同规则） */
function formatCompactTokens(tokens: number): string {
  if (tokens <= 0) return String(tokens);
  if (tokens % 1_000_000 === 0) return `${tokens / 1_000_000}M`;
  if (tokens % 1_000 === 0) return `${tokens / 1_000}K`;
  return String(tokens);
}

/**
 * I-074（052）：Pi「全局运行配置」常驻卡片——永远固定在该平台第三方 API
 * 卡片网格第一张（0 张 API 卡也照常展示）；展示默认主模型/思考、已启用模型
 * X / 10 及精简标签、已接入厂商数与 Subagent/Compact 简要信息；仅编辑入口
 *（onOpenEdit → 既有全局弹窗），绝无删除/停用按钮。
 * 088（S2-B/D4）：OMP 退出配置体系，本卡仅服务 pi。
 */
export function PiGlobalRuntimeCard({
  agent,
  title,
  data,
  loading = false,
  compact = false,
  onOpenEdit,
}: PiGlobalRuntimeCardProps) {
  const t = useT();
  const runtime = data?.runtimeSettings ?? null;
  const enabledModels = runtime?.enabledModels ?? [];
  const enabledCount = enabledModels.length;
  const maxEnabled = data?.maxEnabledModels ?? 10;
  const providerCount = data?.activeProviders.length ?? 0;
  const defaultModelParts = [
    runtime?.defaultModel,
    runtime?.defaultThinkingLevel,
  ].filter((v): v is string => Boolean(v));
  const defaultModelLabel =
    defaultModelParts.length > 0 ? defaultModelParts.join(' · ') : t('CLI 默认');
  const enabledShortLabel =
    enabledCount > 0
      ? enabledModels
          .slice(0, 2)
          .map((model) => model.id)
          .join(' · ') + (enabledCount > 2 ? t('…共 {count} 个', { count: enabledCount }) : '')
      : t('未启用');
  const subagentParts = [
    runtime?.subagentModel,
    runtime?.subagentThinkingLevel,
  ].filter((v): v is string => Boolean(v));
  const subagentLabel =
    subagentParts.length > 0 ? subagentParts.join(' · ') : t('自动选择');
  // 088/S9-B：优先展示符号化表达式（opencode 百分比 / agy K/M），空串再回落 tokens
  const compactExpr = runtime?.autoCompactTriggerExpr?.trim() ?? '';
  const compactLabel =
    runtime?.autoCompactEnabled === false
      ? t('已关闭')
      : compactExpr
        ? t('触发 {tokens}', { tokens: compactExpr })
        : runtime && runtime.autoCompactTriggerTokens != null
          ? t('触发 {tokens}', { tokens: formatCompactTokens(runtime.autoCompactTriggerTokens) })
          : t('CLI 默认');

  return (
    <div
      className={`flex flex-col justify-between rounded-2xl border border-indigo-500/40 bg-gradient-to-br from-indigo-500/[0.08] to-sky-500/[0.06] shadow-sm shadow-indigo-900/[0.05] backdrop-blur-md transition-all dark:border-indigo-400/30 ${
        compact ? 'rounded-xl p-3' : 'p-4'
      }`}
    >
      <div>
        <div className="flex flex-wrap items-center gap-1.5">
          <span className="flex h-6 w-6 shrink-0 items-center justify-center rounded-lg border border-indigo-500/30 bg-white/80 dark:border-indigo-400/25 dark:bg-slate-900">
            <AgentBrandIcon agent={agent} size={15} />
          </span>
          {/* 069/S2：title 由调用方以原中文串传入（049/052 静态锚点保留字面量），显示点 t() 翻译 */}
          <h3
            className={`min-w-0 truncate text-xs font-semibold text-slate-900 dark:text-slate-100 ${
              compact ? 'max-w-[9.5rem]' : ''
            }`}
            title={t(title)}
          >
            {t(title)}
          </h3>
          <span className="inline-flex shrink-0 items-center gap-0.5 rounded-md border border-indigo-500/35 bg-indigo-500/10 px-1.5 py-0.5 text-[10px] font-medium text-indigo-700 dark:border-indigo-400/30 dark:bg-indigo-500/15 dark:text-indigo-300">
            <Sparkles className="h-2.5 w-2.5" />
            {t('常驻全局')}
          </span>
        </div>

        <div
          className={`mt-2.5 space-y-1 text-[11px] text-slate-600 dark:text-slate-400 ${
            compact ? 'text-[10px]' : ''
          }`}
        >
          <div className="flex items-center justify-between gap-2">
            <span className="shrink-0">{t('默认主模型 / 思考')}</span>
            <span className="truncate font-mono font-medium text-slate-800 dark:text-slate-200">
              {loading ? '…' : defaultModelLabel}
            </span>
          </div>
          <div className="flex items-center justify-between gap-2">
            <span className="shrink-0">{t('已启用模型')}</span>
            <span className="shrink-0 font-mono font-medium text-slate-800 dark:text-slate-200">
              {loading ? '…' : `${enabledCount} / ${maxEnabled}`}
            </span>
          </div>
          {!loading && enabledCount > 0 ? (
            <div
              className="truncate font-mono text-[10px] text-slate-500 dark:text-slate-400"
              title={enabledShortLabel}
            >
              {enabledShortLabel}
            </div>
          ) : null}
          <div className="flex items-center justify-between gap-2">
            <span className="shrink-0">{t('已接入厂商')}</span>
            <span className="shrink-0 font-mono font-medium text-slate-800 dark:text-slate-200">
              {loading ? '…' : t('{count} 个', { count: providerCount })}
            </span>
          </div>
          <div className="flex items-center justify-between gap-2">
            <span className="shrink-0">{t('Subagent / Compact')}</span>
            <span className="truncate font-mono font-medium text-slate-800 dark:text-slate-200">
              {loading ? '…' : `${subagentLabel} · ${compactLabel}`}
            </span>
          </div>
        </div>
      </div>

      <button
        type="button"
        onClick={onOpenEdit}
        className="mt-3 inline-flex w-full items-center justify-center gap-1.5 rounded-lg border border-indigo-500/30 bg-indigo-500/10 px-2 py-1.5 text-[11px] font-medium text-indigo-600 transition-colors hover:bg-indigo-500/20 dark:text-indigo-300"
      >
        {loading ? (
          <Loader2 className="h-3.5 w-3.5 animate-spin" />
        ) : (
          <Settings2 className="h-3.5 w-3.5" />
        )}
        {t('编辑全局运行配置')}
      </button>
    </div>
  );
}
