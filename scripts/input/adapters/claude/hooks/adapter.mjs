// 阶段 081 S4：Claude Code 2.1.333 的 hooks 模块（可选原生通道，默认关闭）。
// 运行时只在设置了 CODINGHUB_INPUT_ADAPTER_DIR + HC_TERMINAL_ID 的会话里启用；
// 否则注册即返回，不建目录、不装定时器。所有差异都来自 core.mjs，本文件只做计时与文件搬运。

import { createNativeHandler } from './core.mjs';

export const CLAUDE_ADAPTER_ENGINE = 'claude';
/** 本模块只对这些构建的公开插件 API 做过类型核对；换版本需重新核对 types/claude-code.d.ts。 */
export const CLAUDE_TESTED_VERSION = '2.1.333';
export const POLL_MS = 250;
export const FILE_TTL_MS = 60_000;

const joinPath = (dir, name) => `${String(dir).replace(/\/+$/, '')}/${name}`;
const ID_RE = /^[A-Za-z0-9._-]{1,80}$/;
const isAbsolute = (p) => typeof p === 'string' && p.startsWith('/');

/** 适配器进程自己的终端地址：herdr 注入的 HC_TERMINAL_ID，探针可用显式变量覆盖。 */
export async function resolveClaudeTerm($) {
  const injected = await $.env.get('HC_TERMINAL_ID');
  if (typeof injected === 'string' && injected.trim()) return injected.trim();
  const explicit = await $.env.get('CODINGHUB_INPUT_ADAPTER_TERM');
  return typeof explicit === 'string' ? explicit.trim() : '';
}

export async function resolveClaudeDir($) {
  const dir = await $.env.get('CODINGHUB_INPUT_ADAPTER_DIR');
  return isAbsolute(dir) ? dir : '';
}

/**
 * 可测试的 Claude 运行时：把 $ 注入进来，不注册事件。
 * native.submit 用默认 wait:true（忙时排队），全程不碰输入框草稿。
 */
export function createClaudeAdapter({ term, submitTimeoutMs = 5_000 } = {}) {
  let $ref = null;
  let turns = 0;
  let lastState = { status: 'unknown' };
  let ticking = false;

  const native = {
    async state() {
      if (!$ref) return lastState;
      try {
        const info = await $ref.session.info();
        return info?.state ?? lastState;
      } catch {
        return lastState;
      }
    },
    turns: () => turns,
    async read() {
      if (!$ref) throw new Error('claude adapter not attached');
      const box = await $ref.prompt.read();
      return { text: String(box?.text ?? ''), cursor: Number(box?.cursor ?? 0) };
    },
    async fill(text) {
      if (!$ref) throw new Error('claude adapter not attached');
      const r = await $ref.prompt.fill({ text: String(text), mode: 'replace' });
      return { isFilled: r?.isFilled === true };
    },
    async submit(text) {
      if (!$ref) throw new Error('claude adapter not attached');
      const input = { text: String(text), asUser: true };
      let current = lastState;
      try { current = $ref.session.info ? (await $ref.session.info())?.state ?? current : current; } catch { /* 用最近事件状态 */ }
      // busy/waiting 时默认 wait:true 已由引擎排队；立即确认 accepted，避免客户端超时后重发。
      if (current?.status && current.status !== 'idle' && current.status !== 'unknown') {
        void $ref.prompt.submit(input).catch(() => {});
        return { accepted: true, deliverAs: 'wait', queued: true };
      }
      await $ref.prompt.submit(input);
      return { accepted: true, deliverAs: 'wait', queued: false };
    },
  };

  const handler = createNativeHandler({
    native, engine: CLAUDE_ADAPTER_ENGINE, term, submitTimeoutMs,
  });

  async function prune(dir) {
    let entries = [];
    try { entries = await $ref.fs.list(dir); } catch { return; }
    const now = await $ref.clock.now();
    for (const entry of entries) {
      if (entry?.kind !== 'file') continue;
      if (!String(entry.name).endsWith('.json') && !String(entry.name).endsWith('.tmp')) continue;
      if (now - Number(entry.mtimeMs ?? now) <= FILE_TTL_MS) continue;
      await $ref.fs.remove(joinPath(dir, entry.name)).catch(() => {});
    }
  }

  return {
    term,
    handler,
    native,
    attach($) { $ref = $; },
    noteState(e) {
      const status = String(e?.status ?? '');
      if (!status) {
        lastState = { status: 'unknown' };
        return;
      }
      lastState = { status };
      if (e?.waitingFor) lastState.waitingFor = e.waitingFor;
    },
    bumpTurn() { turns += 1; },
    turns: () => turns,
    /** 处理当前请求目录；同一时刻只跑一轮，异常不外抛。 */
    async tick(dir) {
      if (!$ref || ticking || !dir) return;
      ticking = true;
      const reqDir = joinPath(dir, 'requests');
      const resDir = joinPath(dir, 'responses');
      try {
        let entries = [];
        try { entries = await $ref.fs.list(reqDir); } catch { entries = []; }
        for (const entry of entries) {
          if (entry?.kind !== 'file' || !String(entry.name).endsWith('.json')) continue;
          const reqPath = joinPath(reqDir, entry.name);
          let request;
          try {
            request = JSON.parse(await $ref.fs.read(reqPath));
          } catch {
            await $ref.fs.remove(reqPath).catch(() => {});
            continue;
          }
          if (!ID_RE.test(String(request?.id ?? ''))) {
            await $ref.fs.remove(reqPath).catch(() => {});
            continue;
          }
          let response;
          try {
            response = await handler.handle(request);
          } catch {
            response = {
              ok: false, action: String(request?.action ?? 'unknown'),
              engine: CLAUDE_ADAPTER_ENGINE, term, reason: 'adapter_error', exitCode: 4,
            };
          }
          const resPath = joinPath(resDir, `${request.id}.json`);
          await $ref.fs.write(resPath, `${JSON.stringify(response)}\n`, { ifVersion: 0 }).catch(() => {});
          await $ref.fs.remove(reqPath).catch(() => {});
        }
        await prune(reqDir);
        await prune(resDir);
      } finally {
        ticking = false;
      }
    },
  };
}

