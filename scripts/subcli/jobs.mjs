// Stage 083 S5 (D6): 任务登记目录、.lock/ 互斥、meta.json 原子读写、wait.lock 与私有 tmux 原语
// Stage 085 S2 (D4/D5): 统一 tmux 命名（session `subcli` + `<项目名>/<父级名字>` window）、pane 级定位、
//                        pane 尺寸防 `no space` 与 subcli 环境隔离白名单

import { spawnSync } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import {
  existsSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  realpathSync,
  renameSync,
  rmSync,
  statSync,
  unlinkSync,
  writeFileSync,
} from 'node:fs';
import { homedir, userInfo } from 'node:os';
import { basename, dirname, join, resolve } from 'node:path';
import { getSubcliSpec, isPidAlive, listSubcliClis } from '../engines.mjs';
import { SUBCLI_TMUX_SESSION, resolveSubcliTmuxSocket } from '../identity.mjs';

export const JOB_ID_RE = /^[a-z][a-z0-9_-]{0,31}-\d{8}-\d{6}-[0-9a-f]{4}$/;

const SLEEP_CELL = new Int32Array(new SharedArrayBuffer(4));
function sleepSyncMs(ms) {
  if (ms > 0) Atomics.wait(SLEEP_CELL, 0, 0, ms);
}

export function isValidJobId(jobId) {
  return typeof jobId === 'string' && JOB_ID_RE.test(jobId);
}

export function jobsRootDir(projectRoot) {
  return join(resolve(projectRoot), 'work', 'subcli', 'jobs');
}

export function jobDirFor(projectRoot, jobId) {
  return join(jobsRootDir(projectRoot), jobId);
}

export function jobPaths(projectRoot, jobId) {
  const dir = jobDirFor(projectRoot, jobId);
  return {
    dir,
    task: join(dir, 'task.md'),
    meta: join(dir, 'meta.json'),
    paneLog: join(dir, 'pane.log'),
    verifyLog: join(dir, 'verify.log'),
    result: join(dir, 'result.md'),
    card: join(dir, 'card.md'),
    sessionDir: join(dir, 'session'),
    lockDir: join(dir, '.lock'),
    waitLock: join(dir, 'wait.lock'),
    eventsFile: (attempt) => join(dir, `events-${attempt}.jsonl`),
    stderrFile: (attempt) => join(dir, `stderr-${attempt}.log`),
  };
}

function formatTimestampCompact(date = new Date()) {
  const pad2 = (n) => String(n).padStart(2, '0');
  const yyyy = date.getFullYear();
  const mm = pad2(date.getMonth() + 1);
  const dd = pad2(date.getDate());
  const hh = pad2(date.getHours());
  const mi = pad2(date.getMinutes());
  const ss = pad2(date.getSeconds());
  return `${yyyy}${mm}${dd}-${hh}${mi}${ss}`;
}

export function generateJobId(projectRoot, subcliName, now = new Date()) {
  const stamp = formatTimestampCompact(now);
  for (let i = 0; i < 32; i += 1) {
    const hex = randomBytes(2).toString('hex');
    const candidate = `${subcliName}-${stamp}-${hex}`;
    if (!JOB_ID_RE.test(candidate)) {
      throw new Error(`生成的任务号不符合规范: ${candidate}`);
    }
    if (!existsSync(jobDirFor(projectRoot, candidate))) {
      return candidate;
    }
  }
  throw new Error(`无法生成唯一任务号（目录碰撞次数过多）: ${subcliName}`);
}

export function writeFileAtomic(targetPath, content, encoding = 'utf8') {
  const dir = dirname(targetPath);
  mkdirSync(dir, { recursive: true });
  const tmp = join(
    dir,
    `.tmp-${process.pid}-${Date.now()}-${Math.random().toString(16).slice(2)}`,
  );
  writeFileSync(tmp, content, encoding);
  try {
    renameSync(tmp, targetPath);
  } catch (err) {
    try { unlinkSync(tmp); } catch { /* ignore */ }
    throw err;
  }
}

