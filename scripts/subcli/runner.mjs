// Stage 083 S5 (D7): 无头子 CLI 运行器 (_pane) 与死任务收割 (reapSubcliJobs)

import { spawn } from 'node:child_process';
import {
  appendFileSync,
  closeSync,
  createWriteStream,
  existsSync,
  mkdirSync,
  openSync,
  readFileSync,
} from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { buildSubcliArgv, buildSubcliEnv, getSubcliSpec, isPidAlive } from '../engines.mjs';
import { enqueueMail, kickMail } from '../mail.mjs';
import { parseRoster } from '../roster.mjs';
import { classifyError, detectNeedsContext, parseEvents } from './adapters.mjs';
import { DEFAULT_SUBCLI_SCRIPT_PATH, writeJobOutputs } from './card.mjs';
import { getBackend } from './backends/index.mjs';
import {
  isNativeCopyJob,
  jobPaths,
  listAllJobMetas,
  readJobMeta,
  readWaitLock,
  updateJobMetaLocked,
  withJobLock,
  writeJobMeta,
} from './jobs.mjs';
import { resolveSubcliPolicy } from './policy.mjs';
import { buildInitialPrompt, findOutOfScopeFiles, parseTaskMarkdown } from './taskfile.mjs';
import { cargoTargetDirFor, changedFiles, commitWorktree, diffStat } from './worktree.mjs';

const HERE = dirname(fileURLToPath(import.meta.url));
const SLEEP_CELL = new Int32Array(new SharedArrayBuffer(4));

function sleepAsync(ms) {
  return new Promise((r) => setTimeout(r, Math.max(0, Number(ms) || 0)));
}

function resolveBinOverride(cli, defaultBin) {
  const key = `CODINGHUB_SUBCLI_BIN_${String(cli || '').toUpperCase().replace(/[^A-Z0-9]/g, '_')}`;
  const override = String(process.env[key] ?? '').trim();
  return override || defaultBin;
}

function resolveTimeoutMs(taskTimeoutMinutes) {
  const envVal = Number(process.env.CODINGHUB_SUBCLI_TIMEOUT_MS);
  if (Number.isFinite(envVal) && envVal > 0) return envVal;
  return Math.max(1, Number(taskTimeoutMinutes) || 60) * 60_000;
}

function resolveStallMs(stallMinutes) {
  const envVal = Number(process.env.CODINGHUB_SUBCLI_STALL_MS);
  if (Number.isFinite(envVal) && envVal > 0) return envVal;
  return Math.max(1, Number(stallMinutes) || 10) * 60_000;
}

function resolveRetryWaitMs(attempt) {
  const raw = process.env.CODINGHUB_SUBCLI_RETRY_WAIT_MS;
  if (raw !== undefined && String(raw).trim() !== '') {
    const n = Number(raw);
    if (Number.isFinite(n) && n >= 0) return n;
  }
  return 30_000 * attempt;
}

/**
 * 429 自动重派等待时长（活参数）：环境变量（毫秒，允许 >= 0）优先，
 * 否则取 roster `## subcli` 的 rate_limit_wait_seconds（缺省 180 秒）。
 */
export function resolveRateLimitWaitMs(rateLimitWaitSeconds) {
  const raw = process.env.CODINGHUB_SUBCLI_RATE_LIMIT_WAIT_MS;
  if (raw !== undefined && String(raw).trim() !== '') {
    const n = Number(raw);
    if (Number.isFinite(n) && n >= 0) return n;
  }
  const seconds = Number(rateLimitWaitSeconds);
  const effectiveSeconds = Number.isFinite(seconds) && seconds >= 0 ? seconds : 180;
  return effectiveSeconds * 1000;
}

function resolveVerifyTimeoutMs() {
  const envVal = Number(process.env.CODINGHUB_SUBCLI_VERIFY_TIMEOUT_MS);
  if (Number.isFinite(envVal) && envVal > 0) return envVal;
  return 30 * 60_000;
}

function resolveKillGraceMs() {
  const envVal = Number(process.env.CODINGHUB_SUBCLI_KILL_GRACE_MS);
  if (Number.isFinite(envVal) && envVal > 0) return envVal;
  return 5000;
}

export function killProcessGroup(pid, graceMs = resolveKillGraceMs()) {
  const num = Number(pid);
  if (!Number.isInteger(num) || num <= 1) return Promise.resolve();

  const sendSig = (sig) => {
    try {
      process.kill(-num, sig);
      return true;
    } catch {
      try {
        process.kill(num, sig);
        return true;
      } catch {
        return false;
      }
    }
  };

  sendSig('SIGTERM');
  if (!isPidAlive(num)) return Promise.resolve();

  return new Promise((resolvePromise) => {
    const start = Date.now();
    const checkTimer = setInterval(() => {
      if (!isPidAlive(num)) {
        clearInterval(checkTimer);
        resolvePromise();
        return;
      }
      if (Date.now() - start >= graceMs) {
        clearInterval(checkTimer);
        sendSig('SIGKILL');
        resolvePromise();
      }
    }, Math.min(50, Math.max(10, Math.floor(graceMs / 5))));
  });
}

function appendPaneLog(paneLogPath, text) {
  const line = `[${new Date().toISOString()}] ${text}\n`;
  try {
    process.stdout.write(line);
  } catch {
    // ignore broken stdout
  }
  try {
    appendFileSync(paneLogPath, line, 'utf8');
  } catch {
    // ignore log write failure
  }
}