/** 插件入口：`export function register(on, options)`。 */
export function register(on, _options = {}) {
  let adapter = null;
  let cancel = null;
  let activeDir = '';

  on('session.start', async ($, e, next) => {
    try {
      const dir = await resolveClaudeDir($);
      const term = await resolveClaudeTerm($);
      if (dir && term) {
        activeDir = dir;
        adapter = createClaudeAdapter({ term });
        adapter.attach({
          session: { info: () => $.session.info() },
          prompt: {
            read: () => $.prompt.read(),
            fill: (input) => $.prompt.fill(input),
            submit: (input) => $.prompt.submit(input),
          },
          fs: {
            list: (path) => $.fs.list(path),
            read: (path) => $.fs.read(path),
            write: (path, data, options) => $.fs.write(path, data, options),
            remove: (path) => $.fs.remove(path),
          },
          clock: { now: () => $.clock.now() },
        });
        const responseRoot = joinPath(dir, 'responses');
        await $.fs.write(
          joinPath(dir, 'state.json'),
          `${JSON.stringify({
            version: 1, engine: CLAUDE_ADAPTER_ENGINE, term,
            testedVersion: CLAUDE_TESTED_VERSION, at: await $.clock.now(),
          })}\n`,
        ).catch(() => {});
        await $.fs.write(`${responseRoot}/.keep`, '', { ifVersion: 0 }).catch(() => {});
        cancel?.();
        cancel = $.clock.every(POLL_MS, () => { void adapter?.tick(dir); });
      }
    } catch {
      // 原生通道是可选项：任何启用失败都退回 PTY 路径，绝不打断会话。
      adapter = null;
      activeDir = '';
    }
    return next(e);
  });

  on('turn.start', (_$, e, next) => {
    if (adapter && e?.agentId === undefined) adapter.bumpTurn();
    return next(e);
  });

  on('session.state', (_$, e, next) => {
    adapter?.noteState(e);
    return next(e);
  });

  on('session.end', async ($, e, next) => {
    cancel?.();
    cancel = null;
    adapter = null;
    if (activeDir) await $.fs.remove(joinPath(activeDir, 'state.json')).catch(() => {});
    activeDir = '';
    return next(e);
  });
}
