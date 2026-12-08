import {
  GitBranch,
  KeyRound,
  Layers,
  LayoutDashboard,
  Moon,
  RefreshCw,
  Settings,
  Sun,
  TerminalSquare,
} from 'lucide-react';
import { AGENT_ORDER, AGENTS } from '../constants/agents';
import type { AgentKind } from '../types/api';
import { useI18n } from '../i18n';
import { AgentBrandIcon } from './AgentIcons';

export type NavTab = 'overview' | 'profiles' | 'instances' | 'github' | 'settings';

interface SidebarProps {
  activeTab: NavTab;
  activeAgentFilter: AgentKind | 'all';
  onSelectTab: (tab: NavTab) => void;
  onSelectAgent: (agent: AgentKind) => void;
  herdrConnected: boolean | null;
  version: string;
  theme: 'dark' | 'light';
  onToggleTheme: () => void;
  /** 074/S2：平台 → 本机 CLI 是否已安装（undefined = 未探测/探测中，灰点占位）；App 挂载与「↻ 检测」后填充 */
  cliInstalledMap?: Partial<Record<AgentKind, boolean>>;
  /** 074/S2：手动重扫进行中（↻ 图标旋转、按钮禁用防重入） */
  cliScanning?: boolean;
  /** 074/S2：点击「↻ 检测」→ App 调 getOverview({ refresh: true }) 重探并递增 cliScanRevision */
  onScanClis?: () => void;
}

const FOOTER_NAV_ITEMS: {
  id: NavTab;
  label: string;
  icon: typeof LayoutDashboard;
}[] = [
  { id: 'profiles', label: '全部账号库', icon: KeyRound },
  { id: 'instances', label: '应用多开', icon: TerminalSquare },
  // 065/S3（I-048）：独立非 Agent「GitHub 鉴权」入口——物理隔离红线：只进「运维与管理」分区，
  // 绝不放进上方 AI 平台账号（AGENT_ORDER）列表。
  { id: 'github', label: 'GitHub 鉴权', icon: GitBranch },
  { id: 'settings', label: '备份与设置', icon: Settings },
];

