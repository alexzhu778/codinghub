import { getAgentMeta } from '../constants/agents';
import { useT } from '../i18n';
import { AgentBrandIcon } from './AgentIcons';

export function AgentBadge({ agent }: { agent?: string | null }) {
  const t = useT();
  const meta = getAgentMeta(agent);
  if (!meta) {
    return (
      <span className="inline-flex items-center gap-1.5 rounded-md border border-sky-200/80 bg-white/75 px-2 py-0.5 text-xs font-medium text-slate-600 dark:border-slate-700 dark:bg-slate-800 dark:text-slate-300">
        <AgentBrandIcon agent={agent} size={14} />
        {agent ? agent : t('外部终端')}
      </span>
    );
  }

  return (
    <span
      className={`inline-flex items-center gap-1.5 rounded-md border px-2 py-0.5 text-xs font-medium ${meta.badgeClass}`}
    >
      <AgentBrandIcon agent={meta.id} size={14} />
      {meta.label}
    </span>
  );
}

export function InstanceStatusIndicator({ status }: { status?: string | null }) {
  const normalized = (status || '').toLowerCase();

  let dotClass = 'bg-slate-400';
  let pulse = false;
  let badgeClass =
    'border-slate-200 bg-slate-100 text-slate-600 dark:border-slate-700 dark:bg-slate-800 dark:text-slate-300';
  let label = status || 'unknown';

  if (normalized === 'working' || normalized === 'running' || normalized === 'busy') {
    dotClass = 'bg-sky-500';
    pulse = true;
    badgeClass =
      'border-sky-500/30 bg-sky-500/10 text-sky-600 dark:text-sky-300';
    label = 'working';
  } else if (normalized === 'idle' || normalized === 'ready') {
    dotClass = 'bg-emerald-500';
    badgeClass =
      'border-emerald-500/30 bg-emerald-500/10 text-emerald-700 dark:text-emerald-300';
    label = 'idle';
  } else if (normalized === 'done' || normalized === 'exited' || normalized === 'stopped') {
    dotClass = 'bg-slate-400';
    badgeClass =
      'border-slate-300 bg-slate-100 text-slate-600 dark:border-slate-700 dark:bg-slate-800 dark:text-slate-400';
    label = normalized;
  } else if (normalized === 'blocked' || normalized === 'waiting') {
    dotClass = 'bg-amber-500';
    badgeClass =
      'border-amber-500/30 bg-amber-500/10 text-amber-700 dark:text-amber-300';
    label = normalized;
  } else if (normalized === 'error' || normalized === 'failed' || normalized === 'crashed') {
    dotClass = 'bg-rose-500';
    badgeClass =
      'border-rose-500/30 bg-rose-500/10 text-rose-700 dark:text-rose-300';
    label = normalized;
  }

  return (
    <span
      className={`inline-flex items-center gap-1.5 rounded-full border px-2.5 py-0.5 font-mono text-[11px] font-medium ${badgeClass}`}
    >
      <span className="relative flex h-2 w-2">
        {pulse ? (
          <span
            className={`absolute inline-flex h-full w-full animate-ping rounded-full opacity-75 ${dotClass}`}
          />
        ) : null}
        <span className={`relative inline-flex h-2 w-2 rounded-full ${dotClass}`} />
      </span>
      {label}
    </span>
  );
}
