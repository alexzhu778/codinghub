#!/usr/bin/env node
// pi / omp 收件箱扩展（`-e <本文件>` 加载，禁止与 -ne / --no-extensions 同用）。
//
// 轮询席位私有目录的 spool.jsonl → `pi.sendUserMessage`：
//   - 空闲：sendUserMessage(text)（起新回合）；
//   - 忙时：sendUserMessage(text, { deliverAs }) —— 默认 followUp 保序（pi steer 会丢前指令）。
// agent_start / agent_end 既作忙闲判据，也写自报状态文件（ext.state.json / ext.log）。
//
// 环境变量：
//   CODINGHUB_EXT_INBOX_DIR       席位收件目录（0700；缺省 <tmp>/codinghub-ext-inbox/pid-<pid>）
//   CODINGHUB_EXT_INBOX_POLL_MS   轮询间隔（默认 100，最小 20）
//   CODINGHUB_EXT_DELIVER_AS_BUSY 忙时投递方式（followUp | steer | nextTurn | aside，默认 followUp）
//
// 落盘：
//   ext.state.json  { pid, loadedAt, busy, lastEvent, ... }（原子写；卸载时删除）
//   ext.log         全量事件 JSONL（ext-loaded / agent_start / agent_end / sent / send-late-error /
//                   bad-entry / ext-unloaded）
//   spool.jsonl     投递方写入，本扩展读取后原子取走（rename 后再读，防丢新写入）
//   ack.jsonl       每条 sendUserMessage 的入队结果（{ t, ev: 'sent', id, busy, mode, ok, err }）
//
// 入队判据（ADMIT_RACE_MS = 80）：真实 omp 的 sendUserMessage Promise 要等整轮 LLM 回复结束
// （agent_end）才 resolve，直接 await 既赶不上 ackTimeoutMs，也会把轮询锁死在整轮回合里。
// 故只等有界竞态窗口：同步抛错或窗口内 reject 才判失败；窗口内 resolve、或窗口后仍 pending
// （引擎已受理并开始回合）即立刻写 ok:true 并释放轮询，忙态后续信照常以 deliverAs 入队。
//
// 全部路径来自环境变量或 os.tmpdir()，禁止硬编码任何固定临时目录。

import {
  appendFileSync,
  chmodSync,
  existsSync,
  mkdirSync,
  readFileSync,
  renameSync,
  statSync,
  unlinkSync,
  writeFileSync,
} from 'node:fs';
import { join } from 'node:path';
import { tmpdir } from 'node:os';

const DELIVER_AS_VALUES = new Set(['followUp', 'steer', 'nextTurn', 'aside']);

/** 入队判据竞态窗口（ms）：窗口内 resolve/reject 判真，窗口后仍 pending 视为引擎已受理。 */
const ADMIT_RACE_MS = 80;

function ensurePrivateDir(dir) {
  let existed = true;
  try {
    statSync(dir);
  } catch {
    existed = false;
  }
  mkdirSync(dir, { recursive: true, mode: 0o700 });
  if (!existed) {
    try {
      chmodSync(dir, 0o700);
    } catch {
      /* 非 POSIX 环境忽略 */
    }
  }
}