export function Sidebar({
  activeTab,
  activeAgentFilter,
  onSelectTab,
  onSelectAgent,
  herdrConnected,
  version,
  theme,
  onToggleTheme,
  cliInstalledMap,
  cliScanning,
  onScanClis,
}: SidebarProps) {
  const { lang, toggleLang, t } = useI18n();
  const isOverviewActive = activeTab === 'overview';

  return (
    <aside className="flex w-full shrink-0 flex-col border-b border-sky-200/80 bg-gradient-to-br from-sky-100/80 via-blue-50/75 to-indigo-100/70 backdrop-blur-xl dark:border-slate-800/90 dark:bg-slate-900/80 dark:bg-none md:sticky md:top-0 md:h-screen md:w-[228px] md:border-b-0 md:border-r">
      {/* Brand Header */}
      <div className="flex shrink-0 items-center justify-between px-4 py-4 md:border-b md:border-sky-200/70 md:dark:border-slate-800/80">
        <div className="flex items-center gap-2.5">
          <div className="flex h-8 w-8 items-center justify-center rounded-lg bg-indigo-600 text-white shadow-sm shadow-indigo-500/30">
            <Layers className="h-4 w-4" />
          </div>
          <div>
            <div className="text-sm font-semibold tracking-tight text-slate-900 dark:text-slate-100">
              Agent Panel
            </div>
            <div className="font-mono text-[10px] text-slate-500 dark:text-slate-400">
              v{version || '0.1.0'}
            </div>
          </div>
        </div>

        {/* Mobile theme toggle */}
        <button
          type="button"
          onClick={onToggleTheme}
          className="rounded-lg border border-sky-200/70 bg-white/65 p-1.5 text-slate-700 hover:bg-white/85 dark:border-slate-800 dark:bg-transparent dark:text-slate-300 dark:hover:bg-slate-800 md:hidden"
          title={theme === 'dark' ? t('切换为浅色主题') : t('切换为深色主题')}
        >
          {theme === 'dark' ? <Sun className="h-4 w-4" /> : <Moon className="h-4 w-4" />}
        </button>
      </div>

      {/* Navigation */}
      <nav className="flex gap-1 overflow-x-auto px-3 pb-3 md:min-h-0 md:flex-1 md:flex-col md:overflow-x-hidden md:overflow-y-auto md:py-3">
        {/* 仪表盘 */}
        <button
          type="button"
          onClick={() => onSelectTab('overview')}
          className={`flex shrink-0 items-center gap-2.5 rounded-lg px-3 py-1.5 text-sm font-medium transition-colors ${
            isOverviewActive
              ? 'bg-white/85 text-blue-700 shadow-sm shadow-sky-900/5 ring-1 ring-sky-200/80 dark:bg-indigo-500/15 dark:text-indigo-300 dark:shadow-none dark:ring-0'
              : 'text-slate-700 hover:bg-white/55 hover:text-slate-900 dark:text-slate-400 dark:hover:bg-slate-800/70 dark:hover:text-slate-100'
          }`}
        >
          <LayoutDashboard
            className={`h-4 w-4 shrink-0 ${
              isOverviewActive
                ? 'text-blue-600 dark:text-indigo-400'
                : 'text-slate-500 dark:text-slate-400'
            }`}
          />
          <span>{t('仪表盘')}</span>
        </button>

        {/* Agent 平台直达列表：标题行左标题 + 右「↻ 检测」手动重扫钮（074/S2，零后台轮询） */}
        <div className="hidden items-center justify-between gap-2 px-3 pb-1 pt-3 text-[11px] font-semibold uppercase tracking-wider text-slate-500/80 dark:text-slate-500 md:flex">
          <span className="min-w-0 truncate">
            {t('AI 平台账号 ({count})', { count: AGENT_ORDER.length })}
          </span>
          <button
            type="button"
            disabled={cliScanning}
            onClick={() => onScanClis?.()}
            title={t('刷新本机 Agent 安装状态')}
            className="inline-flex shrink-0 items-center gap-1 rounded-md px-1.5 py-0.5 text-[10px] font-medium normal-case tracking-normal text-slate-600 transition-colors hover:bg-white/70 hover:text-slate-900 disabled:opacity-50 dark:text-slate-400 dark:hover:bg-slate-800 dark:hover:text-slate-100"
          >
            <RefreshCw className={`h-3 w-3 ${cliScanning ? 'animate-spin' : ''}`} />
            {t('↻ 检测')}
          </button>
        </div>

        {AGENT_ORDER.map((kind) => {
          const meta = AGENTS[kind];
          const active = activeTab === 'profiles' && activeAgentFilter === kind;
          // 074/S2：本机安装态（undefined = 未探测/探测中）
          const cliInstalled = cliInstalledMap?.[kind];
          return (
            <button
              key={kind}
              type="button"
              onClick={() => onSelectAgent(kind)}
              className={`flex shrink-0 items-center justify-between gap-2 rounded-lg px-3 py-1.5 text-[13px] font-medium transition-colors ${
                active
                  ? 'bg-white/85 text-blue-700 shadow-sm shadow-sky-900/5 ring-1 ring-sky-200/80 dark:bg-indigo-500/15 dark:text-indigo-300 dark:shadow-none dark:ring-0'
                  : 'text-slate-700 hover:bg-white/55 hover:text-slate-900 dark:text-slate-400 dark:hover:bg-slate-800/70 dark:hover:text-slate-100'
              }`}
            >
              <span className="flex min-w-0 items-center gap-2.5">
                <AgentBrandIcon agent={kind} size={17} />
                <span className="truncate">{meta.label}</span>
              </span>
              {/* 074/S2：安装态徽章取代旧蓝点（已安装 emerald / 未安装 rose / 探测中灰点占位） */}
              {cliInstalled === true ? (
                <span className="hidden shrink-0 items-center rounded-full bg-emerald-500/15 px-1.5 py-0.5 text-[10px] font-medium text-emerald-700 ring-1 ring-emerald-500/25 dark:bg-emerald-500/15 dark:text-emerald-300 md:inline-flex">
                  {t('已安装')}
                </span>
              ) : cliInstalled === false ? (
                <span className="hidden shrink-0 items-center rounded-full bg-rose-500/12 px-1.5 py-0.5 text-[10px] font-medium text-rose-600 ring-1 ring-rose-500/25 dark:bg-rose-500/15 dark:text-rose-400 md:inline-flex">
                  {t('未安装')}
                </span>
              ) : (
                <span className="hidden h-1.5 w-1.5 shrink-0 rounded-full bg-slate-300 dark:bg-slate-700 md:inline-block" />
              )}
            </button>
          );
        })}

        {/* 管理与工具 */}
        <div className="hidden px-3 pb-1 pt-3 text-[11px] font-semibold uppercase tracking-wider text-slate-500/80 dark:text-slate-500 md:block">
          {t('运维与管理')}
        </div>

        {FOOTER_NAV_ITEMS.map((item) => {
          const Icon = item.icon;
          const active =
            item.id === 'profiles'
              ? activeTab === 'profiles' && activeAgentFilter === 'all'
              : activeTab === item.id;
          return (
            <button
              key={item.id}
              type="button"
              onClick={() => onSelectTab(item.id)}
              className={`flex shrink-0 items-center gap-2.5 rounded-lg px-3 py-1.5 text-sm font-medium transition-colors ${
                active
                  ? 'bg-white/85 text-blue-700 shadow-sm shadow-sky-900/5 ring-1 ring-sky-200/80 dark:bg-indigo-500/15 dark:text-indigo-300 dark:shadow-none dark:ring-0'
                  : 'text-slate-700 hover:bg-white/55 hover:text-slate-900 dark:text-slate-400 dark:hover:bg-slate-800/70 dark:hover:text-slate-100'
              }`}
            >
              <Icon
                className={`h-4 w-4 shrink-0 ${
                  active ? 'text-blue-600 dark:text-indigo-400' : 'text-slate-500 dark:text-slate-400'
                }`}
              />
              {/* 069/S2：FOOTER_NAV_ITEMS 结构保持原样（065 测试锚定字面量），翻译在渲染点进行 */}
              <span>{t(item.label)}</span>
            </button>
          );
        })}
      </nav>

      {/* Footer status & theme toggle */}
      <div className="hidden shrink-0 border-t border-sky-200/70 p-3.5 dark:border-slate-800/80 md:block">
        <div className="mb-3 flex items-center justify-between rounded-lg border border-sky-200/70 bg-white/65 px-3 py-2 dark:border-slate-800 dark:bg-slate-950/70">
          <div className="flex min-w-0 items-center gap-2">
            <span
              className={`h-2 w-2 shrink-0 rounded-full ${
                herdrConnected === true
                  ? 'bg-emerald-500 shadow-[0_0_8px_rgba(16,185,129,0.7)]'
                  : herdrConnected === false
                    ? 'bg-rose-500'
                    : 'bg-slate-400'
              }`}
            />
            <span className="truncate font-mono text-xs text-slate-700 dark:text-slate-300">
              herdr-core
            </span>
          </div>
          <span
            className={`text-[11px] font-medium ${
              herdrConnected === true
                ? 'text-emerald-600 dark:text-emerald-400'
                : herdrConnected === false
                  ? 'text-rose-500'
                  : 'text-slate-400'
            }`}
          >
            {herdrConnected === true
              ? t('已连接')
              : herdrConnected === false
                ? t('未连接')
                : t('检测中')}
          </span>
        </div>

        {/* 069/S2（T243）：侧栏底部轻量语言切换钮（兼容独立访问 /_panel/，双向回写 codinghub:lang） */}
        <button
          type="button"
          onClick={toggleLang}
          title={lang === 'zh' ? 'Switch to English / 切换到英文' : '切换到中文 / Switch to Chinese'}
          className="mb-2 flex w-full items-center justify-between rounded-lg border border-sky-200/70 bg-white/65 px-3 py-2 text-xs font-medium text-slate-700 transition-colors hover:bg-white/85 dark:border-slate-800 dark:bg-transparent dark:text-slate-300 dark:hover:bg-slate-800/70"
        >
          <span>{lang === 'zh' ? '🌐 EN' : '🌐 中文'}</span>
          <span className="font-mono text-[10px] tracking-wide text-slate-400 dark:text-slate-500">
            {lang === 'zh' ? '中文 → EN' : 'EN → 中文'}
          </span>
        </button>

        <button
          type="button"
          onClick={onToggleTheme}
          className="flex w-full items-center justify-between rounded-lg border border-sky-200/70 bg-white/65 px-3 py-2 text-xs font-medium text-slate-700 transition-colors hover:bg-white/85 dark:border-slate-800 dark:bg-transparent dark:text-slate-300 dark:hover:bg-slate-800/70"
        >
          <span>{theme === 'dark' ? t('深色模式') : t('浅色模式')}</span>
          {theme === 'dark' ? (
            <Moon className="h-3.5 w-3.5 text-indigo-400" />
          ) : (
            <Sun className="h-3.5 w-3.5 text-amber-500" />
          )}
        </button>
      </div>
    </aside>
  );
}
