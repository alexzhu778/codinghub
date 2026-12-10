import React, { useEffect, useRef, useState } from 'react';
import { FitAddon } from '@xterm/addon-fit';
import { Terminal as XTerm } from '@xterm/xterm';
import '@xterm/xterm/css/xterm.css';
import {
  ArrowDown,
  ArrowUp,
  Copy,
  CornerDownLeft,
  Loader2,
  Lock,
  Maximize2,
  Minimize2,
  OctagonX,
  RefreshCw,
  Send,
  Terminal,
  X,
} from 'lucide-react';
import { api, ApiError, getStoredPanelToken } from '../api/client';
import type { InstanceView } from '../types/api';
import { translateText, useT } from '../i18n';
import { copyTextToClipboard } from '../utils/clipboard';
import { AgentBadge, InstanceStatusIndicator } from './AgentBadge';
import { useToast } from './Toast';

interface TerminalDrawerProps {
  instance: InstanceView | null;
  onClose: () => void;
  onInstanceAction?: () => void;
}

type WsConnState = 'connecting' | 'connected' | 'closed' | 'error';

interface WsControlMessage {
  type?: string;
  reason?: string;
  message?: string;
  error?: string;
}

interface QuickKeyDef {
  label: string;
  vtBytes: string;
  fallbackKey: string;
  icon?: 'up' | 'down' | 'enter';
}

const QUICK_KEYS: QuickKeyDef[] = [
  { label: '↑', vtBytes: '\x1b[A', fallbackKey: 'up', icon: 'up' },
  { label: '↓', vtBytes: '\x1b[B', fallbackKey: 'down', icon: 'down' },
  { label: 'Space', vtBytes: ' ', fallbackKey: 'space' },
  { label: 'Tab', vtBytes: '\t', fallbackKey: 'tab' },
  { label: 'Enter', vtBytes: '\r', fallbackKey: 'enter', icon: 'enter' },
  { label: 'Esc', vtBytes: '\x1b', fallbackKey: 'esc' },
  { label: 'Ctrl+C', vtBytes: '\x03', fallbackKey: 'ctrl+c' },
];

const PTY_LOCK_DEFAULT_TTL_MS = 10 * 60_000;

export interface InstanceLockState {
  kind: 'rotating' | 'rotating_blocked' | 'pty_lock';
  reason: string;
  message?: string;
}

/** 判定终端是否处于只读锁定态（会话新生 rotating/rotating_blocked 或未过期的 codinghub.pty_lock 标签） */
export function getInstanceLockState(
  instance: InstanceView | null | undefined,
  nowMs: number = Date.now(),
): InstanceLockState | null {
  if (!instance) return null;
  if (instance.lifecycle === 'rotating' || instance.lifecycle === 'rotating_blocked') {
    return {
      kind: instance.lifecycle,
      reason: instance.lifecycle,
    };
  }
  const rawLock = instance.labels?.['codinghub.pty_lock'];
  if (typeof rawLock === 'string' && rawLock.trim()) {
    const at = Number(instance.labels?.['codinghub.pty_lock_at']);
    const lockedAt = Number.isFinite(at) && at > 0 ? at : null;
    const ttl = Number(instance.labels?.['codinghub.pty_lock_ttl']);
    const ttlMs = Number.isFinite(ttl) && ttl > 0 ? ttl : PTY_LOCK_DEFAULT_TTL_MS;
    if (lockedAt === null || nowMs - lockedAt <= ttlMs) {
      const msg = instance.labels?.['codinghub.pty_lock_msg'];
      return {
        kind: 'pty_lock',
        reason: rawLock.trim(),
        message: typeof msg === 'string' && msg.trim() ? msg.trim() : undefined,
      };
    }
  }
  return null;
}