function tryRecoverStaleLock(lockDir, staleAfterMs = 5000) {
  try {
    const st = statSync(lockDir);
    if (Date.now() - st.mtimeMs < staleAfterMs) return false;
    const ownerPath = join(lockDir, 'owner.json');
    if (existsSync(ownerPath)) {
      try {
        const owner = JSON.parse(readFileSync(ownerPath, 'utf8'));
        if (owner?.pid && isPidAlive(owner.pid)) return false;
      } catch {
        // owner.json 损坏且超时，视作孤儿锁清理
      }
    }
    rmSync(lockDir, { recursive: true, force: true });
    return true;
  } catch {
    return false;
  }
}

/**
 * 基于 mkdir 的原子互斥锁（同步可重入保护：不同进程/同进程串行化读改写 meta.json 与 wait.lock）。
 */
export function withJobLock(jobDir, fn, { timeoutMs = 15_000, pollMs = 10 } = {}) {
  const lockDir = join(jobDir, '.lock');
  const deadline = Date.now() + Math.max(100, Number(timeoutMs) || 15_000);
  let acquired = false;

  while (!acquired) {
    try {
      mkdirSync(lockDir);
      acquired = true;
      try {
        writeFileSync(
          join(lockDir, 'owner.json'),
          JSON.stringify({ pid: process.pid, at: Date.now() }),
          'utf8',
        );
      } catch {
        // ignore owner write failure
      }
    } catch (err) {
      if (err?.code === 'ENOENT') {
        mkdirSync(jobDir, { recursive: true });
        continue;
      }
      if (err?.code !== 'EEXIST') throw err;
      if (Date.now() >= deadline) {
        if (!tryRecoverStaleLock(lockDir, 2000)) {
          throw new Error(`获取任务锁超时: ${lockDir}`);
        }
        continue;
      }
      tryRecoverStaleLock(lockDir, 5000);
      sleepSyncMs(pollMs);
    }
  }

  try {
    return fn();
  } finally {
    try {
      rmSync(lockDir, { recursive: true, force: true });
    } catch {
      // ignore unlock cleanup
    }
  }
}

export function readJobMeta(jobDir) {
  const metaPath = join(jobDir, 'meta.json');
  if (!existsSync(metaPath)) return null;
  return JSON.parse(readFileSync(metaPath, 'utf8'));
}

export function writeJobMeta(jobDir, meta) {
  const metaPath = join(jobDir, 'meta.json');
  writeFileAtomic(metaPath, `${JSON.stringify(meta, null, 2)}\n`, 'utf8');
  return meta;
}

export function updateJobMetaLocked(jobDir, updater) {
  return withJobLock(jobDir, () => {
    const cur = readJobMeta(jobDir);
    if (!cur) throw new Error(`任务元信息不存在: ${join(jobDir, 'meta.json')}`);
    const next = typeof updater === 'function'
      ? updater(cur)
      : { ...cur, ...updater };
    writeJobMeta(jobDir, next);
    return next;
  });
}

export function initJobDirectory(projectRoot, meta, rawTaskMarkdown) {
  const p = jobPaths(projectRoot, meta.job);
  mkdirSync(p.dir, { recursive: true });
  mkdirSync(p.sessionDir, { recursive: true });
  writeFileAtomic(p.task, String(rawTaskMarkdown ?? ''), 'utf8');
  writeJobMeta(p.dir, meta);
  return p;
}

export function listAllJobMetas(projectRoot) {
  const root = jobsRootDir(projectRoot);
  if (!existsSync(root)) return [];
  const out = [];
  for (const ent of readdirSync(root, { withFileTypes: true })) {
    if (!ent.isDirectory()) continue;
    const jobDir = join(root, ent.name);
    const metaPath = join(jobDir, 'meta.json');
    if (!existsSync(metaPath)) continue;
    try {
      const meta = JSON.parse(readFileSync(metaPath, 'utf8'));
      if (meta && typeof meta === 'object') {
        out.push({ ...meta, job: meta.job || ent.name, jobDir });
      }
    } catch {
      // 跳过损坏 meta
    }
  }
  out.sort((a, b) => String(b.createdAt || '').localeCompare(String(a.createdAt || '')));
  return out;
}

