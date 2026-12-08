// 阶段 081 S4：原生通道的动作语义（状态 / 定位 / 复制 / 删除 / 粘贴 / 提交）。
// 这里不碰 PTY、不读屏：输入框文本由注入的 native 提供（Claude 插件或 Pi 扩展），
// 因此“提交”是直接投递一段文本，绝不经过人类草稿，也不得先清空草稿。

export const ADAPTER_ACTIONS = ['status', 'locate', 'copy', 'clear', 'paste', 'submit'];

/** 与 scripts/input/lib.mjs 的 comparable 同口径：只去行尾 padding 与整体尾部空白。 */
export function comparable(text) {
  return String(text ?? '')
    .replace(/\r/g, '')
    .split('\n')
    .map((line) => line.replace(/\s+$/, ''))
    .join('\n')
    .replace(/\s+$/, '');
}

const isObj = (v) => v && typeof v === 'object' && !Array.isArray(v);

const READY = 'idle';
const QUEUEABLE = new Set(['idle', 'busy', 'waiting']);

function exitCodeFor(reason) {
  if (reason === 'usage' || reason === 'empty_text' || reason === 'bad_request') return 2;
  if (['busy', 'waiting', 'status_unknown', 'not_ready', 'terminal_absent', 'engine_mismatch', 'term_mismatch'].includes(reason)) return 3;
  return 4;
}

/**
 * 构造处理器。native 接口：
 *   state(): Promise<{status:'idle'|'busy'|'waiting'|string, waitingFor?:string}>
 *   turns(): number           当前会话已开始的回合数（用于提交证据）
 *   read(): Promise<{text:string, cursor?:number}>
 *   fill(text): Promise<{isFilled:boolean}>    替换输入框内容
 *   submit(text, opts): Promise<{deliverAs?:string}>   直接投递，绝不改输入框
 */
