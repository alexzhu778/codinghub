import React, { useCallback, useEffect, useRef, useState } from 'react';
import {
  AlertCircle,
  ArrowRight,
  Check,
  CheckCircle2,
  ClipboardPaste,
  Copy,
  ExternalLink,
  Globe,
  Info,
  KeyRound,
  Loader2,
  RefreshCw,
  RotateCcw,
  Terminal,
  X,
} from 'lucide-react';
import { api, ApiError } from '../../api/client';
import { AGENT_ORDER, AGENTS, formatDateTime } from '../../constants/agents';
import type {
  AgentKind,
  AntigravityAccountMode,
  AntigravityAccountResponse,
  ProfileSummary,
  StartOAuthResponse,
  ZeroCopyAccountMode,
  ZeroCopyAccountResponse,
} from '../../types/api';
import { copyTextToClipboard } from '../../utils/clipboard';
import { AgentBrandIcon } from '../AgentIcons';
import { useToast } from '../Toast';
import { useT } from '../../i18n';

interface OAuthLoginModalProps {
  open: boolean;
  initialAgent?: AgentKind;
  onClose: () => void;
  onSuccess: (profile: ProfileSummary) => void;
}

// 063/D-017（T218）：五平台统一纯零拷贝向导——ModalTab 不再有 'zero_copy' 标签页，
// 五家零拷贝平台独占渲染向导；OAUTH_AGENT_ORDER 收录零拷贝平台 + 其余支持凭据导入的平台
type ModalTab = 'web' | 'paste';

const OAUTH_AGENT_ORDER: AgentKind[] = AGENT_ORDER.filter(
  (kind) =>
    AGENTS[kind].supportsZeroCopyAccountDir === true ||
    AGENTS[kind].supportsOAuthImport,
);

const PASTE_HINTS: Record<AgentKind, { fileHint: string; placeholder: string }> = {
  antigravity: {
    fileHint: 'Antigravity 采用每账号独立目录 + 原版 agy 登录（零 token 拷贝），请使用上方向导',
    placeholder: '',
  },
  claude: {
    fileHint: '粘贴 ~/.claude/.credentials.json 的完整 JSON 内容',
    placeholder:
      '{\n  "claudeAiOauth": {\n    "accessToken": "sk-ant-oat01-...",\n    "refreshToken": "sk-ant-ort01-..."\n  }\n}',
  },
  codex: {
    fileHint: '粘贴 ~/.codex/auth.json 的完整 JSON 内容',
    placeholder:
      '{\n  "auth_mode": "chatgpt",\n  "tokens": {\n    "access_token": "...",\n    "refresh_token": "..."\n  }\n}',
  },
  gemini: {
    fileHint: '粘贴 ~/.gemini/oauth_creds.json 的完整 JSON 内容',
    placeholder:
      '{\n  "access_token": "ya29...",\n  "refresh_token": "1//0g...",\n  "scope": "..."\n}',
  },
  copilot: {
    fileHint: '粘贴 ~/.copilot/oauth_token.json 或含 gho_ Token 的 JSON 内容',
    placeholder:
      '{\n  "oauth_token": "gho_...",\n  "user": "github-username"\n}',
  },
  grok: {
    fileHint: '粘贴 ~/.grok/auth.json 的完整 JSON 内容',
    placeholder:
      '{\n  "access_token": "...",\n  "refresh_token": "..."\n}',
  },
  zcode: {
    fileHint: '粘贴 ~/.zcode/v2/credentials.json 的完整 JSON 内容',
    placeholder:
      '{\n  "access_token": "...",\n  "refresh_token": "..."\n}',
  },
  kimi: {
    fileHint: '粘贴 ~/.kimi/credentials.json 的完整 JSON 内容',
    placeholder:
      '{\n  "access_token": "...",\n  "refresh_token": "..."\n}',
  },
  devin: {
    fileHint: '粘贴 ~/.local/share/devin/credentials.toml 或 JSON 凭据内容',
    placeholder:
      '{\n  "access_token": "...",\n  "refresh_token": "..."\n}',
  },
  muse: {
    fileHint: '粘贴 ~/.config/muse/auth.json 的完整 JSON 内容',
    placeholder:
      '{\n  "access_token": "...",\n  "token_type": "Bearer"\n}',
  },
  pi: {
    fileHint: '粘贴 ~/.pi/agent/auth.json（推荐直接新建 API 预设或导入本机快照）',
    placeholder:
      '{\n  "anthropic": { "type": "api_key", "key": "sk-ant-..." }\n}',
  },
  omp: {
    fileHint: '粘贴 ~/.omp/agent/auth.json（推荐直接新建 API 预设或导入本机快照）',
    placeholder:
      '{\n  "anthropic": { "type": "api_key", "key": "sk-ant-..." }\n}',
  },
  opencode: {
    fileHint: 'OpenCode 属于 API-First 平台，推荐直接新建 API 预设（~/.config/opencode/opencode.json(c)）',
    placeholder:
      '{\n  "provider": { "custom": { "options": { "baseURL": "...", "apiKey": "..." } } }\n}',
  },
};

const WEB_OAUTH_DESCRIPTIONS: Partial<Record<AgentKind, string>> = {
  codex:
    '通过 OpenAI 官方授权页登录 Codex CLI，支持本机自动回调与局域网回调 URL 粘贴。',
  claude:
    '通过 Anthropic 官方授权页登录 Claude Code，完成授权后复制页面展示的 code#state 即可入库。',
  copilot:
    '通过 GitHub 官方 Device Flow 登录 GitHub Copilot，复制设备验证码并在 GitHub 页面确认授权即可入库。',
};

const NON_WEB_OAUTH_GUIDANCE: Partial<
  Record<AgentKind, { title: string; body: string; ctaLabel: string }>
> = {
  gemini: {
    title: 'Gemini CLI 推荐使用凭据导入或本机快照',
    body: 'Google Gemini CLI 使用内置交互式终端登录。若你已获取 oauth_creds.json，可直接切换到右侧「粘贴 OAuth 凭据」导入；或者先在本机执行 gemini 登录后，再通过「导入本机当前鉴权」归档。',
    ctaLabel: '切换到粘贴 oauth_creds.json',
  },
  grok: {
    title: 'Grok CLI 推荐使用凭据导入或本机快照',
    body: 'Grok CLI 请先在终端完成登录或导出 ~/.grok/auth.json，然后切换到右侧「粘贴 OAuth 凭据」导入，或使用「导入本机当前鉴权」/「新建 API 预设（XAI_API_KEY）」。',
    ctaLabel: '切换到粘贴 auth.json',
  },
  zcode: {
    title: 'ZCode 推荐使用凭据导入或本机快照',
    body: 'ZCode Desktop 与 CLI 共享 ~/.zcode/v2/credentials.json。你可以切换到右侧「粘贴 OAuth 凭据」导入该凭据文件，或直接通过「导入本机当前鉴权」捕获。',
    ctaLabel: '切换到粘贴 credentials.json',
  },
  kimi: {
    title: 'Kimi CLI 推荐使用凭据导入或本机快照',
    body: '请先在本机执行 kimi 完成终端登录，再通过「导入本机当前鉴权」捕获 ~/.kimi/credentials.json，或切换到右侧「粘贴 OAuth 凭据」导入。',
    ctaLabel: '切换到粘贴 credentials.json',
  },
  devin: {
    title: 'Devin CLI 推荐使用凭据导入或本机快照',
    body: 'Devin CLI 使用 ~/.local/share/devin/credentials.toml 保存登录态。你可以切换到右侧「粘贴 OAuth 凭据」导入，或通过「导入本机当前鉴权」直接归档。',
    ctaLabel: '切换到粘贴凭据内容',
  },
  muse: {
    title: 'Muse Code 推荐使用凭据导入或本机快照',
    body: 'Muse Code 使用 ~/.config/muse/auth.json 或 META_API_KEY。你可以切换到右侧「粘贴 OAuth 凭据」导入，或使用「导入本机当前鉴权」捕获。',
    ctaLabel: '切换到粘贴 auth.json',
  },
  pi: {
    title: 'Pi 属于 API-First 平台，无需 OAuth 网页登录',
    body: 'Pi (@mariozechner/pi-coding-agent) 以多厂商 API 预设（~/.pi/agent/models.json）与本机快照为主，建议关闭此弹窗后点击「新建 API 预设」或「导入本机当前鉴权」。',
    ctaLabel: '关闭并前往配置',
  },
  omp: {
    title: 'OMP (oh-my-pi) 属于 API-First 平台，无需 OAuth 网页登录',
    body: 'OMP 以多厂商 API 预设（~/.omp/agent/models.json）与本机快照为主，建议关闭此弹窗后点击「新建 API 预设」或「导入本机当前鉴权」。',
    ctaLabel: '关闭并前往配置',
  },
  opencode: {
    title: 'OpenCode 属于 API-First 平台，无需 OAuth 网页登录',
    body: 'OpenCode CLI 以多厂商 provider 预设（~/.config/opencode/opencode.json(c)）为主，建议关闭此弹窗后点击「新建 API 预设」或「导入本机当前鉴权」。',
    ctaLabel: '关闭并前往配置',
  },
};

function parseTags(raw: string): string[] | undefined {
  const tags = raw
    .split(',')
    .map((s) => s.trim())
    .filter(Boolean);
  return tags.length > 0 ? tags : undefined;
}

