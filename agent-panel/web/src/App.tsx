import { useCallback, useEffect, useState } from 'react';
import { api, setUnauthorizedHandler } from './api/client';
import type { AgentKind } from './types/api';
import { AuthTokenModal } from './components/AuthTokenModal';
import { LaunchInstanceModal } from './components/modals/LaunchInstanceModal';
import { Sidebar, type NavTab } from './components/Sidebar';
import { ToastProvider } from './components/Toast';
import { InstancesPage } from './pages/InstancesPage';
import { GitHubAccountsPage } from './pages/GitHubAccountsPage';
import { OverviewPage } from './pages/OverviewPage';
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

  const [herdrConnected, setHerdrConnected] = useState<boolean | null>(null);
  const [authEnabled, setAuthEnabled] = useState<boolean | null>(null);
  const [version, setVersion] = useState('0.2.0');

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
            />
          ) : activeTab === 'profiles' ? (
            <ProfilesPage
              initialFilter={profileFilter}
              onLaunchWithProfile={(agent, profileId) =>
                handleOpenLaunchModal(agent, profileId)
              }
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
              onTokenCleared={() => setTokenRevision((r) => r + 1)}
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
        onCleared={() => setTokenRevision((r) => r + 1)}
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
