// Stage 134 S1a (T559): subcli 双终端后端统一入口 —— tmux（保留）+ herdr（新缺省）。
// 后端选择优先级（C535 裁决）：roster `backend:` ＞ CODINGHUB_SUBCLI_BACKEND ＞
// 显式 CODINGHUB_SUBCLI_TMUX_SOCKET 回落 tmux ＞ 缺省 herdr。

import { herdrBackend, herdrTerminalNameForJob } from './herdr.mjs';
import { tmuxBackend } from './tmux.mjs';

export { herdrTerminalNameForJob };
export { herdrBackend, tmuxBackend };

/** 归一后端名：仅认 'herdr' | 'tmux'（大小写不敏感、去空白），其余返回 null。 */
export function normalizeSubcliBackendName(value) {
  const s = typeof value === 'string' ? value.trim().toLowerCase() : '';
  return s === 'herdr' || s === 'tmux' ? s : null;
}

/** 按名取后端单例（未知后端名抛错，绝不静默回退）。 */
export function getBackend(name) {
  const normalized = normalizeSubcliBackendName(name);
  if (normalized === 'herdr') return herdrBackend;
  if (normalized === 'tmux') return tmuxBackend;
  throw new Error(`未知 subcli backend: ${String(name ?? '')}`);
}

/**
 * 解析本次 spawn 的后端（C535 四级优先级）：
 * 1. `roster.subcliConfig.backend` 显式值 → reason 'roster'；
 * 2. `CODINGHUB_SUBCLI_BACKEND` 显式值 → reason 'env'；
 * 3. `CODINGHUB_SUBCLI_TMUX_SOCKET` 非空显式设置 → tmux / reason 'tmux-socket'；
 * 4. 其余缺省 → herdr / reason 'default'。
 */
export function resolveSubcliBackend(roster, env = process.env) {
  const rosterBackend = normalizeSubcliBackendName(roster?.subcliConfig?.backend);
  if (rosterBackend) return { backend: rosterBackend, backendReason: 'roster' };

  const envBackend = normalizeSubcliBackendName(env?.CODINGHUB_SUBCLI_BACKEND);
  if (envBackend) return { backend: envBackend, backendReason: 'env' };

  const tmuxSocket = typeof env?.CODINGHUB_SUBCLI_TMUX_SOCKET === 'string'
    ? env.CODINGHUB_SUBCLI_TMUX_SOCKET.trim()
    : '';
  if (tmuxSocket) return { backend: 'tmux', backendReason: 'tmux-socket' };

  return { backend: 'herdr', backendReason: 'default' };
}