export function createNativeHandler({
  native, engine, term, submitTimeoutMs = 5_000, pollMs = 100,
  now = Date.now, sleep = (ms) => new Promise((r) => setTimeout(r, ms)),
} = {}) {
  const base = () => ({ engine, term });
  const fail = (action, reason, exitCode = exitCodeFor(reason), extra = {}) => ({
    ok: false, ...base(), action, reason, exitCode, ...extra,
  });

  async function stateOf() {
    try {
      const s = await native?.state?.();
      const word = String(s?.status ?? '').toLowerCase();
      return word || 'unknown';
    } catch {
      return 'unknown';
    }
  }

  async function readBox() {
    const box = await native?.read?.();
    return { text: String(box?.text ?? ''), cursor: Number(box?.cursor ?? 0) };
  }

  /** 只有 idle 才继续；busy/waiting/未知一律 hold（fail-safe，与 S2 的 7501 口径一致）。 */
  async function requireIdle(action) {
    const word = await stateOf();
    if (word === READY) return null;
    return fail(action, word === 'unknown' ? 'status_unknown' : word);
  }

  async function actionStatus() {
    const word = await stateOf();
    const turn = Number.isInteger(native?.turns?.()) ? native.turns() : null;
    if (word === READY) {
      return { ok: true, ...base(), action: 'status', status: { state: READY }, statusWord: READY, turn, how: 'native' };
    }
    return fail('status', word === 'unknown' ? 'status_unknown' : word, undefined, {
      status: { state: word }, statusWord: word, turn, how: 'native',
    });
  }

  async function actionLocate() {
    const held = await requireIdle('locate');
    if (held) return held;
    try {
      const box = await readBox();
      return {
        ok: true, ...base(), action: 'locate', state: box.text ? 'draft' : 'ready',
        text: box.text, placeholder: false, how: 'native',
      };
    } catch {
      return fail('locate', 'read_failed');
    }
  }

  async function actionCopy() {
    const loc = await actionLocate();
    if (!loc.ok) return { ...loc, action: 'copy' };
    return {
      ok: true, ...base(), action: 'copy', state: loc.state, text: loc.text,
      placeholder: false, how: 'native',
    };
  }

  async function actionClear() {
    const held = await requireIdle('clear');
    if (held) return held;
    let before;
    try { before = await readBox(); } catch { return fail('clear', 'read_failed'); }
    if (!comparable(before.text)) {
      return { ok: true, ...base(), action: 'clear', cleared: false, was: 'ready', rounds: 0 };
    }
    let filled;
    try { filled = await native.fill(''); } catch { return fail('clear', 'fill_failed'); }
    if (filled?.isFilled === false) return fail('clear', 'fill_failed');
    let after;
    try { after = await readBox(); } catch { return fail('clear', 'read_failed'); }
    if (!comparable(after.text)) {
      return { ok: true, ...base(), action: 'clear', cleared: true, was: 'draft', rounds: 1 };
    }
    return fail('clear', 'clear_failed', undefined, { textLen: comparable(after.text).length });
  }

  async function actionPaste(text) {
    if (!String(text ?? '')) return fail('paste', 'empty_text');
    const held = await requireIdle('paste');
    if (held) return held;
    let before;
    try { before = await readBox(); } catch { return fail('paste', 'read_failed'); }
    if (comparable(before.text)) return fail('paste', 'not_ready', undefined, { state: 'draft' });
    let filled;
    try { filled = await native.fill(String(text)); } catch { return fail('paste', 'paste_failed'); }
    if (filled?.isFilled === false) return fail('paste', 'paste_failed');
    let after;
    try { after = await readBox(); } catch { return fail('paste', 'read_failed'); }
    if (comparable(after.text) !== comparable(text)) {
      return fail('paste', 'paste_mismatch', undefined, {
        expectedLen: comparable(text).length, actualLen: comparable(after.text).length,
      });
    }
    return { ok: true, ...base(), action: 'paste', pasted: true, how: 'native' };
  }

  /**
   * 直接提交一段文本：不读、不清、不覆盖输入框里的人类草稿。
   * expectText 核对的是“要投的这封信”，不是输入框内容；不一致则零投递。
   */
  async function actionSubmit(text, expectText) {
    const payload = String(text ?? '');
    if (!payload) return fail('submit', 'empty_text');
    if (expectText != null && comparable(payload) !== comparable(expectText)) {
      return fail('submit', 'not_ready', undefined, { state: 'payload_mismatch' });
    }
    const word = await stateOf();
    if (!QUEUEABLE.has(word)) return fail('submit', 'status_unknown');
    const before = Number.isInteger(native?.turns?.()) ? native.turns() : 0;
    let queued;
    try {
      queued = await native.submit(payload);
    } catch {
      return fail('submit', 'submit_failed');
    }
    const deliverAs = typeof queued?.deliverAs === 'string' ? queued.deliverAs : null;
    const isQueued = queued?.queued === true || deliverAs === 'followUp' || (word !== READY && deliverAs === 'wait');
    const accepted = queued?.accepted === true;
    const deadline = now() + Math.max(100, Number(submitTimeoutMs) || 5_000);
    for (;;) {
      const turn = Number.isInteger(native?.turns?.()) ? native.turns() : before;
      const after = await stateOf();
      if (turn > before || (after !== READY && after !== 'unknown')) {
        return {
          ok: true, ...base(), action: 'submit', submitted: !isQueued, queued: isQueued, accepted,
          draftPreserved: true, deliverAs, turn: turn > before ? turn : null,
        };
      }
      if (now() >= deadline) break;
      await sleep(Math.max(20, Number(pollMs) || 100));
    }
    if (accepted) {
      return {
        ok: true, ...base(), action: 'submit', accepted: true,
        submitted: false, queued: isQueued, uncertain: true, draftPreserved: true, deliverAs,
      };
    }
    return fail('submit', 'submit_timeout', undefined, { accepted: false, deliverAs, draftPreserved: true, queued: isQueued, submitted: false });
  }

  async function handle(request) {
    if (!isObj(request)) return fail('unknown', 'bad_request');
    const action = typeof request.action === 'string' ? request.action : 'unknown';
    if (!ADAPTER_ACTIONS.includes(action)) return fail(action, 'usage');
    if (String(request.term ?? '') !== String(term ?? '')) return fail(action, 'term_mismatch');
    if (String(request.engine ?? '') !== String(engine ?? '')) return fail(action, 'engine_mismatch');
    const requestId = isRequestIdLike(request.id) ? request.id : null;
    const res = await dispatch(action, request);
    return requestId ? { ...res, requestId } : res;
  }

  function isRequestIdLike(value) {
    return typeof value === 'string' && /^[A-Za-z0-9._-]{1,80}$/.test(value);
  }

  async function dispatch(action, request) {
    switch (action) {
      case 'status': return actionStatus();
      case 'locate': return actionLocate();
      case 'copy': return actionCopy();
      case 'clear': return actionClear();
      case 'paste': return actionPaste(request.text);
      case 'submit': return actionSubmit(request.text, request.expectText ?? null);
      default: return fail(action, 'usage');
    }
  }

  return { handle, actions: ADAPTER_ACTIONS.slice() };
}
