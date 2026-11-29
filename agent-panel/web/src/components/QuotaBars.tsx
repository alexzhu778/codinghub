import { Fragment } from 'react';
import { AlertTriangle, Clock, Info, ShieldAlert } from 'lucide-react';
import { translateText, useT } from '../i18n';
import type { QuotaSnapshot } from '../types/api';

export function formatResetCountdown(resetAt?: string | null): string | null {
  if (!resetAt) return null;
  const target = new Date(resetAt);
  if (Number.isNaN(target.getTime())) return null;

  const diffMs = target.getTime() - Date.now();
  if (diffMs <= 0) return translateText('即将重置');

  const totalMins = Math.floor(diffMs / 60_000);
  if (totalMins < 1) return translateText('即将重置');

  const days = Math.floor(totalMins / (60 * 24));
  const hours = Math.floor((totalMins % (60 * 24)) / 60);
  const mins = totalMins % 60;

  // 069/S2：倒计时保留紧凑时长片段，仅翻译文案尾巴（模块级 translateText 恒读当前语言）
  if (days > 0) {
    return translateText('{duration} 后重置', { duration: `${days}d ${hours}h` });
  }
  if (hours > 0) {
    return translateText('{duration} 后重置', { duration: `${hours}h ${mins}m` });
  }
  return translateText('{duration} 后重置', { duration: `${mins}m` });
}

export function formatQuotaUpdatedAt(updatedAt?: string | null): string | null {
  if (!updatedAt) return null;
  const date = new Date(updatedAt);
  if (Number.isNaN(date.getTime())) return null;

  const diffMs = Date.now() - date.getTime();
  const diffMins = Math.floor(diffMs / 60_000);
  if (diffMins >= 0 && diffMins < 1) return translateText('刚刚更新');
  if (diffMins >= 1 && diffMins < 60) {
    return translateText('{mins} 分钟前', { mins: diffMins });
  }

  const hh = String(date.getHours()).padStart(2, '0');
  const mm = String(date.getMinutes()).padStart(2, '0');
  return translateText('更新于 {time}', { time: `${hh}:${mm}` });
}

/**
 * 036/S2（T133）：额度窗口 detail 展示归一化（契约 AT2 规则序：主规则在前、兜底在后）。
 * 规则（按序）：
 * 1. 文本含 `/refresh(?:es)?\s+in\s+([^.;\n]+)/i` → 提取时间片段归一化为紧凑倒计时
 *    （短格式 `6d 4h 39m` 透传；英文 `day(s)/hour(s)/minute(s)` → `Xd [Xh] [Xm]`），
 *    收口为 `Refreshes in <紧凑倒计时>`（主规则；`Disabled: … refresh in N days` 句尾的
 *    时间片段同样命中）；
 * 2. 无 `refresh(es) in` 且以 `周限已满` / `Disabled:` 开头 → 收口为 `Disabled`（兜底，
 *    避免旧缓存爆版）；
 * 3. 其余常规文案（如 `Quota available`、余额说明等）原样返回。
 */
const REFRESH_IN_RE = /refresh(?:es)?\s+in\s+([^.;\n]+)/i;
const EN_DURATION_UNIT_RE = /(\d+)\s*(days?|hours?|minutes?)/gi;
const DURATION_UNIT_ORDER: Record<string, number> = { d: 0, h: 1, m: 2 };

/** 时间片段归一化：短格式透传；英文单位按 d→h→m 排序收口为 `Xd [Xh] [Xm]` */
function normalizeRefreshCountdown(fragment: string): string {
  const seen = new Map<string, number>();
  let match: RegExpExecArray | null;
  EN_DURATION_UNIT_RE.lastIndex = 0;
  while ((match = EN_DURATION_UNIT_RE.exec(fragment)) !== null) {
    const unit = match[2][0].toLowerCase() as 'd' | 'h' | 'm';
    if (!seen.has(unit)) {
      seen.set(unit, Number(match[1]));
    }
  }
  if (seen.size === 0) {
    return fragment.trim();
  }
  return [...seen.entries()]
    .sort((a, b) => DURATION_UNIT_ORDER[a[0]] - DURATION_UNIT_ORDER[b[0]])
    .map(([unit, value]) => `${value}${unit}`)
    .join(' ');
}

export function normalizeQuotaDetail(detail?: string | null): string | null {
  if (!detail) return null;
  const refreshMatch = detail.match(REFRESH_IN_RE); // ① 主规则：先提取时间片段
  if (refreshMatch) {
    return `Refreshes in ${normalizeRefreshCountdown(refreshMatch[1])}`;
  }
  const trimmed = detail.trim(); // ② 无时间片段才兜底
  if (trimmed.startsWith('周限已满') || trimmed.startsWith('Disabled:')) {
    return 'Disabled';
  }
  return detail; // ③ 其余原样
}