function writePrivateAtomic(file, content) {
  const tmp = `${file}.tmp-${process.pid}-${Math.random().toString(16).slice(2)}`;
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

function appendPrivate(file, line) {
  appendFileSync(file, line, { mode: 0o600 });
  try {
    chmodSync(file, 0o600);
  } catch {
    /* 非 POSIX 环境忽略 */
  }
}

/** 解析本次扩展实例的目录与参数（每次加载都从 env 读，便于测试隔离）。 */
export function resolveSettings(env = process.env) {
  const explicit = String(env.CODINGHUB_EXT_INBOX_DIR ?? '').trim();
  let dir = explicit;
  if (dir.length === 0) {
    const xdg = String(env.XDG_RUNTIME_DIR ?? '').trim();
    dir = xdg.length > 0
      ? join(xdg, 'codinghub-ext-inbox', `pid-${process.pid}`)
      : join(tmpdir(), 'codinghub-ext-inbox', `pid-${process.pid}`);
  }
  const pollRaw = Number.parseInt(String(env.CODINGHUB_EXT_INBOX_POLL_MS ?? ''), 10);
  const pollMs = Number.isFinite(pollRaw) && pollRaw >= 20 ? pollRaw : 100;
  const deliverRaw = String(env.CODINGHUB_EXT_DELIVER_AS_BUSY ?? '').trim();
  const deliverAsBusy = DELIVER_AS_VALUES.has(deliverRaw) ? deliverRaw : 'followUp';
  return { dir, pollMs, deliverAsBusy };
}

/** 席位收件目录固定文件名。 */
export function extPaths(dir) {
  return {
    dir,
    statePath: join(dir, 'ext.state.json'),
    logPath: join(dir, 'ext.log'),
    spoolPath: join(dir, 'spool.jsonl'),
    ackPath: join(dir, 'ack.jsonl'),
  };
}

export default function codinghubExtInbox(pi) {
  const settings = resolveSettings(process.env);
  const paths = extPaths(settings.dir);
  ensurePrivateDir(paths.dir);

  const loadedAt = new Date().toISOString();
  let busy = false;
  let polling = false;
  let disposed = false;
  const subscriptions = [];

  const log = (record) => {
    try {
      appendPrivate(paths.logPath, `${JSON.stringify({ t: new Date().toISOString(), pid: process.pid, ...record })}\n`);
    } catch {
      /* 日志失败不影响投递 */
    }
  };

  const writeState = (lastEvent) => {
    try {
      writePrivateAtomic(
        paths.statePath,
        JSON.stringify({ pid: process.pid, loadedAt, busy, lastEvent }),
      );
    } catch {
      /* 状态写失败不阻断 */
    }
  };

  writeState('ext-loaded');
  log({ ev: 'ext-loaded', dir: paths.dir, pollMs: settings.pollMs, deliverAsBusy: settings.deliverAsBusy });

  if (typeof pi?.on === 'function') {
    for (const event of ['agent_start', 'agent_end']) {
      try {
        const off = pi.on(event, () => {
          if (disposed) return;
          busy = event === 'agent_start';
          writeState(event);
          log({ ev: event });
        });
        if (typeof off === 'function') subscriptions.push(off);
      } catch (err) {
        log({ ev: 'subscribe-error', event, err: String(err?.message ?? err) });
      }
    }
    try {
      pi.on('session_start', () => log({ ev: 'session_start' }));
    } catch {
      /* 老版本引擎无该事件时忽略 */
    }
  }

  /** 原子取走 spool（rename 后再读，期间新写入落到新文件，不丢信）。 */
  const takeSpool = () => {
    if (!existsSync(paths.spoolPath)) return [];
    const frozen = `${paths.spoolPath}.take-${process.pid}-${Date.now()}-${Math.random().toString(16).slice(2)}`;
    try {
      renameSync(paths.spoolPath, frozen);
    } catch {
      return [];
    }
    let text = '';
    try {
      text = readFileSync(frozen, 'utf8');
    } catch {
      text = '';
    } finally {
      try {
        unlinkSync(frozen);
      } catch {
        /* 忽略 */
      }
    }
    return text.split('\n').filter((line) => line.trim().length > 0);
  };

  const recordAck = (record) => {
    log(record);
    try {
      appendPrivate(paths.ackPath, `${JSON.stringify({ ...record, pid: process.pid })}\n`);
    } catch {
      /* 回执失败不影响后续投递 */
    }
  };

  /**
   * 有界入队判据（详见文件头）。返回 { admitted: true } 或 { admitted: false, err }。
   * 窗口过后仍 pending 的 Promise 挂 catch 记 send-late-error，绝不留未捕获拒绝。
   */
  const admitWithinRace = (value, id) => {
    const promise = Promise.resolve(value);
    return new Promise((resolve) => {
      let settled = false;
      let timer = null;
      const settle = (result) => {
        if (settled) return;
        settled = true;
        if (timer !== null) {
          clearTimeout(timer);
          timer = null;
        }
        resolve(result);
      };
      timer = setTimeout(() => {
        timer = null;
        settle({ admitted: true });
        promise.catch((e) => {
          log({ ev: 'send-late-error', id, err: String(e?.message ?? e).slice(0, 200) });
        });
      }, ADMIT_RACE_MS);
      if (typeof timer?.unref === 'function') timer.unref();
      promise.then(
        () => settle({ admitted: true }),
        (e) => settle({ admitted: false, err: String(e?.message ?? e).slice(0, 200) || 'send_user_message_failed' }),
      );
    });
  };

  const processEntry = async (line) => {
    let entry;
    try {
      entry = JSON.parse(line);
    } catch {
      log({ ev: 'bad-entry', err: 'json_parse', line: line.slice(0, 120) });
      return;
    }
    if (!entry || typeof entry !== 'object' || Array.isArray(entry) || typeof entry.text !== 'string') {
      log({ ev: 'bad-entry', err: 'shape', line: line.slice(0, 120) });
      return;
    }
    const id = entry.id !== null && entry.id !== undefined ? String(entry.id) : null;
    const requested = typeof entry.deliverAs === 'string' && DELIVER_AS_VALUES.has(entry.deliverAs)
      ? entry.deliverAs
      : settings.deliverAsBusy;
    const mode = busy ? requested : 'immediate';
    let err = null;
    try {
      if (typeof pi?.sendUserMessage !== 'function') throw new Error('sendUserMessage_unavailable');
      const result = busy
        ? pi.sendUserMessage(entry.text, { deliverAs: requested })
        : pi.sendUserMessage(entry.text);
      if (result && typeof result.then === 'function') {
        const admission = await admitWithinRace(result, id);
        if (!admission.admitted) err = admission.err;
      }
    } catch (e) {
      err = String(e?.message ?? e).slice(0, 200) || 'send_user_message_failed';
    }
    recordAck({ t: new Date().toISOString(), ev: 'sent', id, busy, mode, ok: err === null, err });
  };

  const timer = setInterval(() => {
    if (disposed || polling) return;
    polling = true;
    (async () => {
      try {
        const lines = takeSpool();
        for (const line of lines) await processEntry(line);
      } finally {
        polling = false;
      }
    })().catch((err) => {
      log({ ev: 'poll-error', err: String(err?.message ?? err) });
    });
  }, settings.pollMs);

  return function dispose() {
    if (disposed) return;
    disposed = true;
    clearInterval(timer);
    for (const off of subscriptions) {
      try {
        off();
      } catch {
        /* 忽略 */
      }
    }
    log({ ev: 'ext-unloaded' });
    try {
      unlinkSync(paths.statePath);
    } catch {
      /* 已不存在 */
    }
  };
}