function summarizeEventLine(cli, rawLine) {
  const trimmed = String(rawLine ?? '').trim();
  if (!trimmed.startsWith('{')) return null;
  let ev;
  try {
    ev = JSON.parse(trimmed);
  } catch {
    return null;
  }
  if (!ev || typeof ev !== 'object') return null;

  const adapter = getSubcliSpec(cli)?.adapter || cli;
  if (adapter === 'opencode') {
    if (ev.type === 'tool_use' && ev.part?.tool) {
      return `tool: ${ev.part.tool} (${ev.part.state?.status || 'ok'})`;
    }
    if (ev.type === 'text' && typeof ev.part?.text === 'string' && ev.part.text.trim()) {
      return `text: ${ev.part.text.replace(/\s+/g, ' ').trim().slice(0, 200)}`;
    }
    if (ev.type === 'step_finish') {
      return `step_finish: ${ev.part?.reason || ''}`;
    }
    if (ev.type === 'error') {
      const msg = typeof ev.error === 'string' ? ev.error : (ev.error?.message || ev.message || 'error');
      return `error: ${String(msg).slice(0, 200)}`;
    }
    return null;
  }

  if (ev.type === 'session' && ev.id) {
    return `session: ${ev.id}`;
  }
  if (ev.type === 'tool_execution_start') {
    return `tool start: ${ev.toolName || 'unknown'}`;
  }
  if (ev.type === 'tool_execution_end') {
    return `tool end: ${ev.toolName || 'unknown'}${ev.isError ? ' (error)' : ''}`;
  }
  if (ev.type === 'message_end' && ev.message?.role === 'assistant') {
    const contents = Array.isArray(ev.message.content) ? ev.message.content : [];
    const text = contents
      .filter((c) => c?.type === 'text' && typeof c.text === 'string')
      .map((c) => c.text)
      .join('')
      .replace(/\s+/g, ' ')
      .trim()
      .slice(0, 200);
    const sr = ev.message.stopReason ? ` [${ev.message.stopReason}]` : '';
    if (text) return `assistant${sr}: ${text}`;
    if (ev.message.errorMessage) return `assistant error${sr}: ${String(ev.message.errorMessage).slice(0, 200)}`;
  }
  if (ev.type === 'auto_retry_start') return `auto_retry_start`;
  if (ev.type === 'auto_retry_end') return `auto_retry_end: success=${ev.success}`;
  if (ev.type === 'agent_settled') return `agent_settled`;
  return null;
}

function buildRetryPrompt(reason, verifyFailureTail = '') {
  if (reason === 'timeout') {
    return '上一次执行因超时中断（timeout），请从当前进度继续完成剩余任务。';
  }
  if (reason === 'stall') {
    return '上一次执行长时间无输出停滞（stall），请调整方法并继续完成任务。';
  }
  if (reason === 'crash') {
    return '上一次执行意外中断（crash），请检查当前状态并继续完成任务。';
  }
  if (reason === 'api_error') {
    return '上一次因临时接口错误中断（api_error），请继续完成任务。';
  }
  if (reason === 'truncated') {
    return '上一次输出因长度限制被截断（length），请接着上次内容继续完成剩余工作。';
  }
  if (reason === 'verify_failed') {
    return `上一次验收命令未通过（verify_failed），失败命令与输出末 60 行如下，请修复后重试：\n${verifyFailureTail}`;
  }
  return '请继续完成当前任务。';
}

function mergeUsage(acc, delta) {
  if (!delta || typeof delta !== 'object') return acc;
  return {
    input: (acc.input || 0) + (Number(delta.input) || 0),
    output: (acc.output || 0) + (Number(delta.output) || 0),
    cacheRead: (acc.cacheRead || 0) + (Number(delta.cacheRead) || 0),
    cacheWrite: (acc.cacheWrite || 0) + (Number(delta.cacheWrite) || 0),
    reasoning: (acc.reasoning || 0) + (Number(delta.reasoning) || 0),
    totalTokens: (acc.totalTokens || 0) + (Number(delta.totalTokens) || 0),
    cost: (acc.cost || 0) + (Number(delta.cost) || 0),
  };
}

function runSingleVerifyCommand(cmd, { cwd, env, timeoutMs, killGraceMs }) {
  return new Promise((resolvePromise) => {
    const start = Date.now();
    let stdout = '';
    let stderr = '';
    let timedOut = false;
    let settled = false;

    const child = spawn('sh', ['-c', cmd], {
      cwd,
      env,
      stdio: ['ignore', 'pipe', 'pipe'],
      detached: true,
    });

    const timer = setTimeout(() => {
      timedOut = true;
      killProcessGroup(child.pid, killGraceMs);
    }, timeoutMs);
    timer.unref?.();

    child.stdout?.on('data', (d) => { stdout += d.toString('utf8'); });
    child.stderr?.on('data', (d) => { stderr += d.toString('utf8'); });

    const done = (code) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      resolvePromise({
        cmd,
        exitCode: timedOut ? 124 : (typeof code === 'number' ? code : 1),
        timedOut,
        durationMs: Date.now() - start,
        stdout,
        stderr,
      });
    };

    child.on('error', (err) => {
      stderr += `\n[spawn error] ${err?.message || String(err)}`;
      done(1);
    });
    child.on('close', (code) => done(code));
  });
}