export function OAuthLoginModal({
  open,
  initialAgent = 'antigravity',
  onClose,
  onSuccess,
}: OAuthLoginModalProps) {
  const toast = useToast();
  const t = useT();

  const [activeTab, setActiveTab] = useState<ModalTab>('web');
  const [agent, setAgent] = useState<AgentKind>(initialAgent);

  // Shared metadata inputs
  const [name, setName] = useState('');
  const [tagsInput, setTagsInput] = useState('oauth');
  const [notes, setNotes] = useState('');

  // Tab 1 (Web OAuth) state
  const [session, setSession] = useState<StartOAuthResponse | null>(null);
  const [callbackInput, setCallbackInput] = useState('');
  const [starting, setStarting] = useState(false);
  const [checking, setChecking] = useState(false);
  const [completing, setCompleting] = useState(false);
  const [copiedUrl, setCopiedUrl] = useState(false);
  const [copiedCode, setCopiedCode] = useState(false);

  // Tab 2 (Paste Token / JSON) state
  const [rawJson, setRawJson] = useState('');
  const [importing, setImporting] = useState(false);

  // Antigravity 合规账号向导 state（agent === 'antigravity' 时独占渲染；S4·D-015 方案 A1）
  const [agyMode, setAgyMode] = useState<AntigravityAccountMode>('isolated');
  const [agyCreating, setAgyCreating] = useState(false);
  const [agyCreated, setAgyCreated] = useState<AntigravityAccountResponse | null>(null);
  const [agyLaunching, setAgyLaunching] = useState(false);
  const [agyCopiedCommand, setAgyCopiedCommand] = useState(false);

  // 零拷贝独立账号向导 state（S4·060/D-017：claude 全量接管渲染；codex/kimi/grok 作为
  // 「独立账号目录（零拷贝 · 推荐）」标签页；走通用 /profiles/accounts + /login-terminal）
  const [zcMode, setZcMode] = useState<ZeroCopyAccountMode>('isolated');
  const [zcImportHost, setZcImportHost] = useState(false);
  const [zcCreating, setZcCreating] = useState(false);
  const [zcCreated, setZcCreated] = useState<ZeroCopyAccountResponse | null>(null);
  const [zcLaunching, setZcLaunching] = useState(false);
  const [zcCopiedCommand, setZcCopiedCommand] = useState(false);

  const [errorMsg, setErrorMsg] = useState<string | null>(null);
  const activeSessionIdRef = useRef<string | null>(null);

  const releaseSessionQuietly = useCallback((sessionId: string | null) => {
    if (!sessionId) return;
    activeSessionIdRef.current = null;
    api.cancelOAuth(sessionId).catch(() => {
      // Ignore cleanup errors on already-finished or expired sessions
    });
  }, []);

  useEffect(() => {
    if (open) {
      // 063（T218）：仅支持凭据导入的平台（!supportsWebOAuth）默认落到「粘贴」标签
      setActiveTab(AGENTS[initialAgent].supportsWebOAuth ? 'web' : 'paste');
      setAgent(initialAgent);
      setName('');
      setTagsInput('oauth');
      setNotes('');
      setSession(null);
      setCallbackInput('');
      setCopiedUrl(false);
      setCopiedCode(false);
      setAgyMode('isolated');
      setAgyCreating(false);
      setAgyCreated(null);
      setAgyLaunching(false);
      setAgyCopiedCommand(false);
      setZcMode('isolated');
      setZcImportHost(false);
      setZcCreating(false);
      setZcCreated(null);
      setZcLaunching(false);
      setZcCopiedCommand(false);
      setRawJson('');
      setErrorMsg(null);
      activeSessionIdRef.current = null;
    } else if (activeSessionIdRef.current) {
      releaseSessionQuietly(activeSessionIdRef.current);
    }
  }, [open, initialAgent, releaseSessionQuietly]);

  useEffect(() => {
    return () => {
      if (activeSessionIdRef.current) {
        api.cancelOAuth(activeSessionIdRef.current).catch(() => {});
        activeSessionIdRef.current = null;
      }
    };
  }, []);

  if (!open) return null;

  const busy =
    starting ||
    checking ||
    completing ||
    importing ||
    agyCreating ||
    agyLaunching ||
    zcCreating ||
    zcLaunching;
  const agentMeta = AGENTS[agent];
  const isApiFirst = agentMeta.authStyle === 'api_first';
  const isAntigravity = agent === 'antigravity';
  const agyHostDefault = agyCreated
    ? (agyCreated.isHostDefault ?? agyMode === 'host_default')
    : false;
  // 063/D-017（T218）：五家零拷贝平台（antigravity/claude/codex/kimi/grok）统一独占渲染
  // 零拷贝账号向导——顶部旧「OAuth 网页登录 / 粘贴凭据」标签栏对五家不再渲染
  const isZeroCopyAgent = agentMeta.supportsZeroCopyAccountDir === true;
  const zcHostDefault = zcCreated
    ? (zcCreated.isHostDefault ?? zcMode === 'host_default')
    : false;

  const handleClose = () => {
    if (busy) return;
    releaseSessionQuietly(activeSessionIdRef.current);
    setSession(null);
    onClose();
  };

  const handleSelectAgent = (next: AgentKind) => {
    if (session || agyCreated || zcCreated) return;
    setAgent(next);
    // 063（T218）：切换平台时按「是否支持 Web OAuth」重置标签（仅凭据导入平台落 paste）
    setActiveTab(AGENTS[next].supportsWebOAuth ? 'web' : 'paste');
    setErrorMsg(null);
  };

  const handleResetSession = () => {
    if (busy) return;
    releaseSessionQuietly(activeSessionIdRef.current);
    setSession(null);
    setCallbackInput('');
    setCopiedUrl(false);
    setCopiedCode(false);
    setErrorMsg(null);
  };

  const handleStartOAuth = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!agentMeta.supportsWebOAuth) return;

    setErrorMsg(null);
    setStarting(true);
    try {
      const started = await api.startOAuth({
        agent,
        name: name.trim() || undefined,
        tags: parseTags(tagsInput),
        notes: notes.trim() || undefined,
      });
      activeSessionIdRef.current = started.sessionId;
      setSession(started);
      setCallbackInput('');
      setCopiedUrl(false);
      setCopiedCode(false);
    } catch (err) {
      const msg = err instanceof ApiError ? err.message : t('无法生成 OAuth 授权会话');
      setErrorMsg(msg);
      toast.error(t('发起 OAuth 登录失败'), msg);
    } finally {
      setStarting(false);
    }
  };

  const handleCopyAuthUrl = async () => {
    if (!session?.authUrl) return;
    try {
      const ok = await copyTextToClipboard(session.authUrl);
      if (ok) {
        setCopiedUrl(true);
        toast.success(t('已复制官方授权链接'));
        window.setTimeout(() => setCopiedUrl(false), 2000);
      } else {
        toast.error(t('复制失败'), t('请点击下方完整链接框（会自动全选）按 Ctrl+C 复制'));
      }
    } catch {
      toast.error(t('复制失败'), t('请点击下方完整链接框（会自动全选）按 Ctrl+C 复制'));
    }
  };

  const handleCopyDeviceCode = async () => {
    if (!session?.redirectUri) return;
    try {
      const ok = await copyTextToClipboard(session.redirectUri);
      if (ok) {
        setCopiedCode(true);
        toast.success(t('已复制设备验证码'), session.redirectUri);
        window.setTimeout(() => setCopiedCode(false), 2000);
      } else {
        toast.error(t('复制失败'), t('请手动选中设备验证码按 Ctrl+C 复制'));
      }
    } catch {
      toast.error(t('复制失败'), t('请手动选中设备验证码按 Ctrl+C 复制'));
    }
  };

  const handleCheckSession = async () => {
    if (!session) return;
    setErrorMsg(null);
    setChecking(true);
    try {
      const res = await api.getOAuthSession(session.sessionId);
      if (res.status === 'completed' && res.profile) {
        activeSessionIdRef.current = null;
        toast.success(
          t('OAuth 登录成功并已入库'),
          `${AGENTS[res.profile.agent].label} · ${res.profile.name}`,
        );
        onSuccess(res.profile);
        setSession(null);
        onClose();
      } else if (res.status === 'failed') {
        const msg = res.error || t('授权会话失败，请重新生成授权会话');
        setErrorMsg(msg);
        toast.error(t('OAuth 授权失败'), msg);
      } else if (session.mode === 'device_code') {
        toast.info(
          t('尚未完成 GitHub Device 授权'),
          t('请确认已在 GitHub 页面输入设备验证码并点击 Authorize，完成后再次点击检查'),
        );
      } else {
        toast.info(
          t('尚未收到本机自动回调'),
          t('请确认已在浏览器完成登录；如通过局域网访问，请粘贴跳转后的完整 URL 完成入库'),
        );
      }
    } catch (err) {
      const msg = err instanceof ApiError ? err.message : t('查询 OAuth 状态失败');
      setErrorMsg(msg);
      toast.error(t('查询失败'), msg);
    } finally {
      setChecking(false);
    }
  };

  const handleCompleteOAuth = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!session) return;

    const trimmedInput = callbackInput.trim();
    if (!trimmedInput) {
      toast.warning(
        session.mode === 'code_state'
          ? t('请先粘贴官方页面显示的 code#state')
          : session.mode === 'device_code'
            ? t('请先粘贴 gho_ Token（或点击「检查是否已自动完成」）')
            : t('请先粘贴授权后跳转的完整回调 URL'),
      );
      return;
    }

    setErrorMsg(null);
    setCompleting(true);
    try {
      const profile = await api.completeOAuth(session.sessionId, {
        callbackInput: trimmedInput,
        name: name.trim() || undefined,
        tags: parseTags(tagsInput),
        notes: notes.trim() || undefined,
      });
      activeSessionIdRef.current = null;
      toast.success(
        t('OAuth 换票并入库成功'),
        `${AGENTS[profile.agent].label} · ${profile.name}`,
      );
      onSuccess(profile);
      setSession(null);
      onClose();
    } catch (err) {
      const msg = err instanceof ApiError ? err.message : t('OAuth 换票入库失败');
      setErrorMsg(msg);
      toast.error(t('换票失败'), msg);
    } finally {
      setCompleting(false);
    }
  };

  const handleImportPaste = async (e: React.FormEvent) => {
    e.preventDefault();
    if (isApiFirst || isAntigravity) return;
    setErrorMsg(null);

    if (!rawJson.trim()) {
      toast.warning(t('请粘贴完整的 OAuth 凭据内容'));
      return;
    }

    setImporting(true);
    try {
      const profile = await api.importOAuthProfile({
        agent,
        name: name.trim() || undefined,
        rawJson: rawJson.trim(),
        tags: parseTags(tagsInput),
        notes: notes.trim() || undefined,
      });
      toast.success(
        t('已导入 OAuth 凭据并加密保存'),
        `${AGENTS[profile.agent].label} · ${profile.name}`,
      );
      onSuccess(profile);
      onClose();
    } catch (err) {
      const msg = err instanceof ApiError ? err.message : t('导入 OAuth 凭据失败');
      setErrorMsg(msg);
      toast.error(t('导入失败'), msg);
    } finally {
      setImporting(false);
    }
  };

  // ===== Antigravity 合规账号向导（S4·D-015 方案 A1：每账号独立 HOME + 原版 agy 登录） =====

  const handleCreateAntigravityAccount = async () => {
    if (!name.trim()) {
      toast.warning(t('请填写账号名称'));
      return;
    }
    setErrorMsg(null);
    setAgyCreating(true);
    try {
      const created = await api.createAntigravityAccount({
        name: name.trim(),
        mode: agyMode,
        tags: parseTags(tagsInput),
        notes: notes.trim() || undefined,
      });
      setAgyCreated(created);
      onSuccess(created.profile);
      const hostDefault = created.isHostDefault ?? agyMode === 'host_default';
      toast.success(
        hostDefault
          ? t('已绑定本机默认 Antigravity 账号')
          : t('独立 Antigravity 副号已创建'),
        `${AGENTS.antigravity.label} · ${created.profile?.name ?? name.trim()}`,
      );
    } catch (err) {
      const msg =
        err instanceof ApiError ? err.message : t('创建 Antigravity 账号失败');
      setErrorMsg(msg);
      toast.error(t('创建失败'), msg);
    } finally {
      setAgyCreating(false);
    }
  };

  const handleCopyAgyLoginCommand = async () => {
    const command = agyCreated?.loginCommand;
    if (!command) return;
    try {
      const ok = await copyTextToClipboard(command);
      if (ok) {
        setAgyCopiedCommand(true);
        toast.success(t('已复制原版 agy 登录命令'));
        window.setTimeout(() => setAgyCopiedCommand(false), 2000);
      } else {
        toast.error(t('复制失败'), t('请手动选中命令文本按 Ctrl+C 复制'));
      }
    } catch {
      toast.error(t('复制失败'), t('请手动选中命令文本按 Ctrl+C 复制'));
    }
  };

  const handleLaunchAgyLoginTerminal = async () => {
    const profileId = agyCreated?.profile?.id;
    if (!profileId) return;
    setErrorMsg(null);
    setAgyLaunching(true);
    try {
      const res = await api.launchAntigravityLoginTerminal(profileId);
      toast.success(
        t('已启动原版 agy 登录终端'),
        res.terminal || res.loginCommand || t('请在弹出的终端中完成官方登录'),
      );
    } catch (err) {
      const msg = err instanceof ApiError ? err.message : t('拉起登录终端失败');
      setErrorMsg(msg);
      toast.error(t('启动失败'), msg);
    } finally {
      setAgyLaunching(false);
    }
  };

  const handleCompleteAgyWizard = () => {
    setAgyCreated(null);
    onClose();
  };

  // ===== 零拷贝独立账号向导（S4·060/D-017：claude/codex/kimi/grok 通用固定目录 + 原版 CLI 登录） =====

  const handleCreateZeroCopyAccount = async () => {
    if (!name.trim()) {
      toast.warning(t('请填写账号名称'));
      return;
    }
    setErrorMsg(null);
    setZcCreating(true);
    try {
      const created = await api.createZeroCopyAccount({
        agent,
        name: name.trim(),
        mode: zcMode,
        importHostCredentials:
          zcMode === 'isolated' ? zcImportHost : undefined,
        tags: parseTags(tagsInput),
        notes: notes.trim() || undefined,
      });
      setZcCreated(created);
      onSuccess(created.profile);
      const hostDefault = created.isHostDefault ?? zcMode === 'host_default';
      toast.success(
        hostDefault
          ? t('已绑定本机默认 {label} 账号', { label: agentMeta.label })
          : t('独立 {label} 副号已创建', { label: agentMeta.label }),
        `${agentMeta.label} · ${created.profile?.name ?? name.trim()}`,
      );
    } catch (err) {
      const msg =
        err instanceof ApiError ? err.message : t('创建 {label} 账号失败', { label: agentMeta.label });
      setErrorMsg(msg);
      toast.error(t('创建失败'), msg);
    } finally {
      setZcCreating(false);
    }
  };

  const handleCopyZcLoginCommand = async () => {
    const command = zcCreated?.loginCommand;
    if (!command) return;
    try {
      const ok = await copyTextToClipboard(command);
      if (ok) {
        setZcCopiedCommand(true);
        toast.success(t('已复制原版 {binary} 登录命令', { binary: agentMeta.binary }));
        window.setTimeout(() => setZcCopiedCommand(false), 2000);
      } else {
        toast.error(t('复制失败'), t('请手动选中命令文本按 Ctrl+C 复制'));
      }
    } catch {
      toast.error(t('复制失败'), t('请手动选中命令文本按 Ctrl+C 复制'));
    }
  };

  const handleLaunchZcLoginTerminal = async () => {
    const profileId = zcCreated?.profile?.id;
    if (!profileId) return;
    setErrorMsg(null);
    setZcLaunching(true);
    try {
      const res = await api.launchAccountLoginTerminal(profileId);
      toast.success(
        t('已启动原版 {binary} 登录终端', { binary: agentMeta.binary }),
        res.terminal || res.loginCommand || t('请在弹出的终端中完成官方登录'),
      );
    } catch (err) {
      const msg = err instanceof ApiError ? err.message : t('拉起登录终端失败');
      setErrorMsg(msg);
      toast.error(t('启动失败'), msg);
    } finally {
      setZcLaunching(false);
    }
  };

  const handleCompleteZcWizard = () => {
    setZcCreated(null);
    onClose();
  };

  const guidance = NON_WEB_OAUTH_GUIDANCE[agent] ?? {
    title: t('{label} 推荐使用凭据导入或本机快照', { label: agentMeta.label }),
    body: t('请先在本地完成 {label} 认证，然后切换到右侧「粘贴 OAuth 凭据」导入凭据文件（{paths}），或使用「导入本机当前鉴权」。', { label: agentMeta.label, paths: agentMeta.defaultAuthPaths }),
    ctaLabel: t('切换到粘贴凭据导入'),
  };

  // S4（060/D-017）：零拷贝独立账号向导渲染（claude 全量接管 + codex/kimi/grok 零拷贝标签页共用）
  const renderZeroCopyWizard = () =>
    zcCreated ? (
      /* 向导成功面板：主号展示绑定结果；副号展示三件套（登录命令 / 登录终端 / 提示） */
      <div className="space-y-4">
        <div className="flex items-start gap-2.5 rounded-xl border border-emerald-500/30 bg-emerald-500/10 px-3.5 py-2.5 text-xs text-emerald-700 dark:text-emerald-300">
          <CheckCircle2 className="mt-0.5 h-4 w-4 shrink-0" />
          <div className="min-w-0">
            <div className="font-semibold">
              {zcHostDefault
                ? t('已绑定本机默认 {label} 账号', { label: agentMeta.label })
                : t('独立 {label} 副号已创建', { label: agentMeta.label })}
              {zcCreated.profile?.name ? ` · ${zcCreated.profile.name}` : ''}
            </div>
            {zcCreated.accountDir ? (
              <div className="mt-0.5 break-all font-mono text-[11px] opacity-90">
                {zcCreated.accountDir}
              </div>
            ) : null}
          </div>
        </div>

        {zcHostDefault ? (
          <div className="rounded-xl border border-sky-500/30 bg-sky-500/10 px-3.5 py-2.5 text-xs leading-relaxed text-sky-800 dark:text-sky-200">
            {t('该账号绑定宿主默认目录已有登录态，无独立登录步骤；如需刷新状态，回到鉴权卡片点击「检测」即可。')}
          </div>
        ) : (
          <>
            {/* ① 可一键复制的原版 CLI 登录命令 */}
            <div className="space-y-2.5 rounded-2xl border border-slate-200 bg-slate-50/70 p-4 dark:border-slate-800 dark:bg-slate-950/60">
              <div className="flex items-center gap-2 text-xs font-semibold text-slate-800 dark:text-slate-200">
                <span className="flex h-5 w-5 items-center justify-center rounded-full bg-indigo-600 text-[11px] font-bold text-white">
                  1
                </span>
                复制原版 {agentMeta.binary} {t('登录命令')}
              </div>
              <div className="flex flex-col gap-2 sm:flex-row sm:items-stretch">
                <code className="min-w-0 flex-1 break-all rounded-lg border border-slate-200/80 bg-white px-2.5 py-2 font-mono text-[11px] leading-relaxed text-slate-600 dark:border-slate-800 dark:bg-slate-900 dark:text-slate-300">
                  {zcCreated.loginCommand ??
                    t('（后端未返回登录命令，可在卡片点「检测」确认账号状态）')}
                </code>
                {zcCreated.loginCommand ? (
                  <button
                    type="button"
                    onClick={handleCopyZcLoginCommand}
                    className="inline-flex shrink-0 items-center justify-center gap-1.5 rounded-lg border border-indigo-500/30 bg-indigo-500/10 px-3.5 py-2 text-xs font-semibold text-indigo-700 transition-colors hover:bg-indigo-500/20 dark:text-indigo-300"
                  >
                    {zcCopiedCommand ? (
                      <Check className="h-3.5 w-3.5 text-emerald-500" />
                    ) : (
                      <Copy className="h-3.5 w-3.5" />
                    )}
                    {zcCopiedCommand ? t('已复制命令') : t('一键复制命令')}
                  </button>
                ) : null}
              </div>

              {/* ② 一键启动原版 CLI 登录终端 */}
              <button
                type="button"
                disabled={busy}
                onClick={handleLaunchZcLoginTerminal}
                className="inline-flex w-full items-center justify-center gap-2 rounded-lg bg-indigo-600 px-4 py-2 text-xs font-medium text-white transition-colors hover:bg-indigo-500 disabled:opacity-60"
              >
                {zcLaunching ? (
                  <Loader2 className="h-3.5 w-3.5 animate-spin" />
                ) : (
                  <Terminal className="h-3.5 w-3.5" />
                )}
                {zcLaunching
                  ? t('正在启动登录终端...')
                  : t('启动原版 {binary} 登录终端', { binary: agentMeta.binary })}
              </button>
            </div>

            {/* ③ 简明提示 */}
            <div className="rounded-xl border border-indigo-500/25 bg-indigo-500/10 px-3.5 py-2.5 text-xs leading-relaxed text-indigo-800 dark:text-indigo-200">
              <ul className="list-disc space-y-1 pl-4">
                <li>
                  {t('桌面环境：在登录终端完成 {label} 官方授权后自动入库，无需手动粘贴。', { label: agentMeta.label })}
                </li>
                <li>
                  {t('无头 VPS：复制上方命令在任意终端执行，按提示完成官方登录。')}
                </li>
                <li>
                  {t('登录完成后回到鉴权卡片点击「检测」刷新状态；凭据仅保存在该账号独立目录内（面板零拷贝、零 token 入库）。')}
                </li>
              </ul>
            </div>
          </>
        )}

        <div className="flex justify-end pt-1">
          <button
            type="button"
            disabled={busy}
            onClick={handleCompleteZcWizard}
            className="inline-flex items-center gap-2 rounded-lg bg-indigo-600 px-4 py-2 text-sm font-medium text-white transition-colors hover:bg-indigo-500 disabled:opacity-60"
          >
            <CheckCircle2 className="h-4 w-4" />
            {t('完成')}
          </button>
        </div>
      </div>
    ) : (
      /* 向导创建表单：模式二选一 + 首次导入宿主登录态 + 账号元数据 */
      <div className="space-y-4">
        <div className="flex items-start gap-2.5 rounded-xl border border-violet-500/30 bg-violet-500/5 px-3.5 py-2.5 text-xs leading-relaxed text-violet-700 dark:text-violet-300">
          <Info className="mt-0.5 h-4 w-4 shrink-0" />
          <span>
            {t('{label} 采用零拷贝独立账号目录 + 原版 {binary} 官方登录：凭据仅保存在各账号自己的固定目录，面板不拷贝、不留存 token（I-094 合规，Claude 第三方 API Key 卡不受影响）。', { label: agentMeta.label, binary: agentMeta.binary })}
          </span>
        </div>

        <div>
          <label className="mb-1.5 block text-xs font-medium text-slate-700 dark:text-slate-300">
            {t('账号模式（二选一）')}
          </label>
          <div className="grid grid-cols-1 gap-2 sm:grid-cols-2">
            <button
              type="button"
              onClick={() => setZcMode('host_default')}
              className={`rounded-xl border px-3 py-2.5 text-left text-xs transition-colors ${
                zcMode === 'host_default'
                  ? 'border-indigo-500 bg-indigo-500/10 text-indigo-700 dark:text-indigo-300'
                  : 'border-slate-200 bg-slate-50 text-slate-600 hover:bg-slate-100 dark:border-slate-800 dark:bg-slate-950 dark:text-slate-400'
              }`}
            >
              <div className="font-semibold">{t('绑定宿主主号（宿主默认目录）')}</div>
              <div className="mt-0.5 text-[11px] opacity-80">
                {t('单号直接用，或作为多号的主号——直接复用原生目录已有官方登录态（{paths}，免重登、零拷贝），后续随时可追加独立副号无缝升级为多号', { paths: agentMeta.defaultAuthPaths })}
              </div>
            </button>
            <button
              type="button"
              onClick={() => setZcMode('isolated')}
              className={`rounded-xl border px-3 py-2.5 text-left text-xs transition-colors ${
                zcMode === 'isolated'
                  ? 'border-indigo-500 bg-indigo-500/10 text-indigo-700 dark:text-indigo-300'
                  : 'border-slate-200 bg-slate-50 text-slate-600 hover:bg-slate-100 dark:border-slate-800 dark:bg-slate-950 dark:text-slate-400'
              }`}
            >
              <div className="font-semibold">{t('新建独立副号（独立目录隔离）')}</div>
              <div className="mt-0.5 text-[11px] opacity-80">
                {t('用于「1 宿主主号 + N 独立副号」或「全部独立副号」多号并行——独立目录隔离凭据与配置、自动软链共享会话，创建后在原版 {binary} 终端完成官方登录', { binary: agentMeta.binary })}
              </div>
            </button>
          </div>
        </div>

        {zcMode === 'isolated' ? (
          <label className="flex cursor-pointer items-start gap-2.5 rounded-xl border border-slate-200 bg-slate-50 px-3 py-2.5 text-xs text-slate-600 transition-colors hover:bg-slate-100 dark:border-slate-800 dark:bg-slate-950 dark:text-slate-400 dark:hover:bg-slate-800">
            <input
              type="checkbox"
              checked={zcImportHost}
              onChange={(e) => setZcImportHost(e.target.checked)}
              className="mt-0.5 h-3.5 w-3.5 accent-indigo-600"
            />
            <span>
              <span className="font-semibold text-slate-700 dark:text-slate-300">
                {t('首次导入宿主已有登录态（可选）')}
              </span>
              <span className="mt-0.5 block text-[11px] opacity-80">
                {t('首次收编时把宿主 {paths} 复制进该副号目录并完成指纹净化，仅此一次；之后凭据由原版 CLI 自管续期。', { paths: agentMeta.defaultAuthPaths })}
              </span>
            </span>
          </label>
        ) : null}

        <div>
          <label className="mb-1.5 block text-xs font-medium text-slate-700 dark:text-slate-300">
            {t('账号名称')} <span className="text-rose-500">*</span>
          </label>
          <input
            type="text"
            value={name}
            onChange={(e) => setName(e.target.value)}
            placeholder={t('例如：{a}-main / {b}-work', { a: agentMeta.binary, b: agentMeta.binary })}
            className="w-full rounded-lg border border-slate-200 bg-slate-50 px-3 py-2 text-sm text-slate-900 outline-none focus:border-indigo-500 focus:ring-2 focus:ring-indigo-500/20 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
          />
        </div>

        <div className="grid gap-3 sm:grid-cols-2">
          <div>
            <label className="mb-1.5 block text-xs font-medium text-slate-700 dark:text-slate-300">
              {t('标签（逗号分隔，可选）')}
            </label>
            <input
              type="text"
              value={tagsInput}
              onChange={(e) => setTagsInput(e.target.value)}
              placeholder={t('例如：{label}, isolated', { label: agentMeta.binary })}
              className="w-full rounded-lg border border-slate-200 bg-slate-50 px-3 py-2 text-sm text-slate-900 outline-none focus:border-indigo-500 focus:ring-2 focus:ring-indigo-500/20 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
            />
          </div>
          <div>
            <label className="mb-1.5 block text-xs font-medium text-slate-700 dark:text-slate-300">
              {t('备注（可选）')}
            </label>
            <input
              type="text"
              value={notes}
              onChange={(e) => setNotes(e.target.value)}
              placeholder={t('记录账号归属或用途')}
              className="w-full rounded-lg border border-slate-200 bg-slate-50 px-3 py-2 text-sm text-slate-900 outline-none focus:border-indigo-500 focus:ring-2 focus:ring-indigo-500/20 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
            />
          </div>
        </div>

        <div className="flex items-center justify-end gap-2.5 pt-2">
          <button
            type="button"
            disabled={busy}
            onClick={handleClose}
            className="rounded-lg border border-slate-200 px-3.5 py-2 text-sm font-medium text-slate-600 hover:bg-slate-50 dark:border-slate-700 dark:text-slate-300 dark:hover:bg-slate-800"
          >
            {t('取消')}
          </button>
          <button
            type="button"
            disabled={busy}
            onClick={handleCreateZeroCopyAccount}
            className="inline-flex items-center gap-2 rounded-lg bg-indigo-600 px-4 py-2 text-sm font-medium text-white transition-colors hover:bg-indigo-500 disabled:opacity-60"
          >
            {zcCreating ? (
              <Loader2 className="h-4 w-4 animate-spin" />
            ) : (
              <KeyRound className="h-4 w-4" />
            )}
            {t('创建 {label} 账号', { label: agentMeta.label })}
          </button>
        </div>
      </div>
    );

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-slate-950/75 p-4 backdrop-blur-sm">
      <div className="flex max-h-[90vh] w-full max-w-2xl flex-col overflow-hidden rounded-2xl border border-slate-200 bg-white shadow-2xl dark:border-slate-800 dark:bg-slate-900">
        {/* Modal Header */}
        <div className="flex items-start justify-between gap-3 border-b border-slate-200 px-6 py-4 dark:border-slate-800">
          <div className="flex items-center gap-3">
            <div className="flex h-9 w-9 items-center justify-center rounded-xl bg-violet-500/15 text-violet-600 dark:text-violet-300">
              <Globe className="h-5 w-5" />
            </div>
            <div>
              <h3 className="text-base font-semibold text-slate-900 dark:text-slate-100">
                {isZeroCopyAgent
                  ? t('{label} 零拷贝账号向导', { label: agentMeta.label })
                  : t('OAuth 网页登录 / 凭据导入')}
              </h3>
              <p className="mt-0.5 text-xs text-slate-500 dark:text-slate-400">
                {isZeroCopyAgent
                  ? t('零拷贝独立账号目录 + 原版 {binary} 官方登录（零 token 入库，凭据不进面板）', { binary: agentMeta.binary })
                  : t('直连官方 OAuth 端点授权换票，敏感凭据本地 AES-256-GCM 加密托管')}
              </p>
            </div>
          </div>
          <button
            type="button"
            disabled={busy}
            onClick={handleClose}
            className="rounded-lg p-1 text-slate-400 hover:bg-slate-100 hover:text-slate-600 disabled:opacity-50 dark:hover:bg-slate-800 dark:hover:text-slate-200"
            aria-label={t('关闭')}
          >
            <X className="h-4 w-4" />
          </button>
        </div>

        {/* 063/D-017（T218）：五家零拷贝平台独占零拷贝向导（顶部不再渲染任何标签切换栏，
            旧网页 OAuth / 粘贴表单对五家彻底不可达）；其余非零拷贝平台保留双标签，
            去掉过时的「（推荐）」字样，仅支持凭据导入的平台默认落到「粘贴」标签 */}
        {!isZeroCopyAgent ? (
        <div className="border-b border-slate-200 bg-slate-50/70 px-6 pt-3 dark:border-slate-800 dark:bg-slate-950/50">
          <div className="flex gap-2">
            <button
              type="button"
              disabled={busy}
              onClick={() => {
                setActiveTab('web');
                setErrorMsg(null);
              }}
              className={`inline-flex items-center gap-2 rounded-t-xl border border-b-0 px-4 py-2 text-xs font-medium transition-colors ${
                activeTab === 'web'
                  ? 'border-slate-200 bg-white text-indigo-600 dark:border-slate-800 dark:bg-slate-900 dark:text-indigo-300'
                  : 'border-transparent text-slate-500 hover:text-slate-800 dark:text-slate-400 dark:hover:text-slate-200'
              }`}
            >
              <Globe className="h-3.5 w-3.5" />
              {t('OAuth 网页登录')}
            </button>
            <button
              type="button"
              disabled={busy}
              onClick={() => {
                if (session) {
                  releaseSessionQuietly(activeSessionIdRef.current);
                  setSession(null);
                  setCallbackInput('');
                }
                setActiveTab('paste');
                setErrorMsg(null);
              }}
              className={`inline-flex items-center gap-2 rounded-t-xl border border-b-0 px-4 py-2 text-xs font-medium transition-colors ${
                activeTab === 'paste'
                  ? 'border-slate-200 bg-white text-indigo-600 dark:border-slate-800 dark:bg-slate-900 dark:text-indigo-300'
                  : 'border-transparent text-slate-500 hover:text-slate-800 dark:text-slate-400 dark:hover:text-slate-200'
              }`}
            >
              <ClipboardPaste className="h-3.5 w-3.5" />
              {t('粘贴 OAuth 凭据 / Refresh Token')}
            </button>
          </div>
        </div>
        ) : null}

        {/* Scrollable Body */}
        <div className="flex-1 space-y-4 overflow-y-auto px-6 py-5">
          {/* Platform Selector (10 OAuth/Import-capable platforms) */}
          <div>
            <div className="mb-1.5 flex items-center justify-between">
              <label className="text-xs font-medium text-slate-700 dark:text-slate-300">
                {t('目标平台（零拷贝账号向导 / 凭据导入）')}
              </label>
              {session ? (
                <span className="text-[11px] text-slate-400">
                  {t('会话进行中，如需切换请先重置')}
                </span>
              ) : agyCreated ? (
                <span className="text-[11px] text-slate-400">
                  {t('Antigravity 账号已创建，如需切换请先完成向导')}
                </span>
              ) : zcCreated ? (
                <span className="text-[11px] text-slate-400">
                  {t('{label} 账号已创建，如需切换请先完成向导', { label: agentMeta.label })}
                </span>
              ) : (
                <span className="text-[11px] text-slate-400">
                  {t('Pi / OMP 请使用「新建 API 预设」或「导入本机快照」')}
                </span>
              )}
            </div>
            <div className="grid grid-cols-2 gap-2 sm:grid-cols-5">
              {OAUTH_AGENT_ORDER.map((kind) => {
                const meta = AGENTS[kind];
                const selected = agent === kind;
                return (
                  <button
                    key={kind}
                    type="button"
                    disabled={
                      Boolean(session) || Boolean(agyCreated) || Boolean(zcCreated) || busy
                    }
                    onClick={() => handleSelectAgent(kind)}
                    className={`flex items-center justify-center gap-1.5 rounded-xl border px-2 py-2 text-xs font-medium transition-colors ${
                      selected
                        ? 'border-violet-500 bg-violet-500/10 text-violet-700 dark:text-violet-300'
                        : 'border-slate-200 bg-slate-50 text-slate-600 hover:bg-slate-100 disabled:opacity-50 dark:border-slate-800 dark:bg-slate-950 dark:text-slate-400 dark:hover:bg-slate-800'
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
          </div>

          {/* Inline Error Alert */}
          {errorMsg ? (
            <div className="flex items-start gap-2.5 rounded-xl border border-rose-500/35 bg-rose-500/10 px-3.5 py-2.5 text-xs text-rose-700 dark:text-rose-300">
              <AlertCircle className="mt-0.5 h-4 w-4 shrink-0" />
              <span className="leading-relaxed">{errorMsg}</span>
            </div>
          ) : null}

          {/* S4：Antigravity 合规独立账号向导（旧网页 OAuth 与 Refresh Token/JSON 粘贴表单对该平台彻底移除） */}
          {isAntigravity ? (
            agyCreated ? (              /* 向导成功面板：主号展示绑定结果；副号展示三件套（登录命令 / 登录终端 / 提示） */
              <div className="space-y-4">
                <div className="flex items-start gap-2.5 rounded-xl border border-emerald-500/30 bg-emerald-500/10 px-3.5 py-2.5 text-xs text-emerald-700 dark:text-emerald-300">
                  <CheckCircle2 className="mt-0.5 h-4 w-4 shrink-0" />
                  <div className="min-w-0">
                    <div className="font-semibold">
                      {agyHostDefault
                        ? t('已绑定本机默认 Antigravity 账号')
                        : t('独立 Antigravity 副号已创建')}
                      {agyCreated.profile?.name
                        ? ` · ${agyCreated.profile.name}`
                        : ''}
                    </div>
                    {agyCreated.accountHome ? (
                      <div className="mt-0.5 break-all font-mono text-[11px] opacity-90">
                        {agyCreated.accountHome}
                      </div>
                    ) : null}
                  </div>
                </div>

                {agyHostDefault ? (
                  <div className="rounded-xl border border-sky-500/30 bg-sky-500/10 px-3.5 py-2.5 text-xs leading-relaxed text-sky-800 dark:text-sky-200">
                    该账号绑定宿主 HOME 已有登录态，无独立登录步骤；如需刷新邮箱，回到卡片点击「检测」即可。
                  </div>
                ) : (
                  <>
                    {/* ① 可一键复制的原生 agy 登录命令 */}
                    <div className="space-y-2.5 rounded-2xl border border-slate-200 bg-slate-50/70 p-4 dark:border-slate-800 dark:bg-slate-950/60">
                      <div className="flex items-center gap-2 text-xs font-semibold text-slate-800 dark:text-slate-200">
                        <span className="flex h-5 w-5 items-center justify-center rounded-full bg-indigo-600 text-[11px] font-bold text-white">
                          1
                        </span>
                        复制原生 agy {t('登录命令')}
                      </div>
                      <div className="flex flex-col gap-2 sm:flex-row sm:items-stretch">
                        <code className="min-w-0 flex-1 break-all rounded-lg border border-slate-200/80 bg-white px-2.5 py-2 font-mono text-[11px] leading-relaxed text-slate-600 dark:border-slate-800 dark:bg-slate-900 dark:text-slate-300">
                          {agyCreated.loginCommand ??
                            t('（后端未返回登录命令，可在卡片点「检测」确认账号状态）')}
                        </code>
                        {agyCreated.loginCommand ? (
                          <button
                            type="button"
                            onClick={handleCopyAgyLoginCommand}
                            className="inline-flex shrink-0 items-center justify-center gap-1.5 rounded-lg border border-indigo-500/30 bg-indigo-500/10 px-3.5 py-2 text-xs font-semibold text-indigo-700 transition-colors hover:bg-indigo-500/20 dark:text-indigo-300"
                          >
                            {agyCopiedCommand ? (
                              <Check className="h-3.5 w-3.5 text-emerald-500" />
                            ) : (
                              <Copy className="h-3.5 w-3.5" />
                            )}
                            {agyCopiedCommand ? t('已复制命令') : t('一键复制命令')}
                          </button>
                        ) : null}
                      </div>

                      {/* ② 一键启动原版 agy 登录终端 */}
                      <button
                        type="button"
                        disabled={busy}
                        onClick={handleLaunchAgyLoginTerminal}
                        className="inline-flex w-full items-center justify-center gap-2 rounded-lg bg-indigo-600 px-4 py-2 text-xs font-medium text-white transition-colors hover:bg-indigo-500 disabled:opacity-60"
                      >
                        {agyLaunching ? (
                          <Loader2 className="h-3.5 w-3.5 animate-spin" />
                        ) : (
                          <Terminal className="h-3.5 w-3.5" />
                        )}
                        {agyLaunching
                          ? t('正在启动登录终端...')
                          : t('启动原版 agy 登录终端')}
                      </button>
                    </div>

                    {/* ③ 简明提示 */}
                    <div className="rounded-xl border border-indigo-500/25 bg-indigo-500/10 px-3.5 py-2.5 text-xs leading-relaxed text-indigo-800 dark:text-indigo-200">
                      <ul className="list-disc space-y-1 pl-4">
                        <li>
                          {t('桌面环境：在登录终端完成 Google 官方授权后自动回调入库，无需手动粘贴。')}
                        </li>
                        <li>
                          {t('无头 VPS：复制上方命令在任意终端执行，按提示粘贴授权码即可完成登录。')}
                        </li>
                        <li>
                          {t('登录完成后回到鉴权卡片点击「检测」刷新邮箱；凭据仅保存在该账号独立 HOME 内。')}
                        </li>
                      </ul>
                    </div>
                  </>
                )}

                <div className="flex justify-end pt-1">
                  <button
                    type="button"
                    disabled={busy}
                    onClick={handleCompleteAgyWizard}
                    className="inline-flex items-center gap-2 rounded-lg bg-indigo-600 px-4 py-2 text-sm font-medium text-white transition-colors hover:bg-indigo-500 disabled:opacity-60"
                  >
                    <CheckCircle2 className="h-4 w-4" />
                    {t('完成')}
                  </button>
                </div>
              </div>
            ) : (
              /* 向导创建表单：模式二选一 + 账号元数据 */
              <div className="space-y-4">
                <div className="flex items-start gap-2.5 rounded-xl border border-violet-500/30 bg-violet-500/5 px-3.5 py-2.5 text-xs leading-relaxed text-violet-700 dark:text-violet-300">
                  <Info className="mt-0.5 h-4 w-4 shrink-0" />
                  <span>
                    {t('Antigravity 采用每账号独立 HOME + 原版 {binary} 官方登录：零 token 拷贝、零伪造 OAuth，凭据仅保存在各账号自己的 HOME 目录。', { binary: 'agy' })}
                  </span>
                </div>

                <div>
                  <label className="mb-1.5 block text-xs font-medium text-slate-700 dark:text-slate-300">
                    {t('账号模式（二选一）')}
                  </label>
                  <div className="grid grid-cols-1 gap-2 sm:grid-cols-2">
                    <button
                      type="button"
                      onClick={() => setAgyMode('host_default')}
                      className={`rounded-xl border px-3 py-2.5 text-left text-xs transition-colors ${
                        agyMode === 'host_default'
                          ? 'border-indigo-500 bg-indigo-500/10 text-indigo-700 dark:text-indigo-300'
                          : 'border-slate-200 bg-slate-50 text-slate-600 hover:bg-slate-100 dark:border-slate-800 dark:bg-slate-950 dark:text-slate-400'
                      }`}
                    >
                      <div className="font-semibold">{t('绑定宿主主号（宿主默认目录）')}</div>
                      <div className="mt-0.5 text-[11px] opacity-80">
                        {t('单号直接用，或作为多号的主号——直接复用宿主 HOME 已有官方登录态（免重登、零拷贝），后续随时可追加独立副号无缝升级为多号')}
                      </div>
                    </button>
                    <button
                      type="button"
                      onClick={() => setAgyMode('isolated')}
                      className={`rounded-xl border px-3 py-2.5 text-left text-xs transition-colors ${
                        agyMode === 'isolated'
                          ? 'border-indigo-500 bg-indigo-500/10 text-indigo-700 dark:text-indigo-300'
                          : 'border-slate-200 bg-slate-50 text-slate-600 hover:bg-slate-100 dark:border-slate-800 dark:bg-slate-950 dark:text-slate-400'
                      }`}
                    >
                      <div className="font-semibold">{t('新建独立副号（独立目录隔离）')}</div>
                      <div className="mt-0.5 text-[11px] opacity-80">
                        {t('用于「1 宿主主号 + N 独立副号」或「全部独立副号」多号并行——独立 HOME 隔离凭据与配置，创建后在原版 agy 终端完成官方登录')}
                      </div>
                    </button>
                  </div>
                </div>

                <div>
                  <label className="mb-1.5 block text-xs font-medium text-slate-700 dark:text-slate-300">
                    {t('账号名称')} <span className="text-rose-500">*</span>
                  </label>
                  <input
                    type="text"
                    value={name}
                    onChange={(e) => setName(e.target.value)}
                    placeholder={t('例如：agy-main / agy-work')}
                    className="w-full rounded-lg border border-slate-200 bg-slate-50 px-3 py-2 text-sm text-slate-900 outline-none focus:border-indigo-500 focus:ring-2 focus:ring-indigo-500/20 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
                  />
                </div>

                <div className="grid gap-3 sm:grid-cols-2">
                  <div>
                    <label className="mb-1.5 block text-xs font-medium text-slate-700 dark:text-slate-300">
                      {t('标签（逗号分隔，可选）')}
                    </label>
                    <input
                      type="text"
                      value={tagsInput}
                      onChange={(e) => setTagsInput(e.target.value)}
                      placeholder={t('例如：agy, isolated')}
                      className="w-full rounded-lg border border-slate-200 bg-slate-50 px-3 py-2 text-sm text-slate-900 outline-none focus:border-indigo-500 focus:ring-2 focus:ring-indigo-500/20 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
                    />
                  </div>
                  <div>
                    <label className="mb-1.5 block text-xs font-medium text-slate-700 dark:text-slate-300">
                      {t('备注（可选）')}
                    </label>
                    <input
                      type="text"
                      value={notes}
                      onChange={(e) => setNotes(e.target.value)}
                      placeholder={t('记录账号归属或用途')}
                      className="w-full rounded-lg border border-slate-200 bg-slate-50 px-3 py-2 text-sm text-slate-900 outline-none focus:border-indigo-500 focus:ring-2 focus:ring-indigo-500/20 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
                    />
                  </div>
                </div>

                <div className="flex items-center justify-end gap-2.5 pt-2">
                  <button
                    type="button"
                    disabled={busy}
                    onClick={handleClose}
                    className="rounded-lg border border-slate-200 px-3.5 py-2 text-sm font-medium text-slate-600 hover:bg-slate-50 dark:border-slate-700 dark:text-slate-300 dark:hover:bg-slate-800"
                  >
                    {t('取消')}
                  </button>
                  <button
                    type="button"
                    disabled={busy}
                    onClick={handleCreateAntigravityAccount}
                    className="inline-flex items-center gap-2 rounded-lg bg-indigo-600 px-4 py-2 text-sm font-medium text-white transition-colors hover:bg-indigo-500 disabled:opacity-60"
                  >
                    {agyCreating ? (
                      <Loader2 className="h-4 w-4 animate-spin" />
                    ) : (
                      <KeyRound className="h-4 w-4" />
                    )}
                    {t('创建 Antigravity 账号')}
                  </button>
                </div>
              </div>
            )
          ) : isZeroCopyAgent ? (
            /* 063/D-017（T218）：五家零拷贝平台独占零拷贝账号向导（antigravity 走上方既有
               createAntigravityAccount 路径，claude/codex/kimi/grok 走通用 createAccountProfile 路径） */
            renderZeroCopyWizard()
          ) : activeTab === 'web' ? (
            !agentMeta.supportsWebOAuth ? (
              <div className="space-y-4 rounded-2xl border border-sky-500/30 bg-sky-500/5 p-5">
                <div className="flex items-start gap-3">
                  <Info className="mt-0.5 h-5 w-5 shrink-0 text-sky-500" />
                  <div className="space-y-1.5">
                    <h4 className="text-sm font-semibold text-slate-900 dark:text-slate-100">
                      {t(guidance.title)}
                    </h4>
                    <p className="text-xs leading-relaxed text-slate-600 dark:text-slate-300">
                      {t(guidance.body)}
                    </p>
                    <p className="font-mono text-[11px] text-slate-500 dark:text-slate-400">
                      {t('默认凭据路径：{paths}', { paths: agentMeta.defaultAuthPaths })}
                    </p>
                  </div>
                </div>
                <div className="flex flex-wrap items-center justify-end gap-2">
                  <button
                    type="button"
                    onClick={handleClose}
                    className="rounded-lg border border-slate-200 bg-white px-3 py-1.5 text-xs font-medium text-slate-600 hover:bg-slate-50 dark:border-slate-700 dark:bg-slate-900 dark:text-slate-300 dark:hover:bg-slate-800"
                  >
                    {t('关闭弹窗')}
                  </button>
                  {!isApiFirst ? (
                    <button
                      type="button"
                      onClick={() => {
                        setActiveTab('paste');
                        setErrorMsg(null);
                      }}
                      className="inline-flex items-center gap-1.5 rounded-lg bg-indigo-600 px-3.5 py-1.5 text-xs font-medium text-white hover:bg-indigo-500"
                    >
                      {t(guidance.ctaLabel)}
                      <ArrowRight className="h-3.5 w-3.5" />
                    </button>
                  ) : null}
                </div>
              </div>
            ) : !session ? (
              /* Step 1: Configure optional metadata & start OAuth */
              <form onSubmit={handleStartOAuth} className="space-y-4">
                <div className="rounded-xl border border-slate-200/90 bg-slate-50/80 px-3.5 py-2.5 text-xs text-slate-600 dark:border-slate-800 dark:bg-slate-950/70 dark:text-slate-300">
                  {WEB_OAUTH_DESCRIPTIONS[agent]
                    ? t(WEB_OAUTH_DESCRIPTIONS[agent] as string)
                    : null}
                </div>

                <div>
                  <label className="mb-1.5 block text-xs font-medium text-slate-700 dark:text-slate-300">
                    {t('账号备注名（可选）')}
                  </label>
                  <input
                    type="text"
                    value={name}
                    onChange={(e) => setName(e.target.value)}
                    placeholder={
                      agent === 'copilot'
                        ? t('留空将自动使用 GitHub 用户名命名')
                        : t('留空将自动使用 OAuth 返回的账号邮箱命名')
                    }
                    className="w-full rounded-lg border border-slate-200 bg-slate-50 px-3 py-2 text-sm text-slate-900 outline-none focus:border-indigo-500 focus:ring-2 focus:ring-indigo-500/20 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
                  />
                </div>

                <div className="grid gap-3 sm:grid-cols-2">
                  <div>
                    <label className="mb-1.5 block text-xs font-medium text-slate-700 dark:text-slate-300">
                      {t('标签（逗号分隔，可选）')}
                    </label>
                    <input
                      type="text"
                      value={tagsInput}
                      onChange={(e) => setTagsInput(e.target.value)}
                      placeholder={t('例如：oauth, personal')}
                      className="w-full rounded-lg border border-slate-200 bg-slate-50 px-3 py-2 text-sm text-slate-900 outline-none focus:border-indigo-500 focus:ring-2 focus:ring-indigo-500/20 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
                    />
                  </div>
                  <div>
                    <label className="mb-1.5 block text-xs font-medium text-slate-700 dark:text-slate-300">
                      {t('备注（可选）')}
                    </label>
                    <input
                      type="text"
                      value={notes}
                      onChange={(e) => setNotes(e.target.value)}
                      placeholder={t('记录账号归属或用途')}
                      className="w-full rounded-lg border border-slate-200 bg-slate-50 px-3 py-2 text-sm text-slate-900 outline-none focus:border-indigo-500 focus:ring-2 focus:ring-indigo-500/20 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
                    />
                  </div>
                </div>

                <div className="flex items-center justify-end gap-2.5 pt-2">
                  <button
                    type="button"
                    disabled={busy}
                    onClick={handleClose}
                    className="rounded-lg border border-slate-200 px-3.5 py-2 text-sm font-medium text-slate-600 hover:bg-slate-50 dark:border-slate-700 dark:text-slate-300 dark:hover:bg-slate-800"
                  >
                    取消
                  </button>
                  <button
                    type="submit"
                    disabled={busy}
                    className="inline-flex items-center gap-2 rounded-lg bg-indigo-600 px-4 py-2 text-sm font-medium text-white transition-colors hover:bg-indigo-500 disabled:opacity-60"
                  >
                    {starting ? (
                      <Loader2 className="h-4 w-4 animate-spin" />
                    ) : (
                      <KeyRound className="h-4 w-4" />
                    )}
                    {agent === 'copilot' ? t('生成设备授权码') : t('生成官方授权链接')}
                  </button>
                </div>
              </form>
            ) : session.mode === 'device_code' ? (
              /* Step 2 (GitHub Copilot Device Flow) */
              <div className="space-y-4">
                <div className="flex flex-wrap items-center justify-between gap-2 rounded-xl border border-emerald-500/30 bg-emerald-500/10 px-3.5 py-2 text-xs">
                  <div className="flex items-center gap-2 font-medium text-emerald-700 dark:text-emerald-300">
                    <CheckCircle2 className="h-4 w-4" />
                    <span>
                      {t('{label} 授权会话已就绪（GitHub Device Flow）', { label: AGENTS[session.agent].label })}
                    </span>
                  </div>
                  <span className="font-mono text-[11px] text-emerald-700/80 dark:text-emerald-300/80">
                    {t('过期：{time}', { time: formatDateTime(session.expiresAt) })}
                  </span>
                </div>

                {/* Device Flow Step 1: Large Copyable User Code + Open GitHub */}
                <div className="space-y-3 rounded-2xl border border-slate-200 bg-slate-50/70 p-4 dark:border-slate-800 dark:bg-slate-950/60">
                  <div className="flex items-center gap-2 text-xs font-semibold text-slate-800 dark:text-slate-200">
                    <span className="flex h-5 w-5 items-center justify-center rounded-full bg-indigo-600 text-[11px] font-bold text-white">
                      1
                    </span>
                    {t('复制设备验证码并前往 GitHub 完成授权')}
                  </div>

                  <div className="flex flex-col items-center justify-between gap-3 rounded-xl border border-indigo-500/30 bg-white px-4 py-4 shadow-sm dark:border-indigo-500/30 dark:bg-slate-900 sm:flex-row">
                    <div className="text-center sm:text-left">
                      <div className="text-[11px] font-medium uppercase tracking-wider text-slate-500 dark:text-slate-400">
                        {t('GitHub 设备验证码 (User Code)')}
                      </div>
                      <div className="mt-1 select-all font-mono text-2xl font-bold tracking-[0.22em] text-indigo-600 dark:text-indigo-300 sm:text-3xl">
                        {session.redirectUri}
                      </div>
                    </div>

                    <button
                      type="button"
                      onClick={handleCopyDeviceCode}
                      className="inline-flex shrink-0 items-center gap-2 rounded-xl border border-indigo-500/30 bg-indigo-500/10 px-4 py-2.5 text-xs font-semibold text-indigo-700 transition-colors hover:bg-indigo-500/20 dark:text-indigo-300"
                    >
                      {copiedCode ? (
                        <Check className="h-4 w-4 text-emerald-500" />
                      ) : (
                        <Copy className="h-4 w-4" />
                      )}
                      {copiedCode ? t('已复制验证码') : t('一键复制验证码')}
                    </button>
                  </div>

                  <div className="flex flex-wrap items-center gap-2.5">
                    <a
                      href={session.authUrl}
                      target="_blank"
                      rel="noopener noreferrer"
                      className="inline-flex items-center gap-2 rounded-lg bg-indigo-600 px-4 py-2 text-xs font-medium text-white transition-colors hover:bg-indigo-500"
                    >
                      <ExternalLink className="h-3.5 w-3.5" />
                      {t('打开 {url}', { url: session.authUrl })}
                    </a>
                    <button
                      type="button"
                      onClick={handleCopyAuthUrl}
                      className="inline-flex items-center gap-1.5 rounded-lg border border-slate-200 bg-white px-3 py-2 text-xs font-medium text-slate-700 transition-colors hover:bg-slate-100 dark:border-slate-700 dark:bg-slate-900 dark:text-slate-200 dark:hover:bg-slate-800"
                    >
                      {copiedUrl ? (
                        <Check className="h-3.5 w-3.5 text-emerald-500" />
                      ) : (
                        <Copy className="h-3.5 w-3.5" />
                      )}
                      {copiedUrl ? t('已复制网址') : t('复制验证网址')}
                    </button>
                  </div>
                </div>

                {/* Device Flow Step 2: Check Session + Optional gho_ Token Fallback */}
                <form
                  onSubmit={handleCompleteOAuth}
                  className="space-y-3 rounded-2xl border border-slate-200 bg-slate-50/70 p-4 dark:border-slate-800 dark:bg-slate-950/60"
                >
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <div className="flex items-center gap-2 text-xs font-semibold text-slate-800 dark:text-slate-200">
                      <span className="flex h-5 w-5 items-center justify-center rounded-full bg-indigo-600 text-[11px] font-bold text-white">
                        2
                      </span>
                      {t('完成网页授权后点击检查入库')}
                    </div>

                    <button
                      type="button"
                      disabled={busy}
                      onClick={handleCheckSession}
                      className="inline-flex items-center gap-1.5 rounded-lg border border-emerald-500/35 bg-emerald-500/10 px-3.5 py-1.5 text-xs font-medium text-emerald-700 transition-colors hover:bg-emerald-500/20 disabled:opacity-50 dark:text-emerald-300"
                    >
                      <RefreshCw
                        className={`h-3.5 w-3.5 ${checking ? 'animate-spin' : ''}`}
                      />
                      {t('检查是否已自动完成')}
                    </button>
                  </div>

                  {session.instructions ? (
                    <p className="text-xs leading-relaxed text-slate-600 dark:text-slate-300">
                      {session.instructions}
                    </p>
                  ) : null}

                  <div className="rounded-xl border border-slate-200/80 bg-white/80 p-3 dark:border-slate-800 dark:bg-slate-900/70">
                    <label className="mb-1.5 block text-xs font-medium text-slate-700 dark:text-slate-300">
                      {t('可选手动兜底：粘贴')} <code className="font-mono">gho_...</code> OAuth Token
                    </label>
                    <input
                      type="text"
                      value={callbackInput}
                      onChange={(e) => setCallbackInput(e.target.value)}
                      placeholder="gho_xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"
                      className="w-full rounded-lg border border-slate-200 bg-slate-50 px-3 py-2 font-mono text-xs text-slate-900 outline-none focus:border-indigo-500 focus:ring-2 focus:ring-indigo-500/20 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
                    />
                  </div>

                  <div className="flex flex-wrap items-center justify-between gap-2 pt-1">
                    <button
                      type="button"
                      disabled={busy}
                      onClick={handleResetSession}
                      className="inline-flex items-center gap-1.5 rounded-lg border border-slate-200 bg-white px-3 py-2 text-xs font-medium text-slate-600 hover:bg-slate-100 disabled:opacity-50 dark:border-slate-700 dark:bg-slate-900 dark:text-slate-300 dark:hover:bg-slate-800"
                    >
                      <RotateCcw className="h-3.5 w-3.5" />
                      {t('重新生成 / 换平台')}
                    </button>

                    <div className="flex items-center gap-2">
                      <button
                        type="button"
                        disabled={busy}
                        onClick={handleClose}
                        className="rounded-lg border border-slate-200 px-3 py-2 text-xs font-medium text-slate-600 hover:bg-slate-100 disabled:opacity-50 dark:border-slate-700 dark:text-slate-300 dark:hover:bg-slate-800"
                      >
                        {t('取消')}
                      </button>
                      <button
                        type="submit"
                        disabled={busy || !callbackInput.trim()}
                        className="inline-flex items-center gap-1.5 rounded-lg bg-indigo-600 px-4 py-2 text-xs font-medium text-white transition-colors hover:bg-indigo-500 disabled:opacity-50"
                      >
                        {completing ? (
                          <Loader2 className="h-3.5 w-3.5 animate-spin" />
                        ) : (
                          <CheckCircle2 className="h-3.5 w-3.5" />
                        )}
                        {t('使用 Token 手动入库')}
                      </button>
                    </div>
                  </div>
                </form>
              </div>
            ) : (
              /* Step 2: Open authUrl & Handle callback_url or code_state */
              <div className="space-y-4">
                <div className="flex flex-wrap items-center justify-between gap-2 rounded-xl border border-emerald-500/30 bg-emerald-500/10 px-3.5 py-2 text-xs">
                  <div className="flex items-center gap-2 font-medium text-emerald-700 dark:text-emerald-300">
                    <CheckCircle2 className="h-4 w-4" />
                    <span>
                      {t('{label} 授权会话已就绪（{mode}）', {
                        label: AGENTS[session.agent].label,
                        mode: session.mode === 'callback_url'
                          ? t('本地回调 / URL 粘贴')
                          : t('code#state 授权码'),
                      })}
                    </span>
                  </div>
                  <span className="font-mono text-[11px] text-emerald-700/80 dark:text-emerald-300/80">
                    {t('过期：{time}', { time: formatDateTime(session.expiresAt) })}
                  </span>
                </div>

                {/* Guide Step 1: Open Official Page */}
                <div className="space-y-2.5 rounded-2xl border border-slate-200 bg-slate-50/70 p-4 dark:border-slate-800 dark:bg-slate-950/60">
                  <div className="flex items-center gap-2 text-xs font-semibold text-slate-800 dark:text-slate-200">
                    <span className="flex h-5 w-5 items-center justify-center rounded-full bg-indigo-600 text-[11px] font-bold text-white">
                      1
                    </span>
                    {t('前往官方授权页面完成登录')}
                  </div>

                  <div className="flex flex-wrap items-center gap-2.5">
                    <a
                      href={session.authUrl}
                      target="_blank"
                      rel="noopener noreferrer"
                      className="inline-flex items-center gap-2 rounded-lg bg-indigo-600 px-4 py-2 text-xs font-medium text-white transition-colors hover:bg-indigo-500"
                    >
                      <ExternalLink className="h-3.5 w-3.5" />
                      {t('在新标签页打开官方授权页')}
                    </a>
                    <button
                      type="button"
                      onClick={handleCopyAuthUrl}
                      className="inline-flex items-center gap-1.5 rounded-lg border border-slate-200 bg-white px-3 py-2 text-xs font-medium text-slate-700 transition-colors hover:bg-slate-100 dark:border-slate-700 dark:bg-slate-900 dark:text-slate-200 dark:hover:bg-slate-800"
                    >
                      {copiedUrl ? (
                        <Check className="h-3.5 w-3.5 text-emerald-500" />
                      ) : (
                        <Copy className="h-3.5 w-3.5" />
                      )}
                      {copiedUrl ? t('已复制链接') : t('复制授权链接')}
                    </button>
                  </div>

                  <textarea
                    readOnly
                    rows={4}
                    value={session.authUrl}
                    onFocus={(e) => e.currentTarget.select()}
                    onClick={(e) => e.currentTarget.select()}
                    aria-label={t('完整官方授权链接')}
                    className="w-full resize-y break-all rounded-lg border border-slate-200/80 bg-white px-2.5 py-2 font-mono text-[11px] leading-relaxed text-slate-600 outline-none focus:border-indigo-500 dark:border-slate-800 dark:bg-slate-900 dark:text-slate-300"
                  />
                </div>

                {/* Guide Step 2: Complete Callback */}
                <form
                  onSubmit={handleCompleteOAuth}
                  className="space-y-3 rounded-2xl border border-slate-200 bg-slate-50/70 p-4 dark:border-slate-800 dark:bg-slate-950/60"
                >
                  <div className="flex items-center justify-between gap-2">
                    <div className="flex items-center gap-2 text-xs font-semibold text-slate-800 dark:text-slate-200">
                      <span className="flex h-5 w-5 items-center justify-center rounded-full bg-indigo-600 text-[11px] font-bold text-white">
                        2
                      </span>
                      {session.mode === 'callback_url'
                        ? t('自动入库检查或粘贴回调 URL')
                        : t('粘贴授权页面显示的 code#state')}
                    </div>

                    {session.mode === 'callback_url' ? (
                      <button
                        type="button"
                        disabled={busy}
                        onClick={handleCheckSession}
                        className="inline-flex items-center gap-1.5 rounded-lg border border-emerald-500/35 bg-emerald-500/10 px-3 py-1.5 text-xs font-medium text-emerald-700 transition-colors hover:bg-emerald-500/20 disabled:opacity-50 dark:text-emerald-300"
                      >
                        <RefreshCw
                          className={`h-3.5 w-3.5 ${checking ? 'animate-spin' : ''}`}
                        />
                        {t('检查是否已自动完成')}
                      </button>
                    ) : null}
                  </div>

                  {session.instructions ? (
                    <p className="text-xs leading-relaxed text-slate-600 dark:text-slate-300">
                      {session.instructions}
                    </p>
                  ) : null}

                  {session.mode === 'callback_url' ? (
                    <div className="rounded-xl border border-amber-500/30 bg-amber-500/10 px-3.5 py-2.5 text-xs leading-relaxed text-amber-800 dark:text-amber-200">
                      <div className="font-semibold">{t('局域网 / 远程访问提示：')}</div>
                      <p className="mt-0.5">
                        {t('若本机浏览器完成授权，服务将尝试自动接收本地回调并入库，可点击右上角「检查是否已自动完成」。如果你是在')}
                        <strong className="mx-0.5 font-semibold">{t('局域网另一台电脑')}</strong>
                        {t('操作，授权后浏览器会跳转到无法打开的')}
                        <code className="rounded bg-amber-500/15 px-1 py-0.5 font-mono text-[11px]">
                          {session.redirectUri}
                        </code>{' '}
                        {t('页面——只需')}<strong>{t('复制地址栏完整 URL')}</strong>
                        {t('粘贴到下方输入框并点击「完成换票入库」即可！')}
                      </p>
                    </div>
                  ) : (
                    <div className="rounded-xl border border-indigo-500/25 bg-indigo-500/10 px-3.5 py-2.5 text-xs leading-relaxed text-indigo-800 dark:text-indigo-200">
                      {t('在 Claude 官方授权页点击授权后，页面会显示一串')}{' '}
                      <code className="rounded bg-indigo-500/15 px-1 py-0.5 font-mono text-[11px]">
                        code#state
                      </code>{' '}
                      {t('字符串，将其完整复制粘贴到下方输入框即可完成换票入库。')}
                    </div>
                  )}

                  <div>
                    <label className="mb-1.5 block text-xs font-medium text-slate-700 dark:text-slate-300">
                      {session.mode === 'callback_url'
                        ? t('回调完整 URL（局域网访问 / 手动换票粘贴此处）')
                        : t('授权码（code#state）')}
                    </label>
                    <input
                      type="text"
                      value={callbackInput}
                      onChange={(e) => setCallbackInput(e.target.value)}
                      placeholder={
                        session.mode === 'callback_url'
                          ? `${session.redirectUri}?code=...&state=...`
                          : t('粘贴页面显示的 code#state')
                      }
                      className="w-full rounded-lg border border-slate-200 bg-white px-3 py-2 font-mono text-xs text-slate-900 outline-none focus:border-indigo-500 focus:ring-2 focus:ring-indigo-500/20 dark:border-slate-700 dark:bg-slate-900 dark:text-slate-100"
                    />
                  </div>

                  <div className="flex flex-wrap items-center justify-between gap-2 pt-1">
                    <button
                      type="button"
                      disabled={busy}
                      onClick={handleResetSession}
                      className="inline-flex items-center gap-1.5 rounded-lg border border-slate-200 bg-white px-3 py-2 text-xs font-medium text-slate-600 hover:bg-slate-100 disabled:opacity-50 dark:border-slate-700 dark:bg-slate-900 dark:text-slate-300 dark:hover:bg-slate-800"
                    >
                      <RotateCcw className="h-3.5 w-3.5" />
                      {t('重新生成 / 换平台')}
                    </button>

                    <div className="flex items-center gap-2">
                      <button
                        type="button"
                        disabled={busy}
                        onClick={handleClose}
                        className="rounded-lg border border-slate-200 px-3 py-2 text-xs font-medium text-slate-600 hover:bg-slate-100 disabled:opacity-50 dark:border-slate-700 dark:text-slate-300 dark:hover:bg-slate-800"
                      >
                        {t('取消')}
                      </button>
                      <button
                        type="submit"
                        disabled={busy}
                        className="inline-flex items-center gap-1.5 rounded-lg bg-indigo-600 px-4 py-2 text-xs font-medium text-white transition-colors hover:bg-indigo-500 disabled:opacity-60"
                      >
                        {completing ? (
                          <Loader2 className="h-3.5 w-3.5 animate-spin" />
                        ) : (
                          <CheckCircle2 className="h-3.5 w-3.5" />
                        )}
                        {t('完成换票入库')}
                      </button>
                    </div>
                  </div>
                </form>
              </div>
            )
          ) : isApiFirst ? (
            /* TAB 2 API-first fallback notice if opened with pi/omp */
            <div className="space-y-4 rounded-2xl border border-amber-500/30 bg-amber-500/5 p-5">
              <div className="flex items-start gap-3">
                <Info className="mt-0.5 h-5 w-5 shrink-0 text-amber-500" />
                <div className="space-y-1.5">
                  <h4 className="text-sm font-semibold text-slate-900 dark:text-slate-100">
                    {t('{label} 推荐使用「新建 API 预设」或「导入本机快照」', { label: agentMeta.label })}
                  </h4>
                  <p className="text-xs leading-relaxed text-slate-600 dark:text-slate-300">
                    {agentMeta.description}{t('。请关闭此弹窗并在「鉴权管理」中使用「新建 API 预设」或「导入本机当前鉴权」。')}
                  </p>
                </div>
              </div>
              <div className="flex justify-end">
                <button
                  type="button"
                  onClick={handleClose}
                  className="rounded-lg bg-indigo-600 px-4 py-1.5 text-xs font-medium text-white hover:bg-indigo-500"
                >
                  {t('知道了')}
                </button>
              </div>
            </div>
          ) : (
            /* TAB 2: Paste OAuth JSON / Refresh Token */
            <form onSubmit={handleImportPaste} className="space-y-4">
              <div>
                  <label className="mb-1.5 block text-xs font-medium text-slate-700 dark:text-slate-300">
                    {t(PASTE_HINTS[agent].fileHint)}{' '}
                    <span className="text-rose-500">*</span>
                  </label>
                  <textarea
                    rows={7}
                    value={rawJson}
                    onChange={(e) => setRawJson(e.target.value)}
                    placeholder={PASTE_HINTS[agent].placeholder}
                    className="w-full rounded-lg border border-slate-200 bg-slate-50 px-3 py-2 font-mono text-xs text-slate-900 outline-none focus:border-indigo-500 focus:ring-2 focus:ring-indigo-500/20 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
                  />
                  <p className="mt-1 text-[11px] text-slate-500 dark:text-slate-400">
                    {t('默认来源路径：{paths}', { paths: agentMeta.defaultAuthPaths })}
                  </p>
              </div>

              <div>
                <label className="mb-1.5 block text-xs font-medium text-slate-700 dark:text-slate-300">
                  {t('账号名称（可选）')}
                </label>
                <input
                  type="text"
                  value={name}
                  onChange={(e) => setName(e.target.value)}
                  placeholder={t('留空将尝试从 OAuth 凭据自动提取账号名或邮箱命名')}
                  className="w-full rounded-lg border border-slate-200 bg-slate-50 px-3 py-2 text-sm text-slate-900 outline-none focus:border-indigo-500 focus:ring-2 focus:ring-indigo-500/20 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
                />
              </div>

              <div className="grid gap-3 sm:grid-cols-2">
                <div>
                  <label className="mb-1.5 block text-xs font-medium text-slate-700 dark:text-slate-300">
                    {t('标签（逗号分隔，可选）')}
                  </label>
                  <input
                    type="text"
                    value={tagsInput}
                    onChange={(e) => setTagsInput(e.target.value)}
                    placeholder={t('例如：oauth, imported')}
                    className="w-full rounded-lg border border-slate-200 bg-slate-50 px-3 py-2 text-sm text-slate-900 outline-none focus:border-indigo-500 focus:ring-2 focus:ring-indigo-500/20 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
                  />
                </div>
                <div>
                  <label className="mb-1.5 block text-xs font-medium text-slate-700 dark:text-slate-300">
                    {t('备注（可选）')}
                  </label>
                  <input
                    type="text"
                    value={notes}
                    onChange={(e) => setNotes(e.target.value)}
                    placeholder={t('记录账号归属或用途')}
                    className="w-full rounded-lg border border-slate-200 bg-slate-50 px-3 py-2 text-sm text-slate-900 outline-none focus:border-indigo-500 focus:ring-2 focus:ring-indigo-500/20 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
                  />
                </div>
              </div>

              <div className="flex items-center justify-end gap-2.5 pt-2">
                <button
                  type="button"
                  disabled={busy}
                  onClick={handleClose}
                  className="rounded-lg border border-slate-200 px-3.5 py-2 text-sm font-medium text-slate-600 hover:bg-slate-50 dark:border-slate-700 dark:text-slate-300 dark:hover:bg-slate-800"
                >
                  {t('取消')}
                </button>
                <button
                  type="submit"
                  disabled={busy}
                  className="inline-flex items-center gap-2 rounded-lg bg-indigo-600 px-4 py-2 text-sm font-medium text-white transition-colors hover:bg-indigo-500 disabled:opacity-60"
                >
                  {importing ? (
                    <Loader2 className="h-4 w-4 animate-spin" />
                  ) : (
                    <ClipboardPaste className="h-4 w-4" />
                  )}
                  {t('导入并加密入库')}
                </button>
              </div>
            </form>
          )}
        </div>
      </div>
    </div>
  );
}
