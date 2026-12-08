#!/usr/bin/env node
// 一次性等信守望脚本（agy 后台 run_command / omp bash{notify:"^NEWMAIL", timeout:0} 通用）。
//
// 语义：等到 signal.log 出现一条新的 `NEWMAIL <id> <text>` 行 → 写回执 → 打印该行 → 立刻 exit 0。
// 一次性设计配合「读信即续挂」提示，天然消除常驻 `tail -F` 的重复挂载与作业堆积。
//
// 幂等防重：启动时若 <dir>/watch.pid 指向的进程仍存活，打印提示并直接 exit 0（绝不堆第二份作业）。
// 孤儿自毁：父进程退出/被替换后，本进程在下一次轮询立即自毁并清 watch.pid（state 记 orphan_exit），绝不吞信。
// 孤儿接管：启动遇存活旧守望但判定为孤儿占锁（父进程已死或被 systemd 收养）时 SIGTERM 旧进程并接管布防。
//
// 入参（CLI 优先，其次环境变量）：
//   --dir <dir>        / CODINGHUB_WATCH_DIR       席位私有目录（0700，必需）
//   --poll-ms <ms>     / CODINGHUB_WATCH_POLL_MS   轮询间隔（默认 100）
//   --ttl-ms <ms>      / CODINGHUB_WATCH_TTL_MS    最长等待（0 = 无超时，默认 0）
//
// 落盘：
//   watch.pid          本进程 pid（0600；正常退出 / 超时 / 被信号终止时清理）
//   watch.state.json   { pid, ppid, armedAt, heartbeatAt, cursor, state }（原子写，定期刷新 heartbeatAt）
//   watch.ack.jsonl    回执行（{ ts, id, pid, event: 'fired' | 'skipped' | 'timeout' }）
//
// stdout：仅在命中 NEWMAIL 行时输出该行（omp notify 匹配 ^NEWMAIL）；退出码恒为 0。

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
import { randomBytes } from 'node:crypto';
import { join } from 'node:path';

function cliValue(name) {
  const argv = process.argv.slice(2);
  const prefix = `${name}=`;
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === name) return argv[i + 1] ?? null;
    if (arg.startsWith(prefix)) return arg.slice(prefix.length);
  }
  return null;
}

function numberValue(raw, fallback) {
  const parsed = Number.parseInt(String(raw ?? ''), 10);
  return Number.isFinite(parsed) && parsed >= 0 ? parsed : fallback;
}

const DIR = String(cliValue('--dir') ?? process.env.CODINGHUB_WATCH_DIR ?? '').trim();
const POLL_MS = Math.max(20, numberValue(cliValue('--poll-ms') ?? process.env.CODINGHUB_WATCH_POLL_MS, 100));
const TTL_MS = numberValue(cliValue('--ttl-ms') ?? process.env.CODINGHUB_WATCH_TTL_MS, 0);

if (DIR.length === 0) {
  process.stderr.write('WATCH-ERROR missing CODINGHUB_WATCH_DIR (or --dir <dir>)\n');
  process.exit(2);
}

const PID_PATH = join(DIR, 'watch.pid');
const STATE_PATH = join(DIR, 'watch.state.json');
const SIGNAL_PATH = join(DIR, 'signal.log');
const ACK_PATH = join(DIR, 'watch.ack.jsonl');
const HEARTBEAT_MS = Math.min(5000, Math.max(250, POLL_MS * 5));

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

function appendPrivate(file, line) {
  appendFileSync(file, line, { mode: 0o600 });
  try {
    chmodSync(file, 0o600);
  } catch {
    /* 非 POSIX 环境忽略 */
  }
}

function readState() {
  try {
    const value = JSON.parse(readFileSync(STATE_PATH, 'utf8'));
    return value && typeof value === 'object' && !Array.isArray(value) ? value : null;
  } catch {
    return null;
  }
}

function isPidAlive(pid) {
  if (!Number.isInteger(pid) || pid <= 0) return false;
  try {
    process.kill(pid, 0);
    return true;
  } catch (err) {
    return err?.code === 'EPERM';
  }
}

/** 读 /proc/<pid>/stat 的实时父 PID；comm 可能含空格/括号，用最后一个 ')' 截断。 */
function readLivePpid(pid) {
  try {
    const stat = readFileSync(`/proc/${pid}/stat`, 'utf8');
    const end = stat.lastIndexOf(')');
    if (end < 0) return null;
    const fields = stat.slice(end + 1).trim().split(/\s+/);
    const ppid = Number.parseInt(fields[1] ?? '', 10);
    return Number.isInteger(ppid) && ppid >= 0 ? ppid : null;
  } catch {
    return null;
  }
}

function readProcessComm(pid) {
  try {
    const comm = readFileSync(`/proc/${pid}/comm`, 'utf8').trim();
    return comm.length > 0 ? comm : null;
  } catch {
    return null;
  }
}

function readPidFile() {
  try {
    const pid = Number.parseInt(readFileSync(PID_PATH, 'utf8').trim(), 10);
    return Number.isInteger(pid) && pid > 0 ? pid : null;
  } catch {
    return null;
  }
}

function appendAck(record) {
  try {
    appendPrivate(ACK_PATH, `${JSON.stringify(record)}\n`);
  } catch {
    /* 回执失败不阻断唤醒 */
  }
}

function removeOwnPidFile() {
  const owner = readPidFile();
  if (owner !== null && owner !== process.pid) return;
  try {
    unlinkSync(PID_PATH);
  } catch {
    /* 已不存在 */
  }
}