/**
 * 040/S2：套餐短徽章归一化（与后端 S1 `format_plan_tier` 同源规则，逐条一致）：
 * 1. `trim()` 为空 → `null`；
 * 2. 剥前缀（忽略大小写、循环剥至不再命中）：`Google One AI ` / `Google AI ` /
 *    `BigModel ` / `Z.AI ` / `ZAI ` / `ZCode ` / `Coding Plan ` / `default_claude_` /
 *    `claude_` / `chatgpt_` / `LEVEL_`；
 * 3. 规范映射（小写比对）：free→Free、go→Go、lite→Lite、plus→Plus、pro→Pro、
 *    pro100|pro_100|pro-100|pro 100→Pro 100、pro200…→Pro 200、pro500…→Pro 500、
 *    max→Max、max_5x|max-5x|max5x|max 5x→Max 5x、max_20x…→Max 20x、ultra→Ultra、
 *    team→Team、business→Business、enterprise→Enterprise、edu→Edu；
 * 4. `ultra <suffix>` → `Ultra <SUFFIX>`（容量后缀转大写，如 ultra 20tb → Ultra 20TB）；
 * 5. 其余非空保留；全大写/蛇形（含 `_`）转 Title Case（如 ALLEGRETTO → Allegretto）。
 */
const PLAN_TIER_STRIP_PREFIXES = [
  'google one ai ',
  'google ai ',
  'bigmodel ',
  'z.ai ',
  'zai ',
  'zcode ',
  'coding plan ',
  'default_claude_',
  'claude_',
  'chatgpt_',
  'level_',
];

const PLAN_TIER_CANONICAL: Record<string, string> = {
  free: 'Free',
  go: 'Go',
  lite: 'Lite',
  plus: 'Plus',
  pro: 'Pro',
  pro100: 'Pro 100',
  'pro_100': 'Pro 100',
  'pro-100': 'Pro 100',
  'pro 100': 'Pro 100',
  pro200: 'Pro 200',
  'pro_200': 'Pro 200',
  'pro-200': 'Pro 200',
  'pro 200': 'Pro 200',
  pro500: 'Pro 500',
  'pro_500': 'Pro 500',
  'pro-500': 'Pro 500',
  'pro 500': 'Pro 500',
  max: 'Max',
  max_5x: 'Max 5x',
  'max-5x': 'Max 5x',
  max5x: 'Max 5x',
  'max 5x': 'Max 5x',
  max_20x: 'Max 20x',
  'max-20x': 'Max 20x',
  max20x: 'Max 20x',
  'max 20x': 'Max 20x',
  ultra: 'Ultra',
  team: 'Team',
  business: 'Business',
  enterprise: 'Enterprise',
  edu: 'Edu',
};

export function normalizePlanTierLabel(tier?: string | null): string | null {
  const trimmed = tier?.trim();
  if (!trimmed) return null;

  // 剥前缀（忽略大小写、循环）：BigModel Pro / default_claude_max_20x / LEVEL_ALLEGRETTO 等
  let rest = trimmed;
  let stripped = true;
  while (stripped && rest.length > 0) {
    stripped = false;
    const lowerRest = rest.toLowerCase();
    for (const prefix of PLAN_TIER_STRIP_PREFIXES) {
      if (lowerRest.startsWith(prefix)) {
        rest = rest.slice(prefix.length);
        stripped = true;
        break;
      }
    }
  }
  if (!rest.trim()) return null;

  const lower = rest.toLowerCase();

  // ultra 带容量后缀：Ultra <SUFFIX>（如 ultra 20tb → Ultra 20TB）；纯 ultra 落入映射表
  const ultraSuffix = lower.match(/^ultra\s+(.+)$/);
  if (ultraSuffix) {
    const suffix = ultraSuffix[1].trim();
    if (suffix) return `Ultra ${suffix.toUpperCase()}`;
  }

  const mapped = PLAN_TIER_CANONICAL[lower];
  if (mapped) return mapped;

  // C018 规则 1（与后端 format_plan_tier 同源）：逐词判定——全小写/全大写才 Title Case，混合大小写原样保留
  return rest
    .replace(/_+/g, ' ')
    .trim()
    .split(/\s+/)
    .filter((word) => word.length > 0)
    .map((word) =>
      /^[a-z]+$/.test(word) || /^[A-Z]+$/.test(word)
        ? word.charAt(0).toUpperCase() + word.slice(1).toLowerCase()
        : word,
    )
    .join(' ');
}