export function TerminalDrawer({
  instance,
  onClose,
  onInstanceAction,
}: TerminalDrawerProps) {
  const t = useT();
  const toast = useToast();
  const toastRef = useRef(toast);
  toastRef.current = toast;

  const lockState = getInstanceLockState(instance);
  const isLocked = Boolean(lockState);
  const isLockedRef = useRef(isLocked);
  isLockedRef.current = isLocked;

  const [isWide, setIsWide] = useState(false);
  const [connState, setConnState] = useState<WsConnState>('connecting');
  // 069/S2：连接状态文本改为结构化存储（kind + 原始 detail），渲染点再翻译——
  // 切换语言时抽屉文案即时跟随，无需重连（detail 为服务端原文时原样透传）。
  const [statusKind, setStatusKind] = useState<'connected' | 'closed' | 'error' | 'interrupted'>(
    'connected',
  );
  const [statusDetail, setStatusDetail] = useState('');
  const [reconnectNonce, setReconnectNonce] = useState(0);
  const [sending, setSending] = useState(false);
  const [commandInput, setCommandInput] = useState('');

  const containerRef = useRef<HTMLDivElement | null>(null);
  const termRef = useRef<XTerm | null>(null);
  const fitAddonRef = useRef<FitAddon | null>(null);
  const wsRef = useRef<WebSocket | null>(null);

  const target = instance?.address || instance?.name || '';

  useEffect(() => {
    if (!target) return;
    const container = containerRef.current;
    if (!container) return;

    let disposed = false;
    setConnState('connecting');
    setStatusKind('connected');
    setStatusDetail('');

    const term = new XTerm({
      cursorBlink: true,
      fontSize: 13,
      fontFamily:
        'ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace',
      theme: {
        background: '#090d16',
        foreground: '#e2e8f0',
        cursor: '#818cf8',
        selectionBackground: '#334155',
      },
      scrollback: 3000,
    });
    const fitAddon = new FitAddon();
    term.loadAddon(fitAddon);
    term.open(container);

    try {
      fitAddon.fit();
    } catch {
      // ignore initial layout edge cases
    }

    termRef.current = term;
    fitAddonRef.current = fitAddon;

    const cols = term.cols > 0 ? term.cols : 80;
    const rows = term.rows > 0 ? term.rows : 24;
    const token = getStoredPanelToken();
    const proto = window.location.protocol === 'https:' ? 'wss:' : 'ws:';
    const basePath = /^\/_panel(\/|$)/.test(window.location.pathname) ? '/_panel' : '';
    const wsUrl = `${proto}//${window.location.host}${basePath}/api/v1/instances/${encodeURIComponent(
      target,
    )}/ws?cols=${cols}&rows=${rows}${
      token ? `&token=${encodeURIComponent(token)}` : ''
    }`;

    const ws = new WebSocket(wsUrl);
    ws.binaryType = 'arraybuffer';
    wsRef.current = ws;

    const dataDisposable = term.onData((data) => {
      if (isLockedRef.current) return;
      if (ws.readyState === WebSocket.OPEN) {
        ws.send(JSON.stringify({ type: 'input', data }));
      }
    });

    ws.onmessage = (event) => {
      if (disposed) return;
      if (event.data instanceof ArrayBuffer) {
        term.write(new Uint8Array(event.data));
        return;
      }
      if (typeof event.data === 'string') {
        try {
          const msg = JSON.parse(event.data) as WsControlMessage;
          if (msg.type === 'connected') {
            setConnState('connected');
            setStatusKind('connected');
            setStatusDetail('');
            term.focus();
          } else if (msg.type === 'closed') {
            const reason = msg.reason || '';
            setConnState('closed');
            setStatusKind('closed');
            setStatusDetail(reason);
            term.write(
              `\r\n\x1b[2m[${
                reason
                  ? translateText('终端已结束: {reason}', { reason })
                  : translateText('终端已结束')
              }]\x1b[0m\r\n`,
            );
          } else if (msg.type === 'error') {
            const errText = msg.message || msg.error || translateText('终端 WebSocket 异常');
            setConnState('error');
            setStatusKind('error');
            setStatusDetail(errText);
            term.write(`\r\n\x1b[31m[${translateText('错误: {msg}', { msg: errText })}]\x1b[0m\r\n`);
            toastRef.current.error(translateText('终端连接异常'), errText);
          }
        } catch {
          // Ignore malformed JSON control frames
        }
      }
    };

    ws.onerror = () => {
      if (disposed) return;
      setConnState((prev) => (prev === 'closed' ? prev : 'error'));
      setStatusKind('interrupted');
      setStatusDetail('');
    };

    ws.onclose = () => {
      if (disposed) return;
      setConnState((prev) => {
        if (prev === 'error' || prev === 'closed') return prev;
        return 'closed';
      });
    };

    let resizeTimer: number | null = null;
    const syncFitAndResize = () => {
      if (disposed) return;
      try {
        fitAddon.fit();
        if (ws.readyState === WebSocket.OPEN) {
          ws.send(
            JSON.stringify({
              type: 'resize',
              cols: term.cols,
              rows: term.rows,
            }),
          );
        }
      } catch {
        // ignore resize errors during teardown
      }
    };

    const scheduleResize = () => {
      if (resizeTimer !== null) {
        window.clearTimeout(resizeTimer);
      }
      resizeTimer = window.setTimeout(() => {
        resizeTimer = null;
        syncFitAndResize();
      }, 80);
    };

    const resizeObserver = new ResizeObserver(() => {
      scheduleResize();
    });
    resizeObserver.observe(container);
    window.addEventListener('resize', scheduleResize);

    return () => {
      disposed = true;
      if (resizeTimer !== null) {
        window.clearTimeout(resizeTimer);
      }
      window.removeEventListener('resize', scheduleResize);
      resizeObserver.disconnect();
      dataDisposable.dispose();
      if (
        ws.readyState === WebSocket.OPEN ||
        ws.readyState === WebSocket.CONNECTING
      ) {
        ws.close();
      }
      if (wsRef.current === ws) {
        wsRef.current = null;
      }
      term.dispose();
      if (termRef.current === term) {
        termRef.current = null;
      }
      if (fitAddonRef.current === fitAddon) {
        fitAddonRef.current = null;
      }
    };
  }, [target, reconnectNonce]);

  useEffect(() => {
    if (!target) return;
    const timer = window.setTimeout(() => {
      try {
        fitAddonRef.current?.fit();
        const ws = wsRef.current;
        const term = termRef.current;
        if (ws && ws.readyState === WebSocket.OPEN && term) {
          ws.send(
            JSON.stringify({
              type: 'resize',
              cols: term.cols,
              rows: term.rows,
            }),
          );
        }
      } catch {
        // ignore
      }
    }, 120);
    return () => window.clearTimeout(timer);
  }, [isWide, target]);

  if (!instance) return null;

  // 069/S2：连接状态文本在渲染点翻译（结构化 statusKind/statusDetail，语言切换即时生效）
  const statusText =
    statusKind === 'closed'
      ? statusDetail
        ? t('终端已结束: {reason}', { reason: statusDetail })
        : t('终端已结束')
      : statusKind === 'interrupted'
        ? t('WebSocket 连接中断')
        : statusKind === 'error'
          ? statusDetail
          : t('已实时连接');

  const handleCopyAttach = async () => {
    const cmd = instance.attachCommand || `hc attach ${instance.name}`;
    const ok = await copyTextToClipboard(cmd);
    if (ok) {
      toast.success(t('已复制接入命令'), cmd);
    } else {
      toast.error(t('复制失败'), t('请手动复制命令'));
    }
  };

  const handleReconnect = () => {
    setReconnectNonce((n) => n + 1);
  };

  const handleSendText = async (e: React.FormEvent) => {
    e.preventDefault();
    if (isLocked) return;
    const text = commandInput.trim();
    if (!text) return;

    const ws = wsRef.current;
    if (ws && ws.readyState === WebSocket.OPEN) {
      ws.send(JSON.stringify({ type: 'input', data: `${text}\r` }));
      setCommandInput('');
      termRef.current?.focus();
      return;
    }

    setSending(true);
    try {
      await api.sendInstanceText(target, { text });
      setCommandInput('');
      toast.success(t('指令已发送'));
      onInstanceAction?.();
    } catch (err) {
      const msg = err instanceof ApiError ? err.message : t('发送指令失败');
      toast.error(t('发送失败'), msg);
    } finally {
      setSending(false);
    }
  };

  const handleSendQuickKey = async (def: QuickKeyDef) => {
    if (isLocked) return;
    const ws = wsRef.current;
    if (ws && ws.readyState === WebSocket.OPEN) {
      ws.send(JSON.stringify({ type: 'input', data: def.vtBytes }));
      termRef.current?.focus();
      return;
    }

    setSending(true);
    try {
      await api.sendInstanceKeys(target, { keys: [def.fallbackKey] });
      toast.info(t('已发送按键 {key}', { key: def.label }));
    } catch (err) {
      const msg = err instanceof ApiError ? err.message : t('发送按键失败');
      toast.error(t('按键发送失败'), msg);
    } finally {
      setSending(false);
    }
  };

  const handleInterrupt = async () => {
    if (isLocked) return;
    setSending(true);
    try {
      await api.interruptInstance(target);
      toast.warning(t('已发送中断信号'));
      onInstanceAction?.();
    } catch (err) {
      const msg = err instanceof ApiError ? err.message : t('中断失败');
      toast.error(t('中断失败'), msg);
    } finally {
      setSending(false);
    }
  };

  const connPill =
    connState === 'connected'
      ? {
          dot: 'bg-emerald-500 shadow-[0_0_8px_rgba(16,185,129,0.7)]',
          pill: 'border-emerald-500/30 bg-emerald-500/10 text-emerald-700 dark:text-emerald-300',
          label: t('实时交互中'),
        }
      : connState === 'connecting'
        ? {
            dot: 'bg-amber-500 animate-pulse',
            pill: 'border-amber-500/30 bg-amber-500/10 text-amber-700 dark:text-amber-300',
            label: t('连接中...'),
          }
        : {
            dot: 'bg-rose-500',
            pill: 'border-rose-500/30 bg-rose-500/10 text-rose-700 dark:text-rose-300',
            label: t('已断开'),
          };

  return (
    <div className="fixed inset-0 z-40 flex justify-end bg-slate-950/65 backdrop-blur-[2px]">
      <div
        className={`flex h-full w-full flex-col border-l border-slate-200 bg-white shadow-2xl transition-[max-width,width] duration-200 dark:border-slate-800 dark:bg-slate-900 ${
          isWide ? 'max-w-6xl lg:w-[92vw]' : 'max-w-3xl'
        }`}
      >
        {/* Drawer Header */}
        <div className="flex flex-wrap items-center justify-between gap-3 border-b border-slate-200 px-5 py-3.5 dark:border-slate-800">
          <div className="min-w-0 flex-1">
            <div className="flex flex-wrap items-center gap-2">
              <Terminal className="h-4 w-4 text-indigo-500" />
              <h3 className="truncate font-mono text-base font-semibold text-slate-900 dark:text-slate-100">
                {instance.name}
              </h3>
              <AgentBadge agent={instance.agent} />
              <InstanceStatusIndicator status={instance.status} />
              <span
                title={statusText || connPill.label}
                className={`inline-flex items-center gap-1.5 rounded-full border px-2.5 py-0.5 text-[11px] font-medium ${connPill.pill}`}
              >
                <span className={`h-2 w-2 rounded-full ${connPill.dot}`} />
                {connPill.label}
              </span>
            </div>
            <div className="mt-1 flex flex-wrap items-center gap-3 font-mono text-xs text-slate-500 dark:text-slate-400">
              <span>{instance.address}</span>
              {instance.cwd ? (
                <span className="truncate">{instance.cwd}</span>
              ) : null}
              {statusText && connState !== 'connected' ? (
                <span className="truncate text-rose-500 dark:text-rose-400">
                  {statusText}
                </span>
              ) : null}
            </div>
          </div>

          <div className="flex flex-wrap items-center gap-1.5">
            <button
              type="button"
              onClick={handleCopyAttach}
              className="inline-flex items-center gap-1.5 rounded-lg border border-slate-200 px-2.5 py-1.5 font-mono text-xs font-medium text-slate-700 transition-colors hover:bg-slate-100 dark:border-slate-700 dark:text-slate-300 dark:hover:bg-slate-800"
              title={t('复制终端接入命令')}
            >
              <Copy className="h-3.5 w-3.5" />
              hc attach
            </button>

            <button
              type="button"
              onClick={() => setIsWide((w) => !w)}
              className="inline-flex items-center gap-1.5 rounded-lg border border-slate-200 px-2.5 py-1.5 text-xs font-medium text-slate-700 transition-colors hover:bg-slate-100 dark:border-slate-700 dark:text-slate-300 dark:hover:bg-slate-800"
              title={isWide ? t('切换标准宽度') : t('切换宽屏显示')}
            >
              {isWide ? (
                <Minimize2 className="h-3.5 w-3.5" />
              ) : (
                <Maximize2 className="h-3.5 w-3.5" />
              )}
              {isWide ? t('标准') : t('宽屏')}
            </button>

            <button
              type="button"
              onClick={handleReconnect}
              className="inline-flex items-center gap-1.5 rounded-lg border border-slate-200 px-2.5 py-1.5 text-xs font-medium text-slate-700 transition-colors hover:bg-slate-100 dark:border-slate-700 dark:text-slate-300 dark:hover:bg-slate-800"
              title={t('重新连接实时终端')}
            >
              <RefreshCw
                className={`h-3.5 w-3.5 ${
                  connState === 'connecting' ? 'animate-spin' : ''
                }`}
              />
              {t('重连')}
            </button>

            <button
              type="button"
              onClick={onClose}
              className="rounded-lg p-1.5 text-slate-400 transition-colors hover:bg-slate-100 hover:text-slate-600 dark:hover:bg-slate-800 dark:hover:text-slate-200"
              aria-label={t('关闭终端抽屉')}
            >
              <X className="h-4 w-4" />
            </button>
          </div>
        </div>

        {/* Read-Only Lock Banner (B7-01) */}
        {lockState ? (
          <div
            role="status"
            data-testid="terminal-lock-banner"
            className="flex items-start gap-2.5 border-b border-amber-500/35 bg-amber-500/12 px-5 py-2.5 text-xs text-amber-800 dark:border-amber-400/30 dark:bg-amber-500/15 dark:text-amber-200"
          >
            <Lock className="mt-0.5 h-4 w-4 shrink-0 text-amber-600 dark:text-amber-400" />
            <div className="min-w-0 flex-1">
              <div className="font-semibold">
                {lockState.kind === 'rotating_blocked'
                  ? t('终端只读锁定：会话新生阻塞（rotating_blocked）')
                  : lockState.kind === 'rotating'
                    ? t('终端只读锁定：会话新生进行中（rotating）')
                    : t('终端只读锁定：当前处于 PTY 保护锁（{reason}）', { reason: lockState.reason })}
              </div>
              <p className="mt-0.5 text-[11px] opacity-90">
                {lockState.message
                  ? lockState.message
                  : t('为防止并发注入冲突，已拦截键盘输入、快捷按键、指令发送与中断信号，仅保留实时画面观察。')}
              </p>
            </div>
          </div>
        ) : null}

        {/* xterm.js Interactive Viewport */}
        <div
          onClick={() => termRef.current?.focus()}
          className="relative flex-1 overflow-hidden bg-[#090d16] p-2.5"
        >
          <div ref={containerRef} className="h-full w-full" />
        </div>

        {/* Quick Control Keys */}
        <div className="flex flex-wrap items-center justify-between gap-2 border-t border-slate-200 bg-slate-50 px-5 py-2 dark:border-slate-800 dark:bg-slate-950/80">
          <div className="flex flex-wrap items-center gap-1.5">
            <span className="mr-1 text-xs font-medium text-slate-500 dark:text-slate-400">
              {t('快捷按键：')}
            </span>
            {QUICK_KEYS.map((keyDef) => (
              <button
                key={keyDef.label}
                type="button"
                disabled={sending || isLocked}
                onClick={() => handleSendQuickKey(keyDef)}
                className="inline-flex items-center gap-1 rounded-md border border-slate-200 bg-white px-2.5 py-1 font-mono text-xs text-slate-700 transition-colors hover:bg-slate-100 disabled:opacity-50 dark:border-slate-700 dark:bg-slate-900 dark:text-slate-300 dark:hover:bg-slate-800"
              >
                {keyDef.icon === 'up' ? (
                  <ArrowUp className="h-3 w-3" />
                ) : keyDef.icon === 'down' ? (
                  <ArrowDown className="h-3 w-3" />
                ) : keyDef.icon === 'enter' ? (
                  <CornerDownLeft className="h-3 w-3" />
                ) : null}
                {keyDef.icon === 'up' || keyDef.icon === 'down' ? null : keyDef.label}
              </button>
            ))}
          </div>

          <button
            type="button"
            disabled={sending || isLocked}
            onClick={handleInterrupt}
            className="inline-flex items-center gap-1.5 rounded-md border border-amber-500/30 bg-amber-500/10 px-2.5 py-1 text-xs font-medium text-amber-700 transition-colors hover:bg-amber-500/20 disabled:opacity-50 dark:text-amber-300"
          >
            <OctagonX className="h-3.5 w-3.5" />
            {t('中断回合')}
          </button>
        </div>

        {/* Send Command Bar & Interactive Hint */}
        <div className="border-t border-slate-200 bg-white px-5 py-3 dark:border-slate-800 dark:bg-slate-900">
          <form onSubmit={handleSendText} className="flex items-center gap-2">
            <input
              type="text"
              value={commandInput}
              onChange={(e) => setCommandInput(e.target.value)}
              placeholder={
                isLocked
                  ? t('终端已锁定（只读观察中，暂不可发送指令）')
                  : t('可选：输入单行文本指令并回车发送...')
              }
              disabled={sending || isLocked}
              className="flex-1 rounded-lg border border-slate-200 bg-slate-50 px-3.5 py-2 font-mono text-sm text-slate-900 outline-none focus:border-indigo-500 focus:ring-2 focus:ring-indigo-500/20 disabled:cursor-not-allowed disabled:opacity-60 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
            />
            <button
              type="submit"
              disabled={sending || isLocked || !commandInput.trim()}
              className="inline-flex items-center gap-1.5 rounded-lg bg-indigo-600 px-4 py-2 text-sm font-medium text-white transition-colors hover:bg-indigo-500 disabled:opacity-50"
            >
              {sending ? (
                <Loader2 className="h-4 w-4 animate-spin" />
              ) : (
                <Send className="h-4 w-4" />
              )}
              {t('发送')}
            </button>
          </form>
          <p className="mt-1.5 text-[11px] text-slate-400 dark:text-slate-500">
            {t('提示：直接点击上方终端区域即可使用键盘（方向键 / 空格 / 回车 / Ctrl+C）与 TUI 实时交互')}
          </p>
        </div>
      </div>
    </div>
  );
}