ensurePrivateDir(DIR);

// 记录启动时的父进程：父进程退出/被替换（孤儿）后由 poll() 自毁，绝不吞信。
const initialPpid = process.ppid;
const prevState = readState();

// 幂等防重：已有存活守望 → 先判孤儿占锁（接管），否则提示并直接退出 0，不堆第二份作业。
const existingPid = readPidFile();
if (existingPid !== null && existingPid !== process.pid && isPidAlive(existingPid)) {
  const livePpid = readLivePpid(existingPid);
  const liveComm = livePpid !== null ? readProcessComm(livePpid) : null;
  const stateSaysOrphan = prevState?.pid === existingPid
    && Number.isInteger(prevState.ppid)
    && prevState.ppid > 1
    && (!isPidAlive(prevState.ppid) || (livePpid !== null && livePpid !== prevState.ppid));
  const orphan = livePpid === 1
    || (liveComm !== null && liveComm.replace(/\s+/g, '') === 'systemd')
    || stateSaysOrphan;
  if (orphan) {
    try {
      process.kill(existingPid, 'SIGTERM');
    } catch {
      /* 旧守望可能已自行退出：忽略 */
    }
    try {
      unlinkSync(PID_PATH);
    } catch {
      /* 旧 pid 清理失败不阻断接管 */
    }
    process.stderr.write(`WATCH-TAKEOVER-ORPHAN oldPid=${existingPid}\n`);
  } else {
    process.stderr.write(`WATCH-ALREADY-ARMED pid=${existingPid}\n`);
    process.exit(0);
  }
}
if (existingPid !== null) {
  try {
    unlinkSync(PID_PATH);
  } catch {
    /* 陈旧 pid 清理失败不阻断 */
  }
}

let cursor = Number.isInteger(prevState?.cursor) && prevState.cursor >= 0 ? prevState.cursor : 0;
const armedAt = new Date().toISOString();
const state = { pid: process.pid, ppid: initialPpid, armedAt, heartbeatAt: armedAt, cursor, state: 'armed' };
writePrivateAtomic(STATE_PATH, JSON.stringify(state));
writePrivateAtomic(PID_PATH, String(process.pid));

const heartbeatTimer = setInterval(() => {
  state.heartbeatAt = new Date().toISOString();
  try {
    writePrivateAtomic(STATE_PATH, JSON.stringify(state));
  } catch {
    /* 心跳写失败不阻断等待 */
  }
}, HEARTBEAT_MS);

let settled = false;
let pollTimer = null;
const startedAt = Date.now();

function finish({ output, event, id, exitState }) {
  if (settled) return;
  settled = true;
  clearInterval(heartbeatTimer);
  clearInterval(pollTimer);
  if (event) appendAck({ ts: new Date().toISOString(), id: id ?? null, pid: process.pid, event });
  if (exitState) {
    state.state = exitState;
    try {
      writePrivateAtomic(STATE_PATH, JSON.stringify(state));
    } catch {
      /* 忽略 */
    }
  }
  removeOwnPidFile();
  if (typeof output === 'string') {
    process.stdout.write(`${output}\n`, () => process.exit(0));
    // stdout 是管道时回调可靠；兜底 50ms 后强制退出，避免被挂起的 flush 卡住。
    setTimeout(() => process.exit(0), 50).unref();
    return;
  }
  process.exit(0);
}

/** 读取完整行（丢弃末尾未写完的半行，下一轮再读）。 */
function readCompleteLines() {
  let text;
  try {
    text = readFileSync(SIGNAL_PATH, 'utf8');
  } catch {
    return [];
  }
  if (text.length === 0) return [];
  const parts = text.split('\n');
  parts.pop();
  return parts;
}

function poll() {
  if (settled) return;
  // 父进程已退出或已被替换 ⇒ 本守望是孤儿：立刻自毁并清 pid，早于读 signal.log，绝不吞信。
  if (initialPpid > 1 && (process.ppid !== initialPpid || !isPidAlive(initialPpid))) {
    finish({ event: null, exitState: 'orphan_exit' });
    return;
  }
  if (TTL_MS > 0 && Date.now() - startedAt >= TTL_MS) {
    finish({ event: 'timeout', id: null, exitState: 'timeout' });
    return;
  }
  const lines = readCompleteLines();
  while (cursor < lines.length) {
    const line = lines[cursor];
    cursor += 1;
    state.cursor = cursor;
    try {
      writePrivateAtomic(STATE_PATH, JSON.stringify(state));
    } catch {
      /* cursor 落盘失败只影响重启去重，不阻断 */
    }
    if (!line.startsWith('NEWMAIL')) {
      appendAck({ ts: new Date().toISOString(), id: null, pid: process.pid, event: 'skipped' });
      continue;
    }
    const matched = /^NEWMAIL\s+(\S+)(?:\s+([\s\S]*))?$/.exec(line);
    const id = matched?.[1] ?? null;
    finish({ output: line, event: 'fired', id, exitState: 'fired' });
    return;
  }
}

const pollTimerRef = setInterval(poll, POLL_MS);
pollTimer = pollTimerRef;

process.on('SIGTERM', () => {
  finish({ event: null, exitState: 'terminated' });
});
process.on('SIGINT', () => {
  finish({ event: null, exitState: 'terminated' });
});
process.on('exit', () => {
  clearInterval(heartbeatTimer);
  removeOwnPidFile();
});