export function writeWaitLock(jobDir, pid = process.pid) {
  const path = join(jobDir, 'wait.lock');
  writeFileAtomic(path, `${JSON.stringify({ pid, createdAt: Date.now() })}\n`, 'utf8');
}

export function readWaitLock(jobDir) {
  const path = join(jobDir, 'wait.lock');
  if (!existsSync(path)) return null;
  try {
    const parsed = JSON.parse(readFileSync(path, 'utf8'));
    if (parsed && Number.isInteger(parsed.pid) && parsed.pid > 0) return parsed;
  } catch {
    // ignore corrupt wait.lock
  }
  return null;
}

export function removeWaitLock(jobDir) {
  const path = join(jobDir, 'wait.lock');
  try {
    unlinkSync(path);
  } catch (err) {
    if (err?.code !== 'ENOENT') throw err;
  }
}

// ---------- 私有 tmux helpers（一律参数数组，不经 shell；Stage 085 S2 D4） ----------

export { SUBCLI_TMUX_SESSION };

export const PANE_WIDTH = 200;
export const PANE_HEIGHT = 40;

/** n 个竖向 pane 的 window 高度：每个 pane 40 行 + n-1 条边框。 */
export function windowHeight(paneCount) {
  const n = Math.max(1, Number(paneCount) || 1);
  return PANE_HEIGHT * n + (n - 1);
}

function sanitizeTmuxNamePart(value, fallback) {
  const cleaned = String(value ?? '')
    .replace(/[^A-Za-z0-9_-]+/g, '_')
    .replace(/^_+|_+$/g, '');
  return cleaned || fallback;
}

function tmuxProjectName(projectRoot) {
  let real;
  try {
    real = realpathSync(projectRoot);
  } catch {
    real = resolve(projectRoot);
  }
  return sanitizeTmuxNamePart(basename(real), 'project');
}

/** 兼容旧 API：session 固定为 `subcli`（不再按项目 hash 生成 p-<hash>）。 */
export function tmuxSessionName() {
  return SUBCLI_TMUX_SESSION;
}

/** window 名：`<项目名>/<父级名字>`，仅 [A-Za-z0-9_-]，绝不含 `.`。 */
export function tmuxWindowName(projectRoot, parentName) {
  return `${tmuxProjectName(projectRoot)}/${sanitizeTmuxNamePart(parentName, 'parent')}`;
}

// ---------- D5：subcli 环境隔离（I-174） ----------

const SUBCLI_ENV_STRIP_RE = /^(?:HC_|HERDR_|CODINGHUB_PANE_|CLAUDE|ANTIGRAVITY_|GEMINI_)/;
const SUBCLI_TEST_ONLY_ENV_KEYS = new Set([
  // 测试钩子绝不进入任务 pane（生产与 AT8 均不设置）
  'CODINGHUB_SUBCLI_PROC_ROOT',
  'CODINGHUB_SUBCLI_JOBS_HOME',
]);
const SUBCLI_SHELL_WHITELIST = [
  'USER',
  'LOGNAME',
  'SHELL',
  'LANG',
  'LC_ALL',
  'PATH',
  'XDG_RUNTIME_DIR',
  'TMPDIR',
  'TERM',
  'TMUX_TMPDIR',
];
const SUBCLI_RUNNER_ENV_KEYS = [
  'CODINGHUB_ENGINES_JSON',
  'AGENT_PANEL_ENGINES_JSON',
  'CODINGHUB_MAIL_INTERNAL_URL',
  'MAIL_TTL_MS',
  'CODINGHUB_PROJECT_ROOT',
];

function isForwardableEnvValue(v) {
  return typeof v === 'string' && v !== '' && !v.includes('\0') && !v.includes('\n');
}

/**
 * 宿主真实家目录：与 engines.mjs::resolveHostHomedir 同源（userInfo().homedir），
 * **绝不继承父进程 baseEnv.HOME**；仅单测显式 CODINGHUB_SUBCLI_JOBS_HOME 可覆盖。
 */