async function runVerifySuite(verifyCmds, { attempt, cwd, env, verifyLogPath, timeoutMs, killGraceMs }) {
  const results = [];
  const failedChunks = [];
  let allPassed = true;

  appendFileSync(verifyLogPath, `=== attempt ${attempt} verify (${new Date().toISOString()}) ===\n`, 'utf8');

  for (const cmd of verifyCmds) {
    const res = await runSingleVerifyCommand(cmd, { cwd, env, timeoutMs, killGraceMs });
    results.push({
      cmd: res.cmd,
      exitCode: res.exitCode,
      timedOut: res.timedOut,
      durationMs: res.durationMs,
    });

    const combined = [res.stdout, res.stderr].filter(Boolean).join('\n');
    const block = [
      `$ ${cmd}`,
      `exit=${res.exitCode}${res.timedOut ? ' (timeout)' : ''} (${res.durationMs}ms)`,
      combined.trimEnd(),
      '---',
    ].join('\n');
    appendFileSync(verifyLogPath, `${block}\n`, 'utf8');

    if (res.exitCode !== 0) {
      allPassed = false;
      const lines = combined.split(/\r?\n/);
      const tail60 = lines.slice(-60).join('\n');
      failedChunks.push(`命令: ${cmd} (exit ${res.exitCode})\n${tail60}`);
    }
  }

  return {
    allPassed,
    results,
    failureTail: failedChunks.join('\n\n'),
  };
}

function spawnAttempt({
  bin,
  argv,
  cwd,
  env,
  eventsPath,
  stderrPath,
  paneLogPath,
  cli,
  timeoutMs,
  stallMs,
  killGraceMs,
  onChildSpawned,
  onChildClosed,
}) {
  return new Promise((resolvePromise) => {
    const devNullFd = openSync('/dev/null', 'r');
    const eventsStream = createWriteStream(eventsPath, { flags: 'w', encoding: 'utf8' });
    const stderrStream = createWriteStream(stderrPath, { flags: 'w', encoding: 'utf8' });

    let child;
    try {
      child = spawn(bin, argv, {
        cwd,
        env,
        stdio: [devNullFd, 'pipe', 'pipe'],
        detached: true,
      });
    } catch (err) {
      try { closeSync(devNullFd); } catch { /* ignore */ }
      stderrStream.write(`[spawn sync error] ${err?.message || String(err)}\n`);
      eventsStream.end();
      stderrStream.end();
      resolvePromise({ timedOut: false, stalled: false, spawnError: err?.message || String(err) });
      return;
    }

    try { closeSync(devNullFd); } catch { /* ignore */ }
    if (child.pid && onChildSpawned) onChildSpawned(child.pid);

    let timedOut = false;
    let stalled = false;
    let spawnError = null;
    let lineBuf = '';
    let settled = false;
    let stallTimer = null;
    let timeoutTimer = null;

    const armStallTimer = () => {
      if (stallTimer) clearTimeout(stallTimer);
      stallTimer = setTimeout(() => {
        if (settled) return;
        stalled = true;
        appendPaneLog(paneLogPath, `stall detected after ${stallMs}ms; killing pgid ${child.pid}`);
        killProcessGroup(child.pid, killGraceMs);
      }, stallMs);
      stallTimer.unref?.();
    };

    timeoutTimer = setTimeout(() => {
      if (settled) return;
      timedOut = true;
      appendPaneLog(paneLogPath, `wall-clock timeout after ${timeoutMs}ms; killing pgid ${child.pid}`);
      killProcessGroup(child.pid, killGraceMs);
    }, timeoutMs);
    timeoutTimer.unref?.();

    armStallTimer();

    child.stdout?.on('data', (chunk) => {
      const text = chunk.toString('utf8');
      eventsStream.write(text);
      lineBuf += text;
      let idx;
      while ((idx = lineBuf.indexOf('\n')) >= 0) {
        const line = lineBuf.slice(0, idx);
        lineBuf = lineBuf.slice(idx + 1);
        if (line.trim()) {
          armStallTimer();
          const summary = summarizeEventLine(cli, line);
          if (summary) appendPaneLog(paneLogPath, summary);
        }
      }
    });

    child.stderr?.on('data', (chunk) => {
      stderrStream.write(chunk);
    });

    const finish = () => {
      if (settled) return;
      settled = true;
      if (stallTimer) clearTimeout(stallTimer);
      if (timeoutTimer) clearTimeout(timeoutTimer);
      if (onChildClosed) onChildClosed();

      if (lineBuf.trim()) {
        const summary = summarizeEventLine(cli, lineBuf);
        if (summary) appendPaneLog(paneLogPath, summary);
      }

      let pendingCloses = 2;
      const onStreamFinish = () => {
        pendingCloses -= 1;
        if (pendingCloses <= 0) {
          resolvePromise({ timedOut, stalled, spawnError });
        }
      };
      eventsStream.once('finish', onStreamFinish);
      stderrStream.once('finish', onStreamFinish);
      eventsStream.end();
      stderrStream.end();
    };

    child.on('error', (err) => {
      spawnError = err?.message || String(err);
      stderrStream.write(`[spawn error] ${spawnError}\n`);
      finish();
    });

    child.on('close', () => {
      finish();
    });
  });
}

