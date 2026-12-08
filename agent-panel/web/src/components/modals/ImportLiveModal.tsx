import React, { useEffect, useState } from 'react';
import { Download, Loader2, X } from 'lucide-react';
import { api, ApiError } from '../../api/client';
import { AGENT_ORDER, AGENTS } from '../../constants/agents';
import type { AgentKind, ProfileSummary } from '../../types/api';
import { AgentBrandIcon } from '../AgentIcons';
import { useToast } from '../Toast';
import { useT } from '../../i18n';

// 063/D-017（T218）：五家零拷贝平台（antigravity/claude/codex/kimi/grok）不再提供
// 本机快照导入入口——快照导入弹窗平台列表排除全部 supportsZeroCopyAccountDir 平台
// 088（S2-B/D4）：OMP 退出配置体系——候选平台列表永久排除 omp（仅历史档案可展示）
const IMPORT_LIVE_AGENTS: AgentKind[] = AGENT_ORDER.filter(
  (kind) => kind !== 'omp' && !AGENTS[kind].supportsZeroCopyAccountDir,
);

/** 063（T218）：initialAgent 若落入零拷贝平台或已退出配置的 omp 则自动回退到首个可用快照导入平台 */
function resolveImportLiveAgent(initial: AgentKind): AgentKind {
  return IMPORT_LIVE_AGENTS.includes(initial)
    ? initial
    : (IMPORT_LIVE_AGENTS[0] ?? 'gemini');
}

interface ImportLiveModalProps {
  open: boolean;
  initialAgent?: AgentKind;
  onClose: () => void;
  onImported: (profile: ProfileSummary) => void;
}

