// 邮局步骤层：`/` 空框探针（阶段 092 S3 / AT4 可选步骤）。
// 目的：投递前确认斜杠命令菜单可用且用退格可复原，绝不把 `/` 留在输入框、绝不用 esc（会打断任务）。
// 是否启用完全读配置 `mailSpec.slashProbe`；本文件零引擎名字面量。
import { getEngineSpec, getMailSpec } from '../../engines.mjs';
import { buildMenuRegex, getInputSpec, locateInput } from '../../input/lib.mjs';
import { pasteTextNoEnter } from '../../pty-lock.mjs';
import { readPlainTextAsync, sendKeysVia } from './screen.mjs';

const DEFAULT_WAIT_MS = 150;

function readMailSpec(engine, override) {
  if (override && typeof override === 'object') return override;
  try {
    const raw = getEngineSpec(String(engine ?? ''))?.mail;
    if (raw && typeof raw === 'object') return raw;
  } catch { /* 配置不可读：回落归一化视图 */ }
  return getMailSpec(engine);
}

function waitFn(ctx, opts) {
  if (typeof opts.sleep === 'function') return opts.sleep;
  if (typeof ctx?.sleep === 'function') return (ms) => ctx.sleep(ms);
  return (ms) => new Promise((resolve) => setTimeout(resolve, Math.max(0, Number(ms) || 0)));
}

function pasteFn(ctx, opts) {
  if (typeof opts.pasteNoEnter === 'function') return opts.pasteNoEnter;
  if (typeof ctx?.pasteNoEnter === 'function') return ctx.pasteNoEnter;
  return (term, text) => pasteTextNoEnter(term, text);
}

function readFn(ctx, opts) {
  if (typeof opts.readScreen === 'function') return opts.readScreen;
  if (typeof ctx?.readScreen === 'function') return ctx.readScreen;
  return (term) => readPlainTextAsync(ctx, term);
}

function menuVisible(text, menuRe) {
  if (!menuRe || typeof text !== 'string') return false;
  return text.split('\n').some((line) => {
    menuRe.lastIndex = 0;
    return menuRe.test(line);
  });
}

/**
 * `/` 空框探针：不回车粘贴 `/` → 短时读屏确认菜单弹出 → 退格删除 → 复读屏确认菜单收起、框体复原。
 * - `mailSpec.slashProbe !== true`：直接返回 { skipped: true, ok: true, reason: 'disabled' }，零按键。
 * - 启用：返回 { skipped: false, ok, menuDetected, restored, reason? }。
 * opts：waitMs（默认 150，活参数）/ sleep / pasteNoEnter / readScreen / mailSpec / term。
 */
export async function probeSlashEmptyBox(ctx, member, opts = {}) {
  const engine = String(member?.engine ?? opts.engine ?? '');
  const mailSpec = readMailSpec(engine, opts.mailSpec ?? member?.mailSpec);
  if (mailSpec?.slashProbe !== true) {
    return { skipped: true, ok: true, reason: 'disabled' };
  }

  const term = String(opts.term ?? member?.hcTerm ?? member?.term ?? '');
  const waitMs = Number.isFinite(Number(opts.waitMs)) && Number(opts.waitMs) >= 0
    ? Number(opts.waitMs)
    : DEFAULT_WAIT_MS;
  const spec = getInputSpec(engine);
  const menuRe = buildMenuRegex(spec);
  const sleep = waitFn(ctx, opts);
  const paste = pasteFn(ctx, opts);
  const read = readFn(ctx, opts);

  // 1) 不回车粘贴单个 `/`（绝不用带回车原语）。
  try {
    await paste(term, '/');
  } catch (err) {
    return { skipped: false, ok: false, menuDetected: false, restored: false, reason: `paste_failed_${String(err?.code ?? 'error')}` };
  }

  // 2) 短时读屏：斜杠命令菜单应在提示符附近弹出。
  await sleep(waitMs);
  const shown = await read(term);
  const menuDetected = Boolean(shown && !shown.error && menuVisible(shown.text, menuRe));

  // 3) 退格删掉 `/`（绝不用 esc，避免打断正在进行的回合）。
  const keys = await sendKeysVia(ctx, term, ['backspace']);
  if (keys?.error) {
    return { skipped: false, ok: false, menuDetected, restored: false, reason: `backspace_failed_${String(keys.error)}` };
  }

  // 4) 复读屏：菜单收起且输入框回到可识别状态（ready/draft/placeholder）。
  await sleep(waitMs);
  const after = await read(term);
  if (!after || after.error) {
    return { skipped: false, ok: false, menuDetected, restored: false, reason: 'reread_failed' };
  }
  const stillMenu = menuVisible(after.text, menuRe);
  const loc = locateInput(after.text, spec);
  const restored = !stillMenu && loc.state !== 'ambiguous';
  const ok = menuDetected && restored;
  const result = { skipped: false, ok, menuDetected, restored };
  if (!ok) result.reason = menuDetected ? 'no_restore' : 'menu_not_detected';
  return result;
}