function finalizeWriteWorktree(meta) {
  if (meta.role !== 'write' || !meta.worktree || !existsSync(meta.worktree)) {
    return {
      diffStat: meta.diffStat || '',
      changedFiles: Array.isArray(meta.changedFiles) ? meta.changedFiles : [],
      outOfScopeFiles: Array.isArray(meta.outOfScopeFiles) ? meta.outOfScopeFiles : [],
      commitOk: true,
      commitError: null,
    };
  }
  const commitRes = commitWorktree({
    worktreeDir: meta.worktree,
    jobId: meta.job,
    subcliName: meta.subcli,
    title: meta.title || meta.job,
    seededPaths: Array.isArray(meta.seededPaths) ? meta.seededPaths : [],
  });
  const commitOk = Boolean(commitRes?.ok);
  const commitError = commitOk
    ? null
    : (commitRes?.detail || commitRes?.reason || 'commitWorktree 失败');
  const ds = diffStat({ worktreeDir: meta.worktree, baseSha: meta.baseSha });
  const cf = changedFiles({ worktreeDir: meta.worktree, baseSha: meta.baseSha });
  const filesList = cf.ok ? cf.files : [];
  const oos = findOutOfScopeFiles(filesList, meta.files || []);
  return {
    diffStat: ds.ok ? ds.stat : '',
    changedFiles: filesList,
    outOfScopeFiles: oos,
    commitOk,
    commitError,
  };
}

function deliverOrHandoffLocked(projectRoot, jobDir, metaPatch, cardText) {
  return withJobLock(jobDir, () => {
    const cur = readJobMeta(jobDir);
    if (!cur) throw new Error(`任务元信息丢失: ${jobDir}`);

    if (cur.status === 'cancelled') {
      const next = {
        ...cur,
        runnerPid: null,
        childPid: null,
        endedAt: cur.endedAt || new Date().toISOString(),
        notify: 'none',
        mailId: null,
      };
      writeJobMeta(jobDir, next);
      return next;
    }

    const wl = readWaitLock(jobDir);
    let notify = 'none';
    let mailId = null;
    if (wl && isPidAlive(wl.pid)) {
      notify = 'waiter';
    } else {
      const res = enqueueMail(projectRoot, {
        from: cur.subcli,
        to: cur.parentName,
        type: 'subcli_done',
        system: false,
        signed: cardText,
      });
      kickMail(projectRoot, cur.parentName);
      notify = 'mail';
      mailId = res.id;
    }

    const next = {
      ...cur,
      ...metaPatch,
      runnerPid: null,
      childPid: null,
      notify,
      mailId,
    };
    writeJobMeta(jobDir, next);
    return next;
  });
}