export function ImportLiveModal({
  open,
  initialAgent = 'gemini',
  onClose,
  onImported,
}: ImportLiveModalProps) {
  const toast = useToast();
  const t = useT();
  // 063（T218）：initialAgent 为五家零拷贝平台时自动回退，绝不落在零拷贝平台上
  const [agent, setAgent] = useState<AgentKind>(() =>
    resolveImportLiveAgent(initialAgent),
  );
  const [name, setName] = useState('');
  const [tagsInput, setTagsInput] = useState('');
  const [notes, setNotes] = useState('');
  const [submitting, setSubmitting] = useState(false);

  useEffect(() => {
    if (open) {
      const kind = resolveImportLiveAgent(initialAgent);
      setAgent(kind);
      setName(`${AGENTS[kind].shortLabel}-live`);
      setTagsInput('native');
      setNotes('');
    }
  }, [open, initialAgent]);

  if (!open) return null;

  const handleAgentChange = (next: AgentKind) => {
    setAgent(next);
    if (!name.trim() || name.endsWith('-live')) {
      setName(`${AGENTS[next].shortLabel}-live`);
    }
  };

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!name.trim()) {
      toast.warning(t('请填写 Profile 名称'));
      return;
    }

    const tags = tagsInput
      .split(',')
      .map((s) => s.trim())
      .filter(Boolean);

    setSubmitting(true);
    try {
      const created = await api.importLiveProfile({
        agent,
        name: name.trim(),
        tags: tags.length > 0 ? tags : undefined,
        notes: notes.trim() || undefined,
      });
      toast.success(t('已导入本机鉴权快照'), `${AGENTS[agent].label} · ${created.name}`);
      onImported(created);
      onClose();
    } catch (err) {
      const msg = err instanceof ApiError ? err.message : t('导入本机鉴权失败');
      toast.error(t('导入失败'), msg);
    } finally {
      setSubmitting(false);
    }
  };

  const agentMeta = AGENTS[agent];

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-slate-950/75 p-4 backdrop-blur-sm">
      <div className="max-h-[90vh] w-full max-w-xl overflow-y-auto rounded-2xl border border-slate-200 bg-white p-6 shadow-2xl dark:border-slate-800 dark:bg-slate-900">
        <div className="flex items-start justify-between gap-3">
          <div className="flex items-center gap-3">
            <div className="flex h-9 w-9 items-center justify-center rounded-xl bg-emerald-500/10 text-emerald-500">
              <Download className="h-5 w-5" />
            </div>
            <div>
              <h3 className="text-base font-semibold text-slate-900 dark:text-slate-100">
                {t('导入本机当前鉴权快照')}
              </h3>
              <p className="mt-0.5 text-xs text-slate-500 dark:text-slate-400">
                {t('捕获本地 CLI 登录凭据并加密归档到 Auth Vault')}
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
          <div>
            <span className="mb-1.5 block text-xs font-medium text-slate-700 dark:text-slate-300">
              {t('目标平台')}
            </span>
            <div className="grid grid-cols-2 gap-2 sm:grid-cols-4">
              {IMPORT_LIVE_AGENTS.map((kind) => {
                const meta = AGENTS[kind];
                const selected = agent === kind;
                return (
                  <button
                    key={kind}
                    type="button"
                    onClick={() => handleAgentChange(kind)}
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
            <p className="mt-2 rounded-lg border border-slate-200/80 bg-slate-50 px-3 py-2 font-mono text-[11px] text-slate-500 dark:border-slate-800 dark:bg-slate-950 dark:text-slate-400">
              {t('采集路径：{paths}', { paths: agentMeta.defaultAuthPaths })}
            </p>
            {/* 063/D-017（T218）：五家零拷贝平台已从本弹窗下线，统一引导至「新建 / 绑定账号」向导 */}
            <p className="mt-2 rounded-lg border border-violet-500/30 bg-violet-500/5 px-3 py-2 text-[11px] leading-relaxed text-violet-700 dark:border-violet-400/30 dark:bg-violet-500/10 dark:text-violet-300">
              {t('Antigravity / Claude / Codex / Kimi / Grok 已统一采用 D-017 零拷贝账号目录（支持「绑定宿主主号」免重登），请点击「新建 / 绑定账号」操作')}
            </p>
          </div>

          <div>
            <label
              htmlFor="import-live-name"
              className="mb-1.5 block text-xs font-medium text-slate-700 dark:text-slate-300"
            >
              {t('Profile 名称')} <span className="text-rose-500">*</span>
            </label>
            <input
              id="import-live-name"
              type="text"
              value={name}
              onChange={(e) => setName(e.target.value)}
              placeholder={t('例如：claude-pro-main')}
              required
              className="w-full rounded-lg border border-slate-200 bg-slate-50 px-3 py-2 text-sm text-slate-900 outline-none focus:border-indigo-500 focus:ring-2 focus:ring-indigo-500/20 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
            />
          </div>

          <div>
            <label
              htmlFor="import-live-tags"
              className="mb-1.5 block text-xs font-medium text-slate-700 dark:text-slate-300"
            >
              {t('标签（逗号分隔，可选）')}
            </label>
            <input
              id="import-live-tags"
              type="text"
              value={tagsInput}
              onChange={(e) => setTagsInput(e.target.value)}
              placeholder={t('例如：oauth, personal, max')}
              className="w-full rounded-lg border border-slate-200 bg-slate-50 px-3 py-2 text-sm text-slate-900 outline-none focus:border-indigo-500 focus:ring-2 focus:ring-indigo-500/20 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
            />
          </div>

          <div>
            <label
              htmlFor="import-live-notes"
              className="mb-1.5 block text-xs font-medium text-slate-700 dark:text-slate-300"
            >
              {t('备注（可选）')}
            </label>
            <textarea
              id="import-live-notes"
              rows={2}
              value={notes}
              onChange={(e) => setNotes(e.target.value)}
              placeholder={t('记录账号归属、用途或到期提醒')}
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
              disabled={submitting}
              className="inline-flex items-center gap-2 rounded-lg bg-indigo-600 px-4 py-2 text-sm font-medium text-white transition-colors hover:bg-indigo-500 disabled:opacity-60"
            >
              {submitting ? <Loader2 className="h-4 w-4 animate-spin" /> : null}
              {t('导入并加密保存')}
            </button>
          </div>
        </form>
      </div>
    </div>
  );
}