export interface TierStyle {
  label: string;
  badgeClass: string;
}

/** 040/S2 配色阶梯共享样式：紫粉渐变（ultra 系 / pro 200 / pro 500 / max 20x；041 去皇冠后为纯文字徽章） */
const TIER_STYLE_GRADIENT: Omit<TierStyle, 'label'> = {
  badgeClass:
    'border-fuchsia-500/40 bg-gradient-to-r from-violet-500/20 to-fuchsia-500/20 text-fuchsia-700 dark:border-fuchsia-400/35 dark:text-fuchsia-300',
};

/** 040/S2 配色阶梯：键为 normalizePlanTierLabel 输出的规范短标签（精确等值匹配，
 * 无子串误判——长词档位 pro 200/pro 500/max 20x/pro 100/max 5x 与短词 pro/max 互不干扰） */
const TIER_STYLE_LADDER: Record<string, Omit<TierStyle, 'label'>> = {
  // 紫粉渐变：pro 200 / pro 500 / max 20x（ultra 系走下方 startsWith 特判）
  'pro 200': TIER_STYLE_GRADIENT,
  'pro 500': TIER_STYLE_GRADIENT,
  'max 20x': TIER_STYLE_GRADIENT,
  // 靛蓝：pro / max 短词（含 pro 100 / max 5x）
  pro: {
    badgeClass:
      'border-indigo-500/35 bg-indigo-500/15 text-indigo-700 dark:border-indigo-400/30 dark:text-indigo-300',
  },
  'pro 100': {
    badgeClass:
      'border-indigo-500/35 bg-indigo-500/15 text-indigo-700 dark:border-indigo-400/30 dark:text-indigo-300',
  },
  max: {
    badgeClass:
      'border-indigo-500/35 bg-indigo-500/15 text-indigo-700 dark:border-indigo-400/30 dark:text-indigo-300',
  },
  'max 5x': {
    badgeClass:
      'border-indigo-500/35 bg-indigo-500/15 text-indigo-700 dark:border-indigo-400/30 dark:text-indigo-300',
  },
  // 翠绿：plus / lite / team / business / enterprise
  plus: {
    badgeClass:
      'border-emerald-500/35 bg-emerald-500/15 text-emerald-700 dark:border-emerald-400/30 dark:text-emerald-300',
  },
  lite: {
    badgeClass:
      'border-emerald-500/35 bg-emerald-500/15 text-emerald-700 dark:border-emerald-400/30 dark:text-emerald-300',
  },
  team: {
    badgeClass:
      'border-emerald-500/35 bg-emerald-500/15 text-emerald-700 dark:border-emerald-400/30 dark:text-emerald-300',
  },
  business: {
    badgeClass:
      'border-emerald-500/35 bg-emerald-500/15 text-emerald-700 dark:border-emerald-400/30 dark:text-emerald-300',
  },
  enterprise: {
    badgeClass:
      'border-emerald-500/35 bg-emerald-500/15 text-emerald-700 dark:border-emerald-400/30 dark:text-emerald-300',
  },
  // 青蓝：go
  go: {
    badgeClass:
      'border-cyan-500/35 bg-cyan-500/15 text-cyan-700 dark:border-cyan-400/30 dark:text-cyan-300',
  },
  // 琥珀：api
  api: {
    badgeClass:
      'border-amber-500/35 bg-amber-500/15 text-amber-700 dark:border-amber-400/30 dark:text-amber-300',
  },
  // 浅灰：free
  free: {
    badgeClass:
      'border-slate-300 bg-slate-100 text-slate-600 dark:border-slate-700 dark:bg-slate-800 dark:text-slate-300',
  },
};

/** 其他 → 天蓝 */
const TIER_STYLE_SKY: Omit<TierStyle, 'label'> = {
  badgeClass:
    'border-sky-500/35 bg-sky-500/10 text-sky-700 dark:border-sky-400/30 dark:text-sky-300',
};

export function getTierBadgeStyle(tier?: string | null): TierStyle | null {
  // 040/S2：先 normalizePlanTierLabel 归一化（BigModel Pro → Pro / default_claude_max_20x → Max 20x），
  // 再按规范短标签精确等值匹配配色（无子串判定，长短词档位互不误判）。
  const normalized = normalizePlanTierLabel(tier);
  if (!normalized) return null;
  const lower = normalized.toLowerCase();

  // 紫粉渐变：ultra 全系（Ultra / Ultra <容量>）；LADDER 不含 ultra 键，不与短词冲突
  if (lower.startsWith('ultra')) {
    return { label: normalized, ...TIER_STYLE_GRADIENT };
  }
  const exact = TIER_STYLE_LADDER[lower];
  if (exact) {
    return { label: normalized, ...exact };
  }
  return { label: normalized, ...TIER_STYLE_SKY };
}