export async function runJobPane(projectRoot, jobId, {
  subcliScriptPath = DEFAULT_SUBCLI_SCRIPT_PATH,
} = {}) {
  const rootAbs = resolve(projectRoot);
  const paths = jobPaths(rootAbs, jobId);
  let meta = readJobMeta(paths.dir);
  if (!meta) {
    throw new Error(`任务 ${jobId} 不存在: ${paths.meta}`);
  }

  let activeChildPid = null;
  let signalCancelled = false;
  let cancelRetrySleep = null;
  const killGraceMs = resolveKillGraceMs();

  const onSignal = (sig) => {
    signalCancelled = true;
    appendPaneLog(paths.paneLog, `received ${sig}; terminating child pgid=${activeChildPid || 'none'}`);
    if (cancelRetrySleep) {
      try { cancelRetrySleep(); } catch { /* ignore */ }
    }
    if (activeChildPid) {
      try { process.kill(-activeChildPid, 'SIGTERM'); } catch { /* ignore */ }
      setTimeout(() => {
        try { process.kill(-activeChildPid, 'SIGKILL'); } catch { /* ignore */ }
      }, Math.min(500, killGraceMs)).unref?.();
    }
  };
  process.on('SIGTERM', () => onSignal('SIGTERM'));
  process.on('SIGINT', () => onSignal('SIGINT'));

  const waitCancellable = (ms) => new Promise((res) => {
    const t = setTimeout(() => {
      cancelRetrySleep = null;
      res();
    }, Math.max(0, Number(ms) || 0));
    cancelRetrySleep = () => {
      clearTimeout(t);
      cancelRetrySleep = null;
      res();
    };
  });

  let finalText = '';
  let verifyLogText = '';

  try {
    let roster = null;
    try {
      roster = parseRoster(rootAbs);
    } catch {
      roster = null;
    }

    const rawTask = readFileSync(paths.task, 'utf8');
    const parsedTask = parseTaskMarkdown(rawTask, {
      projectRoot: rootAbs,
      roleOverride: meta.role,
      defaultTimeoutMinutes: roster?.subcliConfig?.timeoutMinutes ?? 60,
    });

    // codinghub subcli 单源能力策略（runJobPane 二次校验：越权配置绝无法绕过 spawn 直接从 _pane 拉起）。
    let parentPosition = String(meta.parentPosition || '').trim();
    if (!parentPosition && meta.parentName && Array.isArray(roster?.members)) {
      const parentMemberForPolicy = roster.members.find((m) => (m.name || m.role) === meta.parentName);
      parentPosition = String(parentMemberForPolicy?.position || '').trim();
    }
    if (!parentPosition) parentPosition = 'default';
    let taskNetworkForPolicy;
    if (typeof meta.network === 'boolean') {
      taskNetworkForPolicy = meta.network;
    } else if (meta.network === null) {
      taskNetworkForPolicy = null;
    } else {
      taskNetworkForPolicy = parsedTask.network ?? null;
    }
    const scForPolicy = getSubcliSpec(meta.cli);
    const adapterForPolicy = scForPolicy?.adapter || meta.cli;
    let resolvedPolicy;
    try {
      resolvedPolicy = resolveSubcliPolicy({
        parentPosition,
        role: meta.role,
        adapter: adapterForPolicy,
        taskNetwork: taskNetworkForPolicy,
        projectRoot: rootAbs,
        worktreeDir: meta.worktree || '',
      });
    } catch (err) {
      resolvedPolicy = {
        ok: false,
        code: 'INVALID_POLICY',
        error: err?.message || String(err),
      };
    }

    const maxAttempts = Number(meta.maxAttempts) || Number(roster?.subcliConfig?.maxAttempts) || 3;
    const stallMinutes = Number(meta.stallMinutes) || Number(roster?.subcliConfig?.stallMinutes) || 10;
    const timeoutMs = resolveTimeoutMs(meta.timeoutMinutes || parsedTask.timeoutMinutes);
    const stallMs = resolveStallMs(stallMinutes);
    const rateLimitWaitMs = resolveRateLimitWaitMs(roster?.subcliConfig?.rateLimitWaitSeconds);
    const verifyTimeoutMs = resolveVerifyTimeoutMs();
    const execCwd = meta.role === 'write'
      ? meta.worktree
      : resolve(rootAbs, meta.cwd || parsedTask.cwd || 'repo');

    // 抢锁标 running
    let preCancelled = false;
    meta = withJobLock(paths.dir, () => {
      const cur = readJobMeta(paths.dir);
      if (cur.status === 'cancelled') {
        preCancelled = true;
        return cur;
      }
      const next = {
        ...cur,
        status: 'running',
        reason: null,
        runnerPid: process.pid,
        childPid: null,
        startedAt: cur.startedAt || new Date().toISOString(),
        endedAt: null,
        maxAttempts,
        stallMinutes,
        verify: parsedTask.verify,
        files: parsedTask.files,
      };
      writeJobMeta(paths.dir, next);
      return next;
    });

    if (preCancelled) {
      return meta;
    }

    if (meta.role === 'write') {
      mkdirSync(cargoTargetDirFor(rootAbs), { recursive: true });
    }

    const rolePromptFile = join(HERE, 'roles', `${meta.role}.md`);
    let sessionId = meta.sessionId || null;
    let usage = meta.usage || {
      input: 0, output: 0, cacheRead: 0, cacheWrite: 0, reasoning: 0, totalTokens: 0, cost: 0,
    };
    let errorMessage = meta.errorMessage || null;
    let verifyResults = Array.isArray(meta.verifyResults) ? meta.verifyResults : [];
    let attempts = Number(meta.attempts) || 0;
    let lastReason = null;
    let verifyFailureTail = '';
    let finalStatus = 'failed';
    let finalReason = 'unknown';
    let rateLimitRetries = 0;
    let rateLimitExtraRun = 0;
    let rateLimitRedispatchPending = false;

    const initialPromptText = buildInitialPrompt({
      body: parsedTask.body,
      jobId: meta.job,
      role: meta.role,
      cwd: execCwd,
      verify: parsedTask.verify,
      files: parsedTask.files,
    });

    const pendingResumeMsg = typeof meta.resumeMessage === 'string' && meta.resumeMessage.trim()
      ? meta.resumeMessage.trim()
      : null;

    const worktreeExtraEnv = (meta.role === 'write' && Number.isInteger(meta.worktreePort) && meta.worktreePort > 0)
      ? { CODINGHUB_WORKTREE_PORT: String(meta.worktreePort) }
      : undefined;

    for (let attempt = 1; attempt <= maxAttempts + rateLimitExtraRun; attempt += 1) {
      const checkCancel = readJobMeta(paths.dir);
      if (signalCancelled || checkCancel?.status === 'cancelled') {
        finalStatus = 'cancelled';
        finalReason = 'cancelled';
        break;
      }

      attempts = attempt;
      updateJobMetaLocked(paths.dir, { attempts });

      let mode = 'run';
      let prompt = initialPromptText;

      if (rateLimitRedispatchPending) {
        // 429 自动重派：保留完整初始提示词上下文，不因 attempt === maxAttempts 放弃。
        rateLimitRedispatchPending = false;
        mode = 'run';
        prompt = pendingResumeMsg
          ? `${initialPromptText}\n\n[追问/补充信息]\n${pendingResumeMsg}`
          : initialPromptText;
      } else if (attempt === 1) {
        if (pendingResumeMsg) {
          if (sessionId) {
            mode = 'resume';
            prompt = pendingResumeMsg;
          } else {
            mode = 'run';
            prompt = `${initialPromptText}\n\n[追问/补充信息]\n${pendingResumeMsg}`;
          }
        }
      } else {
        const retryMsg = buildRetryPrompt(lastReason, verifyFailureTail);
        if (sessionId) {
          mode = 'resume';
          prompt = retryMsg;
        } else {
          mode = 'run';
          prompt = `${initialPromptText}\n\n[续接原因]\n${retryMsg}`;
        }
      }

      if (!resolvedPolicy.ok) {
        // 策略拒绝：不启动子进程，按 config_error 收尾（复用下方统一终态落盘链）。
        finalStatus = 'failed';
        finalReason = 'config_error';
        errorMessage = resolvedPolicy.error || 'codinghub subcli 策略拒绝派发';
        appendPaneLog(paths.paneLog, `attempt ${attempt} classified: config_error (policy ${resolvedPolicy.code || 'rejected'}: ${errorMessage})`);
        break;
      }

      const built = buildSubcliArgv(meta.cli, {
        role: meta.role,
        mode,
        sessionId: mode === 'resume' ? sessionId : '',
        model: meta.model,
        effort: meta.effort || '',
        sessionDir: paths.sessionDir,
        rolePromptFile,
        prompt,
        jobId: meta.job,
        projectRoot: rootAbs,
        cargoTargetDir: meta.role === 'write' ? cargoTargetDirFor(rootAbs) : undefined,
        baseEnv: process.env,
        policy: resolvedPolicy,
        extraEnv: worktreeExtraEnv,
      });

      const bin = resolveBinOverride(meta.cli, built.bin);
      appendPaneLog(
        paths.paneLog,
        `attempt ${attempt}/${maxAttempts} start (mode=${mode}, bin=${bin}, cwd=${execCwd})`,
      );

      const eventsPath = paths.eventsFile(attempt);
      const stderrPath = paths.stderrFile(attempt);

      const execRes = await spawnAttempt({
        bin,
        argv: built.argv,
        cwd: execCwd,
        env: built.env,
        eventsPath,
        stderrPath,
        paneLogPath: paths.paneLog,
        cli: meta.cli,
        timeoutMs,
        stallMs,
        killGraceMs,
        onChildSpawned: (pid) => {
          activeChildPid = pid;
          try {
            updateJobMetaLocked(paths.dir, { childPid: pid });
          } catch {
            // ignore
          }
        },
        onChildClosed: () => {
          activeChildPid = null;
          try {
            updateJobMetaLocked(paths.dir, { childPid: null });
          } catch {
            // ignore
          }
        },
      });

      const postCancel = readJobMeta(paths.dir);
      if (signalCancelled || postCancel?.status === 'cancelled') {
        finalStatus = 'cancelled';
        finalReason = 'cancelled';
        break;
      }

      let eventsText = '';
      try {
        eventsText = readFileSync(eventsPath, 'utf8');
      } catch {
        eventsText = '';
      }

      const parsed = parseEvents(meta.cli, eventsText);
      if (parsed.sessionId) sessionId = parsed.sessionId;
      if (parsed.finalText) finalText = parsed.finalText;
      if (parsed.errorMessage) errorMessage = parsed.errorMessage;
      usage = mergeUsage(usage, parsed.usage);

      updateJobMetaLocked(paths.dir, {
        sessionId,
        usage,
        errorMessage,
      });

      // D7-3 严格判定顺序（绝不看子进程退出码）
      if (execRes.timedOut) {
        lastReason = 'timeout';
        appendPaneLog(paths.paneLog, `attempt ${attempt} classified: timeout`);
      } else if (execRes.stalled) {
        lastReason = 'stall';
        appendPaneLog(paths.paneLog, `attempt ${attempt} classified: stall`);
      } else if (
        (!parsed.settled && parsed.stopReason !== 'stop' && parsed.stopReason !== 'error' && parsed.stopReason !== 'length')
        || parsed.aborted
        || parsed.stopReason === 'aborted'
      ) {
        lastReason = 'crash';
        appendPaneLog(paths.paneLog, `attempt ${attempt} classified: crash`);
      } else if (parsed.stopReason === 'error') {
        const errKind = classifyError(meta.cli, parsed.errorMessage || execRes.spawnError || '');
        appendPaneLog(paths.paneLog, `attempt ${attempt} classified: error (${errKind})`);
        if (errKind === 'quota') {
          finalStatus = 'quota_exhausted';
          finalReason = 'quota_exhausted';
          break;
        }
        if (errKind === 'rate_limit') {
          if (rateLimitRetries < 1) {
            rateLimitRetries += 1;
            if (attempt >= maxAttempts) rateLimitExtraRun = 1;
            rateLimitRedispatchPending = true;
            lastReason = 'rate_limit';
            appendPaneLog(
              paths.paneLog,
              `rate_limit (429), waiting ${rateLimitWaitMs}ms before re-dispatch (${rateLimitRetries}/1)`,
            );
            await waitCancellable(rateLimitWaitMs);
            if (signalCancelled) {
              finalStatus = 'cancelled';
              finalReason = 'cancelled';
              break;
            }
            continue;
          }
          // AT7：自动等待重派一次后仍遇 429/rate_limit，才按 quota_exhausted 结束。
          finalStatus = 'quota_exhausted';
          finalReason = 'quota_exhausted';
          break;
        }
        if (errKind === 'config') {
          finalStatus = 'failed';
          finalReason = 'config_error';
          break;
        }
        // transient -> api_error
        lastReason = 'api_error';
        if (attempt < maxAttempts) {
          const waitMs = resolveRetryWaitMs(attempt);
          appendPaneLog(paths.paneLog, `transient api_error, waiting ${waitMs}ms before retry`);
          await waitCancellable(waitMs);
          if (signalCancelled) {
            finalStatus = 'cancelled';
            finalReason = 'cancelled';
            break;
          }
          continue;
        }
      } else if (parsed.stopReason === 'length') {
        lastReason = 'truncated';
        appendPaneLog(paths.paneLog, `attempt ${attempt} classified: length (truncated)`);
      } else {
        const needsCtx = parsed.stopReason === 'stop' ? detectNeedsContext(parsed.finalText) : null;
        if (needsCtx !== null) {
          appendPaneLog(paths.paneLog, `attempt ${attempt} classified: needs_context`);
          finalStatus = 'needs_context';
          finalReason = 'needs_context';
          break;
        }

        // 正常结束：复跑 verify
        if (parsedTask.verify.length > 0) {
          const verifyEnv = buildSubcliEnv(meta.cli, {
            role: meta.role,
            jobId: meta.job,
            projectRoot: rootAbs,
            cargoTargetDir: meta.role === 'write' ? cargoTargetDirFor(rootAbs) : undefined,
            baseEnv: process.env,
            extraEnv: worktreeExtraEnv,
          });
          const vRes = await runVerifySuite(parsedTask.verify, {
            attempt,
            cwd: execCwd,
            env: verifyEnv,
            verifyLogPath: paths.verifyLog,
            timeoutMs: verifyTimeoutMs,
            killGraceMs,
          });
          verifyResults = vRes.results;
          if (vRes.allPassed) {
            appendPaneLog(paths.paneLog, `attempt ${attempt} verify passed`);
            finalStatus = 'done';
            finalReason = 'ok';
            break;
          }
          lastReason = 'verify_failed';
          verifyFailureTail = vRes.failureTail;
          appendPaneLog(paths.paneLog, `attempt ${attempt} verify failed`);
        } else {
          finalStatus = 'done';
          finalReason = 'ok';
          break;
        }
      }

      if (attempt >= maxAttempts) {
        finalStatus = 'failed';
        finalReason = lastReason || 'failed';
        break;
      }
    }

    if (finalStatus === 'cancelled') {
      withJobLock(paths.dir, () => {
        const cur = readJobMeta(paths.dir);
        if (cur) {
          writeJobMeta(paths.dir, {
            ...cur,
            status: 'cancelled',
            reason: 'cancelled',
            runnerPid: null,
            childPid: null,
            endedAt: cur.endedAt || new Date().toISOString(),
            notify: 'none',
            mailId: null,
          });
        }
      });
      return readJobMeta(paths.dir);
    }

    const { commitOk, commitError, ...wtInfo } = finalizeWriteWorktree(meta);
    if (commitOk === false) {
      const commitWarn = `worktree 提交失败（现场 worktree 与分支已完整保留，严禁删除）：${commitError || 'commit_failed'}`;
      appendPaneLog(paths.paneLog, `ERROR: ${commitWarn}`);
      finalStatus = 'failed';
      finalReason = 'commit_failed';
      errorMessage = errorMessage ? `${errorMessage}；${commitWarn}` : commitWarn;
    }
    try {
      if (existsSync(paths.verifyLog)) {
        verifyLogText = readFileSync(paths.verifyLog, 'utf8');
      }
    } catch {
      verifyLogText = '';
    }

    const endedAt = new Date().toISOString();
    const previewMeta = {
      ...meta,
      status: finalStatus,
      reason: finalReason,
      attempts,
      maxAttempts,
      sessionId,
      endedAt,
      usage,
      errorMessage,
      verifyResults,
      ...wtInfo,
    };

    const { cardText } = writeJobOutputs(rootAbs, previewMeta, {
      finalText,
      verifyLogText,
      subcliScriptPath,
    });

    const finalMeta = deliverOrHandoffLocked(rootAbs, paths.dir, {
      status: finalStatus,
      reason: finalReason,
      attempts,
      maxAttempts,
      sessionId,
      endedAt,
      usage,
      errorMessage,
      verifyResults,
      resumeMessage: null,
      ...wtInfo,
    }, cardText);

    appendPaneLog(paths.paneLog, `job finished: status=${finalMeta.status}, reason=${finalMeta.reason}, notify=${finalMeta.notify}`);
    return finalMeta;
  } catch (err) {
    const errMsg = err?.stack || err?.message || String(err);
    appendPaneLog(paths.paneLog, `runner uncaught error: ${errMsg}`);

    try {
      const curMeta = readJobMeta(paths.dir) || meta;
      if (curMeta.status === 'cancelled') {
        return curMeta;
      }
      let wtInfo = {};
      let commitErrNote = '';
      try {
        const res = finalizeWriteWorktree(curMeta);
        if (res.commitOk === false) {
          commitErrNote = `；worktree 提交失败（现场已保留）：${res.commitError || 'commit_failed'}`;
        }
        const { commitOk: _ok, commitError: _err, ...rest } = res;
        wtInfo = rest;
      } catch {
        wtInfo = {};
      }
      const endedAt = new Date().toISOString();
      const errMeta = {
        ...curMeta,
        status: 'failed',
        reason: 'runner_error',
        errorMessage: `${err?.message || String(err)}${commitErrNote}`,
        endedAt,
        ...wtInfo,
      };
      const { cardText } = writeJobOutputs(rootAbs, errMeta, {
        finalText: finalText || '',
        verifyLogText: verifyLogText || '',
        subcliScriptPath,
      });
      return deliverOrHandoffLocked(rootAbs, paths.dir, {
        status: 'failed',
        reason: 'runner_error',
        errorMessage: `${err?.message || String(err)}${commitErrNote}`,
        endedAt,
        resumeMessage: null,
        ...wtInfo,
      }, cardText);
    } catch {
      // 最极端兜底：直接原子写 meta 保证不留 running
      try {
        Atomics.wait(SLEEP_CELL, 0, 0, 1);
        const cur = readJobMeta(paths.dir) || meta;
        if (cur.status !== 'cancelled') {
          writeJobMeta(paths.dir, {
            ...cur,
            status: 'failed',
            reason: 'runner_error',
            errorMessage: err?.message || String(err),
            runnerPid: null,
            childPid: null,
            endedAt: new Date().toISOString(),
          });
        }
      } catch {
        // ignore
      }
      throw err;
    }
  }
}

