#!/usr/bin/env node
// 阶段 084 S9（I-159）：人工安全停止单个终端内的前台 agent，保留常驻 shell 可继续使用。
//
// 用法：node scripts/stop-agent.mjs <hc终端> [--project-root <dir>] [--grace-ms <ms>] [--json]
//
// 安全红线：
//  - 只读 hc get 取目标终端的 shell 主 pid 与前台 pid；绝不删除终端、绝不操作其它终端；
//  - 永不向 shell 主 pid 发停进程信号，也绝不把当前进程 pid 当作目标；
//  - 前台 agent 先 TERM，超过 grace 再 KILL；无前台 agent 时安全跳过杀进程；
//  - 只要终端 live 且 shell pid 有效，无论此前是否有前台进程，都调用 resetShellPty 清理
//    鼠标上报/括号粘贴/键盘协议等脏模式（幂等，失败不阻塞）。

import { realpathSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { hcGet } from './hc.mjs';
import { isPidAlive } from './engines.mjs';
import { assertNotInSubcli } from './identity.mjs';
import { resetShellPty } from './rotate.mjs';

export const DEFAULT_GRACE_MS = 3000;
export const DEFAULT_POLL_MS = 50;
const KILL_CONFIRM_MS = 500;

const defaultSleep = (ms) => {
  if (ms > 0) Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms);
};

const defaultKill = (pid, sig) => {
  try {
    process.kill(Number(pid), sig);
    return true;
  } catch {
    return false;
  }
};

function safePid(value) {
  const n = Number(value);
  return Number.isInteger(n) && n > 1 ? n : null;
}

/** 前台目标必须是有效 pid，且严格排除 shell 主进程与当前进程。 */
function isSafeAgentPid(pid, shellPid) {
  return Number.isInteger(pid) && pid > 1 && pid !== shellPid && pid !== process.pid;
}

function terminalIsLive(g) {
  return !g?.error && (g.state === undefined || g.state === null || g.state === 'live');
}

function waitUntilGone(pid, { isAlive, sleep, now, waitMs, pollMs }) {
  const deadline = now() + Math.max(0, waitMs);
  const maxPolls = Math.max(1, Math.ceil(Math.max(0, waitMs) / pollMs));
  let polls = 0;
  while (isAlive(pid) && now() < deadline && polls < maxPolls) {
    sleep(pollMs);
    polls += 1;
  }
  return polls;
}

/**
 * 停止指定终端内的前台 agent，并在终端 live 时复位 shell 的 PTY。
 * 返回结构化结果，便于 CLI 打印与单测注入假依赖全分支覆盖。
 * opts: { hcGet, kill, isAlive, resetShellPty, sleep, now, graceMs, pollMs, procRoot, resetDeps }
 */