export function resolveSubcliJobsHostHome(env = process.env) {
  const override = typeof env?.CODINGHUB_SUBCLI_JOBS_HOME === 'string'
    ? env.CODINGHUB_SUBCLI_JOBS_HOME.trim()
    : '';
  if (override) return override;
  try {
    const h = userInfo()?.homedir;
    if (typeof h === 'string' && h.trim()) return h.trim();
  } catch {
    // fallback below
  }
  return homedir();
}

/** 动态收集全部 subcli 引擎 envPassthrough 的并集（单一来源 scripts/engines.json）。 */
function collectSubcliEnginePassthroughKeys() {
  const keys = new Set();
  for (const cli of listSubcliClis()) {
    const passthrough = getSubcliSpec(cli)?.envPassthrough;
    if (!Array.isArray(passthrough)) continue;
    for (const k of passthrough) {
      if (typeof k === 'string' && k.trim()) keys.add(k.trim());
    }
  }
  return keys;
}

/**
 * 收窄后转交 tmux pane 外壳的环境：
 * - HOME 固定宿主真实家目录（不继承父席位隔离 HOME）；
 * - 仅白名单 + runner 变量 + 合法 CODINGHUB_SUBCLI_* + 引擎 envPassthrough 并集；
 * - 最后合入 extraEnv，再双重剥离 HC_* / HERDR_* / TMUX / TMUX_PANE / CODINGHUB_PANE_* / CLAUDE* /
 *   ANTIGRAVITY_* / GEMINI_*，确保父席位会话变量零泄露。
 */
export function collectTmuxForwardEnv(baseEnv = process.env, extraEnv = {}) {
  const merged = {};

  for (const k of SUBCLI_SHELL_WHITELIST) {
    if (isForwardableEnvValue(baseEnv?.[k])) merged[k] = baseEnv[k];
  }
  if (!merged.TERM) merged.TERM = 'xterm-256color';

  for (const k of SUBCLI_RUNNER_ENV_KEYS) {
    if (isForwardableEnvValue(baseEnv?.[k])) merged[k] = baseEnv[k];
  }

  for (const [k, v] of Object.entries(baseEnv || {})) {
    if (!k.startsWith('CODINGHUB_SUBCLI_')) continue;
    if (SUBCLI_TEST_ONLY_ENV_KEYS.has(k)) continue;
    if (!/^[A-Za-z_][A-Za-z0-9_]*$/.test(k)) continue;
    if (isForwardableEnvValue(v)) merged[k] = v;
  }

  for (const k of collectSubcliEnginePassthroughKeys()) {
    if (SUBCLI_TEST_ONLY_ENV_KEYS.has(k) || SUBCLI_ENV_STRIP_RE.test(k)) continue;
    if (isForwardableEnvValue(baseEnv?.[k])) merged[k] = baseEnv[k];
  }

  for (const [k, v] of Object.entries(extraEnv || {})) {
    if (SUBCLI_TEST_ONLY_ENV_KEYS.has(k)) continue;
    if (isForwardableEnvValue(v)) merged[k] = v;
  }

  for (const k of Object.keys(merged)) {
    if (SUBCLI_ENV_STRIP_RE.test(k) || k === 'TMUX' || k === 'TMUX_PANE') delete merged[k];
  }
  merged.HOME = resolveSubcliJobsHostHome(baseEnv);
  return merged;
}

function cleanTmuxClientEnv(env = process.env) {
  const out = {};
  for (const [k, v] of Object.entries(env || {})) {
    if (k === 'TMUX' || k === 'TMUX_PANE' || SUBCLI_ENV_STRIP_RE.test(k)) continue;
    if (SUBCLI_TEST_ONLY_ENV_KEYS.has(k)) continue;
    if (typeof v === 'string') out[k] = v;
  }
  // 防止新建 tmux server 继承父席位的隔离 HOME 或会话变量
  out.HOME = resolveSubcliJobsHostHome(env);
  return out;
}