export function PlanTierBadge({
  tier,
  redundantLabels,
}: {
  tier?: string | null;
  redundantLabels?: Array<string | null | undefined>;
}) {
  // 040/S2：038 接缝顺序——先 normalizePlanTierLabel 得规范短标签，再用 normalized 做
  // redundantLabels 去重校验与 getTierBadgeStyle 配色。
  // 038/S1（T138）：tier 与任一冗余标签（agent 名/label/shortLabel）双侧 trim+lowercase 相等 → 不重复渲染同名徽章；
  // 不传 redundantLabels 时行为完全不变；null/undefined/空串标签项跳过不参与比较。
  const normalized = normalizePlanTierLabel(tier);
  const t = normalized?.trim().toLowerCase();
  if (
    t &&
    redundantLabels?.some((label) => label?.trim().toLowerCase() === t)
  ) {
    return null;
  }
  const style = getTierBadgeStyle(normalized);
  if (!style) return null;

  return (
    <span
      className={`inline-flex items-center gap-1 rounded-md border px-2 py-0.5 text-[11px] font-semibold tracking-tight ${style.badgeClass}`}
    >
      {style.label}
    </span>
  );
}

interface QuotaBarsProps {
  quota?: QuotaSnapshot | null;
  compact?: boolean;
  agentSupportsQuota?: boolean;
}

