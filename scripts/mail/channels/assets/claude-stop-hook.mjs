#!/usr/bin/env node
// Claude Code Stop 钩子：回合结束时若席位信筒有信，就以 {"decision":"block"} 让 claude 续投一封。
// 只做「续投」，不能从空闲自发起回合（首封必须由第一道通道触发出一个回合）。
// 通用化实现：全部路径与上限来自环境变量，禁止硬编码任何席位 / 临时目录。
//
// 环境变量：
//   CODINGHUB_CLAUDE_HOOK_SPOOL      信筒 jsonl（一行一封；兼容纯文本行）
//   CODINGHUB_CLAUDE_HOOK_LOG        回执日志 jsonl（block / pass 记录）
//   CODINGHUB_CLAUDE_HOOK_COUNTER    连续续投计数文件
//   CODINGHUB_CLAUDE_HOOK_MAX_CHAIN  单链条续投上限（默认 8）
//
// stdin：Claude 钩子 JSON（读取 hook_event_name 与 stop_hook_active）。
// stdout：命中时输出 {"decision":"block","reason":"<信件正文>"}；否则不输出。
// 退出码恒为 0（钩子失败不得阻断 claude 收尾）。

import { appendFileSync, chmodSync, readFileSync, renameSync, unlinkSync, writeFileSync } from 'node:fs';
import { randomBytes } from 'node:crypto';

const SPOOL = process.env.CODINGHUB_CLAUDE_HOOK_SPOOL || '';
const LOG = process.env.CODINGHUB_CLAUDE_HOOK_LOG || '';
const COUNTER = process.env.CODINGHUB_CLAUDE_HOOK_COUNTER || '';
const parsedMax = Number.parseInt(process.env.CODINGHUB_CLAUDE_HOOK_MAX_CHAIN || '8', 10);
const MAX_CHAIN = Number.isFinite(parsedMax) && parsedMax >= 1 ? parsedMax : 8;

function readStdin() {
  try {
    return readFileSync(0, 'utf8');
  } catch {
    return '';
  }
}

function parseHookEvent(text) {
  try {
    const value = JSON.parse(text || '{}');
    return value && typeof value === 'object' && !Array.isArray(value) ? value : {};
  } catch {
    return {};
  }
}

function readCounter() {
  if (!COUNTER) return 0;
  try {
    const value = Number.parseInt(readFileSync(COUNTER, 'utf8'), 10);
    return Number.isFinite(value) && value >= 0 ? value : 0;
  } catch {
    return 0;
  }
}

function writePrivateFile(file, content) {
  const tmp = `${file}.tmp-${process.pid}-${randomBytes(4).toString('hex')}`;
  writeFileSync(tmp, content, { mode: 0o600 });
  try {
    chmodSync(tmp, 0o600);
  } catch {
    /* 非 POSIX 环境忽略 */
  }
  try {
    renameSync(tmp, file);
  } catch (err) {
    try {
      unlinkSync(tmp);
    } catch {
      /* 忽略 */
    }
    throw err;
  }
}

function writeCounter(value) {
  if (!COUNTER) return;
  writePrivateFile(COUNTER, String(value));
}

function readSpoolLines() {
  if (!SPOOL) return [];
  try {
    return readFileSync(SPOOL, 'utf8')
      .split('\n')
      .filter((line) => line.trim().length > 0);
  } catch {
    return [];
  }
}

/** JSON 行 → { id, text }；纯文本行向后兼容为 { id: null, text }。 */
function parseEntry(line) {
  const trimmed = line.trim();
  try {
    const value = JSON.parse(trimmed);
    if (typeof value === 'string') return { id: null, text: value };
    if (value && typeof value === 'object' && !Array.isArray(value)) {
      return {
        id: value.id ?? null,
        text: typeof value.text === 'string' ? value.text : String(value.text ?? ''),
      };
    }
  } catch {
    /* 纯文本行 */
  }
  return { id: null, text: trimmed };
}

function appendLog(record) {
  if (!LOG) return;
  try {
    appendFileSync(LOG, `${JSON.stringify(record)}\n`, { mode: 0o600 });
    chmodSync(LOG, 0o600);
  } catch {
    /* 日志失败不影响投递 */
  }
}

const hookEvent = parseHookEvent(readStdin());
const record = {
  t: new Date().toISOString(),
  id: null,
  action: 'pass',
  chain: 0,
  stop_hook_active: hookEvent.stop_hook_active ?? null,
  hook_event: hookEvent.hook_event_name ?? null,
};

let output = null;
try {
  const chain = readCounter();
  const lines = readSpoolLines();
  if (lines.length > 0 && chain < MAX_CHAIN) {
    const [head, ...rest] = lines;
    const entry = parseEntry(head);
    // 先原子写回剩余信，再计数与输出：写回失败绝不投递，避免下一轮重复。
    writePrivateFile(SPOOL, rest.length > 0 ? `${rest.join('\n')}\n` : '');
    const nextChain = chain + 1;
    try {
      writeCounter(nextChain);
    } catch {
      /* 计数失败不阻断本次投递 */
    }
    record.id = entry.id;
    record.action = 'block';
    record.chain = nextChain;
    output = JSON.stringify({ decision: 'block', reason: entry.text });
  } else {
    // 信筒为空或已达单链条上限：放行并归零计数（下一回合重新开始计数）。
    writeCounter(0);
    if (lines.length > 0) record.reason = 'max_chain';
  }
} catch (err) {
  record.action = 'pass';
  record.error = String(err?.message ?? err);
  try {
    writeCounter(0);
  } catch {
    /* 忽略 */
  }
}

appendLog(record);
if (output !== null) process.stdout.write(output);
process.exit(0);