function runTmux(socket, args, env = process.env) {
  try {
    return spawnSync('tmux', ['-L', socket, ...args], {
      encoding: 'utf8',
      env: cleanTmuxClientEnv(env),
      maxBuffer: 16 * 1024 * 1024,
      timeout: 5000,
    });
  } catch (err) {
    return { status: null, stdout: '', stderr: err?.message || String(err), error: err };
  }
}

/** tmux -L 的 socket 目录：TMUX_TMPDIR 优先，否则 /tmp/tmux-<uid>。 */
function tmuxSocketPathPosix(socket, env = process.env) {
  const base = typeof env?.TMUX_TMPDIR === 'string' && env.TMUX_TMPDIR.trim()
    ? env.TMUX_TMPDIR.trim()
    : '/tmp';
  const uid = typeof process.getuid === 'function' ? process.getuid() : 0;
  return join(base, `tmux-${uid}`, String(socket));
}

function tmuxSocketLikelyExists(socket, env = process.env) {
  if (!socket) return false;
  try {
    return existsSync(tmuxSocketPathPosix(socket, env));
  } catch {
    return false;
  }
}

export function tmuxHasSession(socket, session, env = process.env) {
  if (!tmuxSocketLikelyExists(socket, env)) return false;
  const res = runTmux(socket, ['has-session', '-t', session], env);
  return res.status === 0;
}

const WINDOW_FORMAT = '#{window_id}\t#{window_name}\t#{pane_id}\t#{pane_pid}\t#{pane_dead}';
const PANE_FORMAT = '#{pane_id}\t#{@codinghub_job}\t#{pane_pid}\t#{pane_dead}\t#{window_name}\t#{window_id}';

function parsePaneLine(line) {
  const [paneId, job, panePidRaw, paneDeadRaw, windowName, windowId] = line.split('\t');
  if (!paneId || !paneId.startsWith('%')) return null;
  const panePid = Number(panePidRaw);
  return {
    paneId,
    job: job || '',
    panePid: Number.isInteger(panePid) && panePid > 0 ? panePid : null,
    dead: paneDeadRaw === '1',
    window: windowName || '',
    windowId: windowId || '',
  };
}

/** 列出 session 内全部 pane（-s）。 */
export function tmuxListPanes(socket, session = SUBCLI_TMUX_SESSION, env = process.env) {
  if (!tmuxSocketLikelyExists(socket, env)) return [];
  const res = runTmux(socket, ['list-panes', '-s', '-t', session, '-F', PANE_FORMAT], env);
  if (res.status !== 0 || !res.stdout) return [];
  const out = [];
  for (const line of String(res.stdout).split(/\r?\n/)) {
    if (!line.trim()) continue;
    const parsed = parsePaneLine(line);
    if (parsed) out.push(parsed);
  }
  return out;
}

/** 列出某个 window（target 可为 pane id / window id / session:window）内的 pane。 */
function tmuxListPanesInWindow(socket, target, env = process.env) {
  if (!tmuxSocketLikelyExists(socket, env)) return [];
  const res = runTmux(socket, ['list-panes', '-t', target, '-F', PANE_FORMAT], env);
  if (res.status !== 0 || !res.stdout) return [];
  const out = [];
  for (const line of String(res.stdout).split(/\r?\n/)) {
    if (!line.trim()) continue;
    const parsed = parsePaneLine(line);
    if (parsed) out.push(parsed);
  }
  return out;
}

export function tmuxListWindowsDetailed(socket, session, env = process.env) {
  if (!tmuxSocketLikelyExists(socket, env)) return [];
  const res = runTmux(socket, ['list-windows', '-t', session, '-F', WINDOW_FORMAT], env);
  if (res.status !== 0 || !res.stdout) return [];
  const out = [];
  for (const line of String(res.stdout).split(/\r?\n/)) {
    if (!line.trim()) continue;
    const [windowId, name, paneId, panePidRaw, paneDeadRaw] = line.split('\t');
    const panePid = Number(panePidRaw);
    out.push({
      windowId: windowId || '',
      name: name || '',
      paneId: paneId || '',
      panePid: Number.isInteger(panePid) && panePid > 0 ? panePid : null,
      paneDead: paneDeadRaw === '1',
    });
  }
  return out;
}