export function stopAgentInTerminal(hcTerm, opts = {}) {
  const term = String(hcTerm ?? '').trim();
  if (!term) return { ok: false, code: 'missing_term', error: '缺少 hc 终端', term: '' };

  const get = typeof opts.hcGet === 'function' ? opts.hcGet : hcGet;
  const kill = typeof opts.kill === 'function' ? opts.kill : defaultKill;
  const isAlive = typeof opts.isAlive === 'function'
    ? opts.isAlive
    : (pid) => isPidAlive(pid, opts.procRoot ?? '/proc');
  const reset = typeof opts.resetShellPty === 'function' ? opts.resetShellPty : resetShellPty;
  const sleep = typeof opts.sleep === 'function' ? opts.sleep : defaultSleep;
  const now = typeof opts.now === 'function' ? opts.now : Date.now;
  const graceMs = Number.isFinite(Number(opts.graceMs))
    ? Math.max(0, Math.floor(Number(opts.graceMs)))
    : DEFAULT_GRACE_MS;
  const pollMs = Number.isFinite(Number(opts.pollMs)) && Number(opts.pollMs) > 0
    ? Math.max(1, Math.floor(Number(opts.pollMs)))
    : DEFAULT_POLL_MS;

  let g;
  try {
    g = get(term);
  } catch (e) {
    return { ok: false, code: 'hc_get_failed', error: String(e?.message ?? e), term };
  }
  if (!g || g.error) {
    return {
      ok: false,
      code: 'terminal_absent',
      error: String(g?.error ?? 'terminal_absent'),
      term,
      shellPid: null,
      fgPid: null,
      alreadyStopped: false,
      termSent: false,
      killSent: false,
      resetCalled: false,
    };
  }

  const shellPid = safePid(g.pid ?? g.shell_pid ?? g.shellPid);
  const reportedFg = safePid(g.fgPid ?? g.foreground_pid ?? g.foreground?.pid);
  const live = terminalIsLive(g);
  const shellIsSelf = shellPid === process.pid;
  const targetSafe = live && shellPid !== null && !shellIsSelf && reportedFg !== null && isSafeAgentPid(reportedFg, shellPid);
  const initialAlive = targetSafe && isAlive(reportedFg);

  let termSent = false;
  let killSent = false;
  let polls = 0;

  if (targetSafe && initialAlive) {
    kill(reportedFg, 'SIGTERM');
    termSent = true;
    polls += waitUntilGone(reportedFg, { isAlive, sleep, now, waitMs: graceMs, pollMs });
    if (isAlive(reportedFg)) {
      kill(reportedFg, 'SIGKILL');
      killSent = true;
      polls += waitUntilGone(reportedFg, { isAlive, sleep, now, waitMs: KILL_CONFIRM_MS, pollMs });
    }
  }

  const agentStillAlive = targetSafe && isAlive(reportedFg);
  let resetCalled = false;
  let resetError = null;
  const shellUsable = live && shellPid !== null && !shellIsSelf;
  if (shellUsable) {
    try {
      reset(shellPid, opts.resetDeps ?? null);
      resetCalled = true;
    } catch (e) {
      resetError = String(e?.message ?? e);
    }
  }

  let code = 'stopped';
  if (!live) code = 'terminal_not_live';
  else if (agentStillAlive) code = 'agent_still_alive';
  else if (resetError) code = 'reset_failed';
  else if (!targetSafe || !initialAlive) code = 'already_stopped';

  return {
    ok: live && !agentStillAlive && resetError === null,
    code,
    term,
    shellPid,
    fgPid: targetSafe ? reportedFg : null,
    foregroundPid: reportedFg,
    alreadyStopped: !targetSafe || !initialAlive,
    termSent,
    killSent,
    polls,
    agentAlive: agentStillAlive,
    resetCalled,
    resetError,
  };
}

function isDirectMain(moduleUrl = import.meta.url) {
  try {
    return Boolean(process.argv[1]) && realpathSync(process.argv[1]) === fileURLToPath(moduleUrl);
  } catch {
    return false;
  }
}

function usage() {
  console.error('用法：node scripts/stop-agent.mjs <hc终端> [--project-root <dir>] [--grace-ms <ms>] [--json]');
}

function runCli(argv) {
  let term = null;
  let projectRoot = null;
  let graceMs = DEFAULT_GRACE_MS;
  let json = false;
  const pos = [];

  for (let i = 0; i < argv.length; i += 1) {
    const a = argv[i];
    if (a === '--help' || a === '-h') {
      usage();
      return 0;
    }
    if (a === '--json') {
      json = true;
      continue;
    }
    if (a === '--project-root') {
      if (i + 1 >= argv.length || argv[i + 1].startsWith('--')) {
        console.error('--project-root 缺少路径');
        return 2;
      }
      projectRoot = argv[++i];
      continue;
    }
    if (a === '--grace-ms') {
      if (i + 1 >= argv.length || argv[i + 1].startsWith('--')) {
        console.error('--grace-ms 缺少值');
        return 2;
      }
      const n = Number(argv[++i]);
      if (!Number.isInteger(n) || n < 0 || n > 600_000) {
        console.error('--grace-ms 须为 0..600000 的整数');
        return 2;
      }
      graceMs = n;
      continue;
    }
    if (a.startsWith('-')) {
      console.error(`未知选项: ${a}`);
      return 2;
    }
    pos.push(a);
  }

  if (pos.length !== 1) {
    usage();
    return 2;
  }
  term = pos[0];

  const result = stopAgentInTerminal(term, { graceMs, projectRoot });
  if (json) {
    console.log(JSON.stringify(result));
  } else if (result.ok) {
    const target = result.fgPid ? `前台进程 ${result.fgPid}` : '前台进程（已无 agent）';
    console.log(`已停止 ${result.term} 的${target}；shell ${result.shellPid} 已复位并保留。`);
  } else {
    console.error(`停止 ${result.term} 失败：${result.error ?? result.code}${result.resetError ? `；复位失败：${result.resetError}` : ''}`);
  }

  if (result.ok) return 0;
  if (result.code === 'terminal_absent' || result.code === 'terminal_not_live' || result.code === 'hc_get_failed') return 3;
  if (result.code === 'agent_still_alive') return 4;
  return 5;
}

if (isDirectMain()) {
  assertNotInSubcli('stop-agent.mjs');
  process.exit(runCli(process.argv.slice(2)));
}
