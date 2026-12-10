import { useCallback, useEffect, useState } from 'react';
import { api, ApiError, setUnauthorizedHandler } from './api/client';
import type { AgentKind, CliStatus } from './types/api';
import { AGENT_ORDER, AGENTS } from './constants/agents';
import { useT } from './i18n';
import { AuthTokenModal } from './components/AuthTokenModal';
import { LaunchInstanceModal } from './components/modals/LaunchInstanceModal';
import { Sidebar, type NavTab } from './components/Sidebar';
import { ToastProvider, useToast } from './components/Toast';
import { InstancesPage } from './pages/InstancesPage';
import { GitHubAccountsPage } from './pages/GitHubAccountsPage';
import { clearOverviewCache, OverviewPage } from './pages/OverviewPage';
import { ProfilesPage } from './pages/ProfilesPage';
import { SettingsPage } from './pages/SettingsPage';

const THEME_STORAGE_KEY = 'agent_panel_theme';

function getInitialTheme(): 'dark' | 'light' {
  try {
    const saved = localStorage.getItem(THEME_STORAGE_KEY);
    if (saved === 'light' || saved === 'dark') {
      return saved;
    }
  } catch {
    // ignore
  }
  return 'dark';
}

function AppContent() {
  const [theme, setTheme] = useState<'dark' | 'light'>(getInitialTheme);
  const [activeTab, setActiveTab] = useState<NavTab>('overview');
  const [profileFilter, setProfileFilter] = useState<AgentKind | 'all'>('all');
  const t = useT();
  const toast = useToast();

  const [herdrConnected, setHerdrConnected] = useState<boolean | null>(null);
  const [authEnabled, setAuthEnabled] = useState<boolean | null>(null);
  const [version, setVersion] = useState('0.2.0');

  // 074/S2：侧栏安装态徽章数据源——平台 → 本机 CLI 是否安装（undefined = 未探测/探测中，灰点占位）；
  // 挂载静默拉一次总览（读后端永久内存缓存 0ms）填充；「↻ 检测」手动重扫后更新并递增 cliScanRevision
  // 触发 Overview/Profiles 轻量重拉 profiles（新自动建出的内置宿主卡即刻呈现）。
  const [cliInstalledMap, setCliInstalledMap] = useState<
    Partial<Record<AgentKind, boolean>>
  >({});
  const [cliScanning, setCliScanning] = useState(false);
  const [cliScanRevision, setCliScanRevision] = useState(0);

  const [tokenModalOpen, setTokenModalOpen] = useState(false);
  const [tokenRevision, setTokenRevision] = useState(0);
  const [launchModal, setLaunchModal] = useState<{
    open: boolean;
    agent: AgentKind;
    profileId?: string;
  }>({ open: false, agent: 'claude' });
  const [instancesRefreshSignal, setInstancesRefreshSignal] = useState(0);
  const [pageReloadKey, setPageReloadKey] = useState(0);

  useEffect(() => {
    const root = document.documentElement;
    if (theme === 'dark') {
      root.classList.add('dark');
    } else {
      root.classList.remove('dark');
    }
    try {
      localStorage.setItem(THEME_STORAGE_KEY, theme);
    } catch {
      // ignore
    }
  }, [theme]);

  useEffect(() => {
    setUnauthorizedHandler(() => {
      clearOverviewCache();
      setTokenModalOpen(true);
    });
    return () => setUnauthorizedHandler(null);
  }, []);

  const fetchHealth = useCallback(() => {
    api
      .getHealth()
      .then((h) => {
        setHerdrConnected(h.herdrConnected);
        if (h.version) setVersion(h.version);
        if (typeof h.authEnabled === 'boolean') {
          setAuthEnabled(h.authEnabled);
        }
      })
      .catch(() => {
        // Handled by active page requests or 401 modal
      });
  }, []);

  useEffect(() => {
    fetchHealth();
  }, [fetchHealth]);

  const handleHealthSync = useCallback((connected: boolean, ver: string) => {
    setHerdrConnected(connected);
    if (ver) setVersion(ver);
  }, []);

  /** 074/S2：overview.clis → cliInstalledMap 投影（按 AGENTS[kind].binary 小写 / name 匹配，与各页 findCli 同源规则） */
  const applyCliInstalledMap = useCallback((clis: CliStatus[]) => {
    const next: Partial<Record<AgentKind, boolean>> = {};
    for (const kind of AGENT_ORDER) {
      const binary = AGENTS[kind].binary.toLowerCase();
      const cli = clis.find(
        (c) =>
          c.name.toLowerCase() === kind || c.binary.toLowerCase() === binary,
      );
      if (cli) next[kind] = cli.installed;
    }
    setCliInstalledMap(next);
  }, []);

  // 074/S2：挂载静默拉一次总览填充侧栏安装徽章映射（后端启动已预热永久缓存，0ms 秒回）；
  // 失败静默——侧栏维持灰点占位，页面自身总览请求会经 onOverviewSync 复用补齐
  useEffect(() => {
    api
      .getOverview()
      .then((data) => applyCliInstalledMap(data.clis))
      .catch(() => {
        // 静默失败：不弹 toast，由页面自身请求兜底
      });
  }, [applyCliInstalledMap]);

  /** 074/S2：侧栏「↻ 检测」——手动重扫本机 Agent CLI 安装态（防重入；唯一重探入口，零后台轮询） */
  const handleScanClis = useCallback(async () => {
    if (cliScanning) return;
    setCliScanning(true);
    try {
      const data = await api.getOverview({ refresh: true });
      applyCliInstalledMap(data.clis);
      setHerdrConnected(data.herdr.connected);
      if (data.version) setVersion(data.version);
      // 递增修订号：Overview/Profiles 静默轻拉 profiles，即刻呈现新自动建出的内置宿主卡
      setCliScanRevision((r) => r + 1);
    } catch (err) {
      const msg =
        err instanceof ApiError ? err.message : t('无法获取系统总览数据');
      toast.error(t('加载总览失败'), msg);
    } finally {
      setCliScanning(false);
    }
  }, [applyCliInstalledMap, cliScanning, t, toast]);

  /** 074/S2：OverviewPage 路 B 总览到货后复用同一份 clis 更新侧栏徽章（免重复请求） */
  const handleOverviewSync = useCallback(
    (clis: CliStatus[]) => {
      applyCliInstalledMap(clis);
    },
    [applyCliInstalledMap],
  );

  const handleNavigateProfiles = useCallback((agent: AgentKind) => {
    setProfileFilter(agent);
    setActiveTab('profiles');
  }, []);

  const handleOpenLaunchModal = useCallback(
    (agent: AgentKind = 'claude', profileId?: string) => {
      setLaunchModal({ open: true, agent, profileId });
    },
    [],
  );

  return (
    <div className="min-h-screen bg-transparent text-slate-900 dark:bg-slate-950 dark:text-slate-100 md:flex">
      <Sidebar
        activeTab={activeTab}
        activeAgentFilter={profileFilter}
        onSelectTab={(tab) => {
          if (tab === 'profiles') {
            setProfileFilter('all');
          }
          setActiveTab(tab);
        }}
        onSelectAgent={handleNavigateProfiles}
        herdrConnected={herdrConnected}
        version={version}
        theme={theme}
        onToggleTheme={() => setTheme((t) => (t === 'dark' ? 'light' : 'dark'))}
        cliInstalledMap={cliInstalledMap}
        cliScanning={cliScanning}
        onScanClis={handleScanClis}
      />

      <main className="min-w-0 flex-1 px-4 py-6 sm:px-6 lg:px-8">
        <div className="mx-auto max-w-6xl" key={pageReloadKey}>
          {activeTab === 'overview' ? (
            <OverviewPage
              onNavigateProfiles={handleNavigateProfiles}
              onLaunchInstance={(agent, profileId) =>
                handleOpenLaunchModal(agent, profileId)
              }
              onHealthSync={handleHealthSync}
              onOverviewSync={handleOverviewSync}
              cliScanRevision={cliScanRevision}
            />
          ) : activeTab === 'profiles' ? (
            <ProfilesPage
              initialFilter={profileFilter}
              onLaunchWithProfile={(agent, profileId) =>
                handleOpenLaunchModal(agent, profileId)
              }
              cliScanRevision={cliScanRevision}
            />
          ) : activeTab === 'instances' ? (
            <InstancesPage
              onOpenLaunchModal={() => handleOpenLaunchModal('claude')}
              refreshSignal={instancesRefreshSignal}
            />
          ) : activeTab === 'github' ? (
            // 065/S3（I-048）：独立非 Agent「GitHub 鉴权」页（与 Copilot/Agent 页面物理隔离）
            <GitHubAccountsPage key={`github-${pageReloadKey}`} />
          ) : (
            <SettingsPage
              authEnabled={authEnabled}
              tokenRevision={tokenRevision}
              onOpenAuthModal={() => setTokenModalOpen(true)}
              onRefreshHealth={fetchHealth}
              onTokenCleared={() => {
                clearOverviewCache();
                setTokenRevision((r) => r + 1);
              }}
            />
          )}
        </div>
      </main>

      <LaunchInstanceModal
        open={launchModal.open}
        initialAgent={launchModal.agent}
        initialProfileId={launchModal.profileId}
        onClose={() => setLaunchModal((prev) => ({ ...prev, open: false }))}
        onLaunched={() => {
          setInstancesRefreshSignal((s) => s + 1);
          setActiveTab('instances');
        }}
      />

      <AuthTokenModal
        open={tokenModalOpen}
        onClose={() => setTokenModalOpen(false)}
        onCleared={() => {
          clearOverviewCache();
          setTokenRevision((r) => r + 1);
        }}
        onSaved={() => {
          setTokenModalOpen(false);
          setTokenRevision((r) => r + 1);
          fetchHealth();
          setPageReloadKey((k) => k + 1);
        }}
      />
    </div>
  );
}

export default function App() {
  return (
    <ToastProvider>
      <AppContent />
    </ToastProvider>
  );
}