export function tmuxListWindows(socket, session, env = process.env) {
  return tmuxListWindowsDetailed(socket, session, env).map((w) => ({
    name: w.name,
    panePid: w.panePid,
    paneDead: w.paneDead,
  }));
}

export function tmuxWindowInfo(socket, session, windowName, env = process.env) {
  const wins = tmuxListWindowsDetailed(socket, session, env);
  return wins.find((w) => w.name === windowName) || null;
}

export function tmuxWindowAlive(socket, session, windowName, env = process.env) {
  const win = tmuxWindowInfo(socket, session, windowName, env);
  return Boolean(win && !win.paneDead);
}

/** 兼容旧调用：按 window 名杀窗口（仅在无 paneId 的老任务兼容路径使用）。 */
export function tmuxKillWindow(socket, session, windowName, env = process.env) {
  if (!tmuxSocketLikelyExists(socket, env)) return false;
  const res = runTmux(socket, ['kill-window', '-t', `${session}:${windowName}`], env);
  return res.status === 0;
}

const LEGACY_SUBCLI_TMUX_SOCKET = 'codinghub-subcli';

/**
 * 解析任务 tmux 坐标（新任务优先 meta 字段；老任务按 tmuxTarget / 旧默认 socket 优雅回退）。
 * 绝不抛异常：socket / session 找不到时由上层视为已结束。
 */
export function resolveJobTmuxMeta(projectRoot, meta, env = process.env) {
  const m = meta && typeof meta === 'object' ? meta : {};
  const rawTarget = typeof m.tmuxTarget === 'string' ? m.tmuxTarget.trim() : '';
  let targetSession = '';
  let targetWindow = '';
  const sep = rawTarget.indexOf(':');
  if (sep > 0) {
    targetSession = rawTarget.slice(0, sep).trim();
    targetWindow = rawTarget.slice(sep + 1).trim();
  }

  const paneId = typeof m.tmuxPaneId === 'string' && m.tmuxPaneId.trim().startsWith('%')
    ? m.tmuxPaneId.trim()
    : null;
  const explicitSocket = typeof m.tmuxSocket === 'string' ? m.tmuxSocket.trim() : '';
  const session = (typeof m.tmuxSession === 'string' && m.tmuxSession.trim())
    || targetSession
    || SUBCLI_TMUX_SESSION;
  const window = (typeof m.tmuxWindow === 'string' && m.tmuxWindow.trim())
    || targetWindow
    || tmuxWindowName(projectRoot, m.parentName);

  // 084 及之前老任务：无 tmuxPaneId / tmuxSession / tmuxWindow，仅 tmuxTarget: 'p-xxxx:jobId'
  const legacy = !paneId && !m.tmuxSession && !m.tmuxWindow;
  let socket = explicitSocket;
  if (!socket) socket = legacy ? LEGACY_SUBCLI_TMUX_SOCKET : resolveSubcliTmuxSocket(env);

  return { socket, session, window, paneId, legacy };
}

/** 副本任务（088 S12 / D5）：`cli: "native"` 标记由引擎自带子代理在 worktree 内施工，无 runner / tmux。 */
export function isNativeCopyJob(meta) {
  return Boolean(meta && typeof meta === 'object' && typeof meta.cli === 'string' && meta.cli.trim() === 'native');
}

/**
 * 按 meta 坐标探测 pane 存活：新任务按 paneId 匹配 same socket subcli session 的 pane 列表；
 * 老任务回退 list-windows。找不到 socket / session 一律视为已结束（不抛异常）。
 */