/**
 * Stage 134 S1a（T559）：按任务 meta 的 backend 判活（老任务无 backend 字段按 tmux 兼容；
 * 副本任务 cli=native 无终端恒判死）。切换 roster backend 配置不影响已在跑任务的判活后端。
 */
function isBackendJobAlive(projectRoot, meta) {
  if (!meta || typeof meta !== 'object' || isNativeCopyJob(meta)) return false;
  const name = typeof meta.backend === 'string' && meta.backend.trim()
    ? meta.backend.trim().toLowerCase()
    : 'tmux';
  let backend;
  try {
    backend = getBackend(name);
  } catch {
    backend = getBackend('tmux');
  }
  return backend.alive({ ...backend.locate(meta), projectRoot });
}

export function reapSubcliJobs(projectRoot, {
  nowMs = Date.now(),
  subcliScriptPath = DEFAULT_SUBCLI_SCRIPT_PATH,
} = {}) {
  const rootAbs = resolve(projectRoot);
  const metas = listAllJobMetas(rootAbs);
  const reaped = [];

  for (const m of metas) {
    const isStalePending =
      m.status === 'pending' &&
      m.createdAt &&
      Number.isFinite(Date.parse(m.createdAt)) &&
      (nowMs - Date.parse(m.createdAt) >= 15_000);
    if (m.status !== 'running' && !isStalePending) continue;

    const paneAlive = isBackendJobAlive(rootAbs, m);
    const pidAlive = Boolean(m.runnerPid && isPidAlive(m.runnerPid));
    if (paneAlive || pidAlive) continue;

    const paths = jobPaths(rootAbs, m.job);
    const res = withJobLock(paths.dir, () => {
      const cur = readJobMeta(paths.dir);
      if (!cur) return null;
      const curPendingStale =
        cur.status === 'pending' &&
        cur.createdAt &&
        Number.isFinite(Date.parse(cur.createdAt)) &&
        (nowMs - Date.parse(cur.createdAt) >= 15_000);
      if (cur.status !== 'running' && !curPendingStale) return null;
      if (isBackendJobAlive(rootAbs, cur)) return null;
      if (cur.runnerPid && isPidAlive(cur.runnerPid)) return null;

      let wtInfo = {};
      let reapCommitNote = '';
      try {
        const res = finalizeWriteWorktree(cur);
        if (res.commitOk === false) {
          reapCommitNote = `；worktree 提交失败（现场已保留）：${res.commitError || 'commit_failed'}`;
        }
        const { commitOk: _ok, commitError: _err, ...rest } = res;
        wtInfo = rest;
      } catch {
        wtInfo = {};
      }

      let verifyLogText = '';
      try {
        if (existsSync(paths.verifyLog)) verifyLogText = readFileSync(paths.verifyLog, 'utf8');
      } catch {
        verifyLogText = '';
      }

      const endedAt = new Date(nowMs).toISOString();
      const nextMeta = {
        ...cur,
        status: 'failed',
        reason: 'runner_died',
        runnerPid: null,
        childPid: null,
        endedAt,
        errorMessage: `${cur.errorMessage || 'runner 进程已退出且状态未结算'}${reapCommitNote}`,
        ...wtInfo,
      };

      const { cardText } = writeJobOutputs(rootAbs, nextMeta, {
        finalText: '',
        verifyLogText,
        subcliScriptPath,
      });

      const wl = readWaitLock(paths.dir);
      let notify = 'none';
      let mailId = null;
      if (wl && isPidAlive(wl.pid)) {
        notify = 'waiter';
      } else {
        const mailRes = enqueueMail(rootAbs, {
          from: cur.subcli,
          to: cur.parentName,
          type: 'subcli_done',
          system: false,
          signed: cardText,
        });
        kickMail(rootAbs, cur.parentName);
        notify = 'mail';
        mailId = mailRes.id;
      }

      const finalMeta = { ...nextMeta, notify, mailId };
      writeJobMeta(paths.dir, finalMeta);
      return {
        job: finalMeta.job,
        subcli: finalMeta.subcli,
        parentName: finalMeta.parentName,
        reason: finalMeta.reason,
        notify: finalMeta.notify,
        mailId: finalMeta.mailId,
      };
    });

    if (res) reaped.push(res);
  }

  return { reaped };
}
