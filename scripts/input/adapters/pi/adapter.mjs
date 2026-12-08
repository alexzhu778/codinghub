// 阶段 081 S4：pi 1.6.0 扩展（可选原生通道，默认关闭）。
// 由 `pi -e <this file>` 或显式 extensions 列表加载；只在设置
// CODINGHUB_INPUT_ADAPTER_DIR + HC_TERMINAL_ID 的会话里启用，不写用户配置。
// 直接投递用 pi.sendUserMessage，忙时 deliverAs:'followUp'；永不改动人类草稿。

import { createNativeHandler } from '../core.mjs';
import {
  RESPONSE_DIR, REQUEST_DIR, ensureAdapterDirs, listJson, pruneDir, readJson,
  removeQuiet, removeState, responsePath, writeExclusive, writeState,
} from '../protocol.mjs';

export const PI_ADAPTER_ENGINE = 'pi';
export const PI_TESTED_VERSION = '1.6.0';
export const POLL_MS = 250;

/**
 * 可测试的 Pi 运行时：注入 pi API，ctx 由会话事件推进。
 * native.submit 在忙时排队，绝不 setEditorText / 清空草稿。
 */
export function createPiAdapter({ pi, term, dir, submitTimeoutMs = 5_000, now = Date.now } = {}) {
  let ctxRef = null;
  let waiting = false;
  let turns = 0;
  let ticking = false;

  const native = {
    async state() {
      if (!ctxRef) return { status: 'unknown' };
      if (waiting) return { status: 'waiting' };
      return { status: ctxRef.isIdle() ? 'idle' : 'busy' };
    },
    turns: () => turns,
    async read() {
      if (!ctxRef) throw new Error('pi adapter not attached');
      return { text: String(ctxRef.ui.getEditorText() ?? '') };
    },
    async fill(text) {
      if (!ctxRef) throw new Error('pi adapter not attached');
      ctxRef.ui.setEditorText(String(text));
      return { isFilled: true };
    },
    async submit(text) {
      if (!ctxRef) throw new Error('pi adapter not attached');
      if (ctxRef.isIdle()) {
        try {
          pi.sendUserMessage(String(text));
          return { accepted: true, deliverAs: 'turn' };
        } catch {
          // 检查与发送之间转为忙：退回排队，不重试覆盖。
        }
      }
      pi.sendUserMessage(String(text), { deliverAs: 'followUp' });
      return { accepted: true, deliverAs: 'followUp' };
    },
  };

  const handler = createNativeHandler({
    native, engine: PI_ADAPTER_ENGINE, term, submitTimeoutMs, now,
  });

  async function tick() {
    if (!dir || !ctxRef || ticking) return;
    ticking = true;
    try {
      for (const name of listJson(`${dir}/${REQUEST_DIR}`)) {
        const reqPath = `${dir}/${REQUEST_DIR}/${name}`;
        const parsed = readJson(reqPath);
        if (!parsed.ok) {
          removeQuiet(reqPath);
          continue;
        }
        const request = parsed.value;
        let response;
        try {
          response = await handler.handle(request);
        } catch {
          response = {
            ok: false, action: String(request?.action ?? 'unknown'),
            engine: PI_ADAPTER_ENGINE, term, reason: 'adapter_error', exitCode: 4,
          };
        }
        if (typeof request?.id === 'string' && /^[A-Za-z0-9._-]{1,80}$/.test(request.id)) {
          try { writeExclusive(responsePath(dir, request.id), response); } catch { /* 已有响应 */ }
        }
        removeQuiet(reqPath);
      }
      pruneDir(`${dir}/${REQUEST_DIR}`, { now: now() });
      pruneDir(`${dir}/${RESPONSE_DIR}`, { now: now() });
    } finally {
      ticking = false;
    }
  }

  return {
    term,
    dir,
    handler,
    native,
    attach(ctx) { ctxRef = ctx; },
    detach() { ctxRef = null; },
    bumpTurn() { turns += 1; },
    setWaiting(value) { waiting = value === true; },
    turns: () => turns,
    tick,
  };
}

/** 扩展入口：由 pi 加载时注册生命周期与定时器。 */
export default function registerPiAdapter(pi) {
  let adapter = null;
  let timer = null;

  pi.on('session_start', async (_event, ctx) => {
    try {
      const term = String(process.env.CODINGHUB_INPUT_ADAPTER_TERM || process.env.HC_TERMINAL_ID || '').trim();
      const dir = String(process.env.CODINGHUB_INPUT_ADAPTER_DIR || '').trim();
      if (!term || !dir.startsWith('/')) return;
      ensureAdapterDirs(dir);
      writeState(dir, { version: 1, engine: PI_ADAPTER_ENGINE, term, testedVersion: PI_TESTED_VERSION, at: Date.now() });
      adapter = createPiAdapter({ pi, term, dir });
      adapter.attach(ctx);
      timer = setInterval(() => { void adapter?.tick(); }, POLL_MS);
      timer.unref?.();
    } catch {
      adapter = null;
    }
  });

  pi.on('turn_start', (_event, ctx) => {
    adapter?.attach?.(ctx);
    adapter?.bumpTurn?.();
  });

  pi.on('agent_settled', (_event, ctx) => { adapter?.attach?.(ctx); });
  pi.on('ui_prompt_start', () => { adapter?.setWaiting?.(true); });
  pi.on('ui_prompt_end', () => { adapter?.setWaiting?.(false); });

  pi.on('session_shutdown', () => {
    if (timer) clearInterval(timer);
    timer = null;
    const dir = adapter?.dir;
    adapter?.detach?.();
    adapter = null;
    if (dir) removeState(dir);
  });
}