export function tmuxPaneInfoForMeta(projectRoot, meta, env = process.env) {
  const coords = resolveJobTmuxMeta(projectRoot, meta, env);
  const info = {
    ...coords,
    alive: false,
    matched: false,
    panePid: null,
    paneDead: null,
    jobOption: null,
    windowId: null,
  };

  // 阶段 088 S12（D5）：副本任务（cli=native）没有 runner / tmux 窗口。
  // 必须在回退按 parentName 推算窗口名之前短路，否则父席位正在跑的子任务窗口会被误判成本任务存活。
  if (isNativeCopyJob(meta)) return info;

  if (coords.paneId) {
    const panes = tmuxListPanes(coords.socket, coords.session, env);
    const hit = panes.find((p) => p.paneId === coords.paneId);
    if (hit) {
      info.matched = true;
      info.panePid = hit.panePid;
      info.paneDead = hit.dead;
      info.jobOption = hit.job || null;
      info.windowId = hit.windowId || null;
      if (hit.window) info.window = hit.window;
      const jobId = String(meta?.job ?? '');
      const jobMatches = !hit.job || !jobId || hit.job === jobId;
      info.alive = !hit.dead && jobMatches;
    }
    return info;
  }

  const wins = tmuxListWindowsDetailed(coords.socket, coords.session, env);
  const win = wins.find((w) => w.name === coords.window);
  if (win) {
    info.matched = true;
    info.panePid = win.panePid;
    info.paneDead = win.paneDead;
    info.windowId = win.windowId || null;
    info.alive = !win.paneDead;
  }
  return info;
}

export function tmuxJobAlive(projectRoot, meta, env = process.env) {
  return tmuxPaneInfoForMeta(projectRoot, meta, env).alive;
}

/** 只杀 pane（新任务）；老格式无 paneId 才按原 window 兼容处理。绝不杀 session/server。 */
export function tmuxKillJobPane(projectRoot, meta, env = process.env) {
  const info = tmuxPaneInfoForMeta(projectRoot, meta, env);
  const jobId = String(meta?.job ?? '');
  const paneBelongs = !jobId || !info.jobOption || info.jobOption === jobId;
  if (info.paneId && info.matched && paneBelongs) {
    return runTmux(info.socket, ['kill-pane', '-t', info.paneId], env).status === 0;
  }
  if (info.window && info.matched) {
    return runTmux(
      info.socket,
      ['kill-window', '-t', `${info.session}:${info.window}`],
      env,
    ).status === 0;
  }
  return false;
}

/**
 * 三选一创建 pane（new-session / new-window / split-window），全部返回真实 %N；
 * 创建前先扩容 window 防 `no space`，创建后立即打 @codinghub_job 与尺寸/布局选项。
 */