export function QuotaBars({
  quota,
  compact = false,
  agentSupportsQuota = true,
}: QuotaBarsProps) {
  const t = useT();
  if (!quota) {
    return (
      <div
        className={`flex items-center gap-1.5 rounded-lg border border-dashed border-slate-200 bg-slate-50/70 text-slate-400 dark:border-slate-800 dark:bg-slate-950/40 dark:text-slate-500 ${
          compact ? 'px-2.5 py-1.5 text-[11px]' : 'px-3 py-2.5 text-xs'
        }`}
      >
        <Info className="h-3.5 w-3.5 shrink-0" />
        <span>
          {agentSupportsQuota
            ? t('尚未查询配额（点击刷新按需获取）')
            : t('该平台暂不支持远程配额查询')}
        </span>
      </div>
    );
  }

  const updatedLabel = formatQuotaUpdatedAt(quota.updatedAt);

  if (quota.isForbidden) {
    return (
      <div className="space-y-1">
        <div
          className={`flex items-start gap-2 rounded-lg border border-rose-500/30 bg-rose-500/10 text-rose-700 dark:text-rose-300 ${
            compact ? 'px-2.5 py-1.5 text-[11px]' : 'px-3 py-2 text-xs'
          }`}
        >
          <ShieldAlert className="mt-0.5 h-3.5 w-3.5 shrink-0" />
          <span className="break-words font-medium">
            {quota.error || t('账号配额受限或需验证')}
          </span>
        </div>
        {updatedLabel && !compact ? (
          <div className="text-right text-[10px] text-slate-400">
            {updatedLabel}
          </div>
        ) : null}
      </div>
    );
  }

  if (!quota.supported) {
    return (
      <div
        className={`inline-flex items-center gap-1.5 rounded-lg border border-slate-200 bg-slate-100/80 text-slate-500 dark:border-slate-800 dark:bg-slate-900 dark:text-slate-400 ${
          compact ? 'px-2 py-1 text-[11px]' : 'px-3 py-1.5 text-xs'
        }`}
      >
        <Info className="h-3.5 w-3.5 shrink-0" />
        <span>{quota.error || t('该鉴权模式不支持额度查询')}</span>
      </div>
    );
  }

  if (quota.error && quota.windows.length === 0) {
    return (
      <div className="space-y-1">
        <div
          className={`flex items-start gap-2 rounded-lg border border-amber-500/30 bg-amber-500/10 text-amber-700 dark:text-amber-300 ${
            compact ? 'px-2.5 py-1.5 text-[11px]' : 'px-3 py-2 text-xs'
          }`}
        >
          <AlertTriangle className="mt-0.5 h-3.5 w-3.5 shrink-0" />
          <span className="break-words">{quota.error}</span>
        </div>
        {updatedLabel && !compact ? (
          <div className="text-right text-[10px] text-slate-400">
            {updatedLabel}
          </div>
        ) : null}
      </div>
    );
  }

  if (quota.windows.length === 0) {
    return (
      <div className="flex items-center justify-between gap-2 rounded-lg border border-slate-200/80 bg-slate-50/70 px-3 py-2 text-xs text-slate-500 dark:border-slate-800 dark:bg-slate-950/50 dark:text-slate-400">
        <span>{t('暂无配额窗口数据')}</span>
        {updatedLabel ? (
          <span className="text-[10px] text-slate-400">{updatedLabel}</span>
        ) : null}
      </div>
    );
  }

  return (
    <div className={compact ? 'space-y-2' : 'space-y-2.5'}>
      {quota.windows.map((win, idx) => {
        const clamped = Math.max(0, Math.min(100, win.remainingPercent));
        const pctLabel = Number.isInteger(clamped)
          ? `${clamped}%`
          : `${clamped.toFixed(1)}%`;

        const barColor =
          clamped >= 50
            ? 'bg-emerald-500'
            : clamped >= 20
              ? 'bg-amber-500'
              : 'bg-rose-500';

        const pctTextColor =
          clamped >= 50
            ? 'text-emerald-600 dark:text-emerald-400'
            : clamped >= 20
              ? 'text-amber-600 dark:text-amber-400'
              : 'text-rose-600 dark:text-rose-400';

        const countdown = formatResetCountdown(win.resetAt);

        // 036/S2：分组头 —— win.group 相对上一条变化时插入（同组连续不重复；显示名直接用后端字符串，不硬编码）
        const prevGroup =
          idx > 0 ? quota.windows[idx - 1]?.group?.trim() : undefined;
        const currentGroup = win.group?.trim() || undefined;
        const showGroupHeader =
          Boolean(currentGroup) && currentGroup !== prevGroup;

        // 036/S2：detail 展示归一化（仅作用于显示路径；compact 不显示 detail 的既有行为不变）
        const displayDetail = normalizeQuotaDetail(win.detail);

        return (
          <Fragment key={win.id}>
            {showGroupHeader && currentGroup ? (
              <div
                className={`text-[10px] font-semibold uppercase tracking-wider text-slate-500 dark:text-slate-400 ${
                  idx > 0
                    ? compact
                      ? 'mt-1.5 border-t border-slate-200/70 pt-1.5 dark:border-slate-800/80'
                      : 'mt-2.5 border-t border-slate-200/70 pt-2 dark:border-slate-800/80'
                    : ''
                }`}
              >
                {currentGroup}
              </div>
            ) : null}
            <div className="space-y-1">
              <div className="flex items-center justify-between gap-2">
                <div className="min-w-0 flex items-center gap-1.5">
                  <span
                    title={win.detail || win.label}
                    className={`shrink-0 font-medium text-slate-700 dark:text-slate-200 ${
                      compact ? 'text-[11px]' : 'text-xs'
                    }`}
                  >
                    {win.label}
                  </span>
                  {win.detail && !compact ? (
                    <span
                      title={displayDetail ?? win.detail}
                      className="hidden min-w-0 truncate text-[11px] text-slate-400 sm:inline"
                    >
                      · {displayDetail}
                    </span>
                  ) : null}
                </div>

                <div className="flex shrink-0 items-center gap-2">
                  {countdown ? (
                    <span className="inline-flex items-center gap-1 rounded bg-slate-100 px-1.5 py-0.5 text-[10px] font-medium text-slate-500 dark:bg-slate-800/90 dark:text-slate-400">
                      <Clock className="h-2.5 w-2.5" />
                      {countdown}
                    </span>
                  ) : null}
                  <span
                    className={`font-mono font-bold tabular-nums ${pctTextColor} ${
                      compact ? 'text-[11px]' : 'text-xs'
                    }`}
                  >
                    {pctLabel}
                  </span>
                </div>
              </div>

              <div className="h-2 w-full overflow-hidden rounded-full bg-slate-200 dark:bg-slate-800">
                <div
                  className={`h-full rounded-full transition-all duration-300 ${barColor}`}
                  style={{ width: `${clamped}%` }}
                />
              </div>
            </div>
          </Fragment>
        );
      })}

      {quota.error ? (
        <div className="flex items-center gap-1.5 text-[11px] text-amber-600 dark:text-amber-400">
          <AlertTriangle className="h-3 w-3 shrink-0" />
          <span className="truncate">{quota.error}</span>
        </div>
      ) : null}

      {updatedLabel ? (
        <div className="flex justify-end text-[10px] text-slate-400 dark:text-slate-500">
          {updatedLabel}
        </div>
      ) : null}
    </div>
  );
}