export function tmuxStartJobWindow({
  projectRoot,
  jobId,
  parentName = '',
  cwd,
  commandArgv,
  env = process.env,
  extraEnv = {},
}) {
  const socket = resolveSubcliTmuxSocket(env);
  const session = SUBCLI_TMUX_SESSION;
  const window = tmuxWindowName(projectRoot, parentName || jobId);
  const startCwd = cwd || resolve(projectRoot);
  const forwardEnv = collectTmuxForwardEnv(env, {
    CODINGHUB_SUBCLI_JOB: jobId,
    CODINGHUB_PROJECT_ROOT: resolve(projectRoot),
    CODINGHUB_SUBCLI_TMUX_SOCKET: socket,
    ...extraEnv,
  });

  // 用 `env -i` 彻底隔离 pane 进程环境：即便共用 `-L codinghub` 的既有 tmux server 全局环境
  // 曾由 agy / 其他父席位启动并带有 ANTIGRAVITY_* / 隔离 HOME 等变量，pane 外壳也零继承。
  const isolatedCmd = [
    '/usr/bin/env',
    '-i',
    ...Object.entries(forwardEnv).map(([k, v]) => `${k}=${v}`),
    ...commandArgv,
  ];

  // 独立干净 server：仅当 socket 尚不存在时启动（共用 codinghub socket 时绝不覆盖无关选项）
  if (!tmuxSocketLikelyExists(socket, env)) {
    runTmux(socket, ['-f', '/dev/null', 'start-server', ';', 'set-option', '-s', 'exit-empty', 'off'], env);
  }

  const newSession = () => runTmux(socket, [
    '-f', '/dev/null',
    'new-session',
    '-d',
    '-P', '-F', '#{pane_id}',
    '-s', session,
    '-n', window,
    '-x', String(PANE_WIDTH),
    '-y', String(PANE_HEIGHT),
    '-c', startCwd,
    ...isolatedCmd,
  ], env);

  const newWindow = () => runTmux(socket, [
    'new-window',
    '-d',
    '-P', '-F', '#{pane_id}',
    '-t', session,
    '-n', window,
    '-c', startCwd,
    ...isolatedCmd,
  ], env);

  const splitExisting = (win) => {
    const panesBefore = tmuxListPanesInWindow(socket, win.windowId || win.paneId || `${session}:${window}`, env);
    const livePane = panesBefore.find((p) => !p.dead);
    const targetPane = livePane?.paneId || (win.paneId && win.paneId.startsWith('%') ? win.paneId : '');
    if (!targetPane) {
      return { status: 1, stdout: '', stderr: 'no live pane to split' };
    }
    const nextCount = Math.max(1, panesBefore.length + 1);
    runTmux(socket, ['set-window-option', '-t', win.windowId || targetPane, 'window-size', 'manual'], env);
    // 先扩容防 no space，再 split
    runTmux(socket, [
      'resize-window',
      '-t', win.windowId || targetPane,
      '-x', String(PANE_WIDTH),
      '-y', String(windowHeight(nextCount)),
    ], env);
    return runTmux(socket, [
      'split-window',
      '-v',
      '-d',
      '-P', '-F', '#{pane_id}',
      '-t', targetPane,
      '-c', startCwd,
      ...isolatedCmd,
    ], env);
  };

  let res = null;
  for (let attempt = 0; attempt < 3; attempt += 1) {
    if (!tmuxHasSession(socket, session, env)) {
      res = newSession();
      if (res.status === 0) break;
      if (/duplicate session/i.test(res.stderr || '')) continue;
      break;
    }
    const wins = tmuxListWindowsDetailed(socket, session, env);
    const existing = wins.find((w) => w.name === window);
    if (!existing) {
      res = newWindow();
      if (res.status === 0) break;
      if (/can't find session|session not found|no such session/i.test(res.stderr || '')) continue;
      break;
    }
    res = splitExisting(existing);
    if (res.status === 0) break;
    if (/can't find|no such|no live pane/i.test(res.stderr || '')) continue;
    break;
  }

  if (!res || res.status !== 0) {
    throw new Error(
      `启动 subcli tmux pane 失败 (${socket} ${session}:${window}): `
      + `${res?.stderr || res?.stdout || `exit ${res?.status}`}`,
    );
  }

  const paneId = String(res.stdout || '').trim().split(/\r?\n/)[0] || '';

  if (paneId) {
    runTmux(socket, ['set-option', '-p', '-t', paneId, '@codinghub_job', jobId], env);
    runTmux(socket, ['set-option', '-w', '-t', paneId, 'remain-on-exit', 'off'], env);
    runTmux(socket, ['set-option', '-w', '-t', paneId, 'automatic-rename', 'off'], env);
    runTmux(socket, ['set-window-option', '-t', paneId, 'window-size', 'manual'], env);

    const panesNow = tmuxListPanesInWindow(socket, paneId, env);
    const paneCount = Math.max(1, panesNow.length);
    runTmux(socket, [
      'resize-window',
      '-t', paneId,
      '-x', String(PANE_WIDTH),
      '-y', String(windowHeight(paneCount)),
    ], env);
    runTmux(socket, ['select-layout', '-t', paneId, 'even-vertical'], env);
  }

  return {
    socket,
    session,
    window,
    paneId: paneId || null,
    tmuxSocket: socket,
    tmuxSession: session,
    tmuxWindow: window,
    tmuxPaneId: paneId || null,
    tmuxTarget: paneId ? `${session}:${window} (${paneId})` : `${session}:${window}`,
  };
}
