// initializer + 统一门户单进程 HTTP/WS 服务
// 默认端口：INITIALIZER_PORT || PORTAL_PORT || 7320（绑 0.0.0.0 供本机与局域网）
//   - `/`（顶层） / `/portal` → 顶部导航壳页（Ovis 工作台 ↔ Initializer 配置 + 配对码生成 + 看门狗告警横幅）
//   - `/_init/*`              → 进程内直跑 Initializer 页面与 API（复用 Ovis 原生 Token / 设备 Cookie 鉴权 + 同源 CSRF 守卫）
//   - `/_internal/mail/system-now` → 本机脚本同步投递（仅 loopback + 本机 Host；投递已入局信件，Ovis 透传前接管）
//   - 其余路径与 `/ws`        → 透传至 Ovis（127.0.0.1:7317，由 Ovis 原生鉴权与持久设备信任把关）

import http from 'node:http';
import inspector from 'node:inspector';
import { execFile, spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { promisify } from 'node:util';
import {
  appendFileSync,
  readdirSync,
  readFileSync,
  writeFileSync,
  existsSync,
  copyFileSync,
  mkdirSync,
  openSync,
  closeSync,
  realpathSync,
  renameSync,
  statSync,
  unlinkSync,
  watch,
} from 'node:fs';
import { stat as fsStatAsync } from 'node:fs/promises';
import { join, dirname, basename, resolve, sep, extname } from 'node:path';
import { fileURLToPath } from 'node:url';
import { homedir } from 'node:os';
import {
  buildPlan,
  applyPlan,
  validateTree,
  resolveMembersFromList,
  buildSyncPlan,
  applySyncPlan,
  getWatchdogRegistryFile,
  readWatchdogRegistry,
  registerWatchdogProject,
  unregisterWatchdogProject,
  ensureMemberRuntimeDirs,
  SUPERVISOR_SLOT_NAMES,
} from './scaffold.mjs';
import { hcLsAsync, hcRunAsync, registerHerdrSnapshotProvider, getSessionsHcMetrics } from './sessions.mjs';
import { engineFromHcAgent, matchCustomShellEngine, extractIdFromArgv, measureSessionStorage, loadEngines, listSubcliClis, canSpawnSubcli, getSubcliSpec, validateEngineEffort } from '../../scripts/engines.mjs';
import { isRoleRotating, buildRotateWriteInstruction } from '../../scripts/rotate.mjs';
import {
  DEFAULT_ROTATE_SETTINGS,
  getRotateSettingsPath,
  readRotateSettings,
  resetRotateSettings,
  writeRotateSettings,
} from '../../scripts/rotate-config.mjs';
import { PTY_SEND_TIMEOUT_MS } from '../../scripts/pty-lock.mjs';
import { parseRoster, isContractClosed, isContractAssignedToSupervisor, validateSubcliRows, SUBCLI_NAME_RE, SUBCLI_RESERVED_NAMES } from '../../scripts/roster.mjs';
// I-235：对账消警与看门狗共用同一份契约结案/多 supervisor 归属判定（真身已下沉 roster.mjs，100% 同源，禁止另写口径）。
import { buildCourierCtx, deliverSystemNow, runCourierTick, recoverInFlight, manualSend, markCopied, EMPTY_GATE, MAIL_STUCK_LEDGER, SERVER_MAIL_HC_TIMEOUT_MS, hcAsyncDefault } from '../../scripts/courier.mjs';
import { readMail, listQueue, MAIL_ID_RE, normalizeNativeId, kickMail, enqueueMail } from '../../scripts/mail.mjs';
import { recallMail } from '../../scripts/mail-admin.mjs';
import { createWsGate, WS_GATE_READONLY_CODE, WS_GATE_READONLY_MESSAGE } from './ws-gate.mjs';
import { parseSessionPreviewIdsParam, readSessionPreviews } from './session-preview.mjs';
import { readLaunchDefaults, validateLaunchDefaultsPayload, writeLaunchDefaults } from './launch-defaults.mjs';
import { forBrowse, forTarget, forSaveFile, allowedRoots } from './allowlist.mjs';
import { readProject } from './project.mjs';
import { rosterMd } from './render.mjs';
import { isTestMode } from '../../scripts/test-guard.mjs';
import { createOvisProxy, checkSameOrigin, parseCookies } from './portal.mjs';
import { createAgyProxy } from './agy-proxy.mjs';
import { createAgentPanelProxy } from './panel-proxy.mjs';
import {
  DEVICE_COOKIE_NAME,
  PW_STEP_COOKIE_NAME,
  WEB_DEVICE_COOKIE_NAME,
  getPasswordStepCookieName,
  isWebAuthScope,
  addWhitelistedDevice,
  buildDeviceCookies,
  buildPasswordStepCookie,
  changePassword,
  clearDeviceCookies,
  clearPasswordStepCookie,
  closePairingToken,
  completeFirstDeviceBootstrapPassword,
  consumePairingToken,
  ensureAuthState,
  generatePairingToken,
  getPairingTokenStatus,
  isFirstDeviceBootstrapAvailable,
  listSafeDevices,
  markFirstDeviceClaimed,
  matchWhitelistedToken,
  revokeWhitelistedDevice,
  signPasswordStepToken,
  verifyCredentials,
  verifyPasswordStepToken,
} from './auth.mjs';
import { runLogGuard } from './log-guard.mjs';
import { inspectSubcliWorktrees } from './subcli-status.mjs';
import { runGlobalScriptOp } from '../../core/l2/ops-runner.mjs';
import { createHerdrClient, resolveHerdrSocketPath } from '../../core/l1/herdr-client.mjs';
import { createEventDrivenCourierBridge, createSnapshotHcAsync } from '../../core/l2/herdr-bridge.mjs';
import { createCoreRpcServer, resolveCoreSocketPath } from '../../core/l3/rpc-server.mjs';
import {
  deleteSchedule,
  listSchedules,
  runScheduleNow,
  schedulesFilePath,
  tickProjectSchedules,
  toggleSchedule,
  upsertSchedule,
} from '../../core/l2/schedules.mjs';
import {
  changeWorkspaceKindAsync,
  computeRosterHash,
  createWorkspaceAsync,
  deleteWorkspaceAsync,
  findActiveSeatByTerminalAsync,
  findActiveSeatsForSnapshotAsync,
  listWorkspacesEnrichedAsync,
  preflightWorkspaceAsync,
  readWorkspacesStore,
  reconcileWorkspacesWithProjectsAsync,
  updateWorkspaceAsync,
} from './workspaces.mjs';

const WEB_ONLY = process.env.CODINGHUB_WEB_ONLY === '1';
const PORT = Number(process.env.INITIALIZER_PORT || process.env.PORTAL_PORT || 7320);
// 监听地址（079 S6）：缺省 0.0.0.0 供本机与局域网；测试实例用 INITIALIZER_HOST=127.0.0.1
const HOST = process.env.INITIALIZER_HOST || '0.0.0.0';
const HERE = dirname(fileURLToPath(import.meta.url));
const SERVER_LOG_PATH = join(HERE, '..', 'logs', 'server.log');
const PKG_VERSION = JSON.parse(readFileSync(join(HERE, '..', 'package.json'), 'utf8')).version || '3.9.0';
const INDEX_HTML = join(HERE, '..', 'web', 'index.html');
const AGENT_ICONS_JS = join(HERE, '..', 'web', 'agent-icons.js');
const I18N_JS = join(HERE, '..', 'web', 'i18n.js');
const PORTAL_HTML = join(HERE, '..', 'web', 'portal.html');
const WATCHDOG_STOP = join(HERE, '..', '..', 'scripts', 'watchdog-stop.mjs');
const WATCHDOG_STOP_TIMEOUT_MS = 15_000;
const TOOLBOX_WATCHDOG = join(HERE, '..', '..', 'scripts', 'watchdog.mjs');
const TOOLBOX_ROTATE = join(HERE, '..', '..', 'scripts', 'rotate.mjs');
const SEAT_ENV_SCRIPT = join(HERE, '..', '..', 'scripts', 'seat-env.mjs');
const SEAT_RUNTIME_SCRIPT = join(HERE, '..', '..', 'scripts', 'seat-runtime.mjs');
const WATCHDOG_INTERVAL_MS = Number(process.env.CODINGHUB_WATCHDOG_INTERVAL_MS || process.env.MULTI_CLI_WATCHDOG_INTERVAL_MS || 5 * 60 * 1000);

/** 解析浏览器静态前端直出目录：无副作用纯函数；无效或被 legacy 开关关闭一律返回 null。 */
export function resolveWebDistDir(env = process.env) {
  if (env?.CODINGHUB_LEGACY_PORTAL === '1') return null;
  const raw = String(env?.CODINGHUB_WEB_DIST_DIR || '').trim();
  if (!raw) return null;
  try {
    if (!statSync(raw).isDirectory()) return null;
    if (!statSync(join(raw, 'index.html')).isFile()) return null;
    return realpathSync(raw);
  } catch {
    return null;
  }
}

/**
 * A-S1（D-060）：解析最终生效的三合一前端目录。
 * 优先级：CODINGHUB_LEGACY_PORTAL=1 → null；显式 CODINGHUB_WEB_DIST_DIR（保持 resolveWebDistDir 语义）→
 * 同部署根 <deployRoot>/web/dist（须含 index.html）。
 */
export function resolveDefaultWebDistDir(env = process.env, deployRoot = resolve(HERE, '..', '..')) {
  if (env?.CODINGHUB_LEGACY_PORTAL === '1') return null;
  const raw = String(env?.CODINGHUB_WEB_DIST_DIR || '').trim();
  if (raw) return resolveWebDistDir(env);
  if (env?.CODINGHUB_WEB_ONLY === '1') return null;
  const candidate = join(deployRoot, 'web', 'dist');
  try {
    if (!statSync(candidate).isDirectory()) return null;
    if (!statSync(join(candidate, 'index.html')).isFile()) return null;
    return realpathSync(candidate);
  } catch {
    return null;
  }
}

const WEB_DIST_ROOT = resolveDefaultWebDistDir();

const WEB_DIST_MIME_TYPES = {
  '.html': 'text/html; charset=utf-8',
  '.js': 'application/javascript; charset=utf-8',
  '.mjs': 'application/javascript; charset=utf-8',
  '.css': 'text/css; charset=utf-8',
  '.svg': 'image/svg+xml',
  '.png': 'image/png',
  '.ico': 'image/x-icon',
  '.json': 'application/json; charset=utf-8',
  '.webmanifest': 'application/manifest+json; charset=utf-8',
  '.woff2': 'font/woff2',
  '.woff': 'font/woff',
  '.ttf': 'font/ttf',
  '.map': 'application/json; charset=utf-8',
  '.txt': 'text/plain; charset=utf-8',
};

/** 浏览器静态前端直出：命中 distRoot 内真实普通文件返回 true 并已写响应；未命中返回 false 交后续路由。 */
export function tryServeWebDistStatic(distRoot, req, res, pathname) {
  if (req.method !== 'GET' && req.method !== 'HEAD') return false;
  const path = String(pathname ?? '');
  if (
    path.startsWith('/_')
    || path.startsWith('/api/')
    || path === '/ws'
    || path.startsWith('/ws/')
    || path === '/sw.js'
  ) return false;
  const rawPath = String(req.url || '/').split('?')[0] || '/';
  let decodedRaw;
  let decodedPath;
  try {
    decodedRaw = decodeURIComponent(rawPath);
    decodedPath = decodeURIComponent(path);
  } catch {
    res.writeHead(400, { 'Content-Type': 'text/plain; charset=utf-8', 'Cache-Control': 'no-store' });
    res.end('Bad Request');
    return true;
  }
  const hasTraversal = (value) => value.includes('\0') || value.includes('\\') || value.split('/').includes('..');
  if (hasTraversal(rawPath) || hasTraversal(decodedRaw) || hasTraversal(path) || hasTraversal(decodedPath)) {
    res.writeHead(403, { 'Content-Type': 'text/plain; charset=utf-8', 'Cache-Control': 'no-store' });
    res.end('Forbidden');
    return true;
  }
  let rel;
  if (decodedPath === '/') {
    rel = 'index.html';
  } else {
    rel = decodedPath.replace(/^\/+/, '');
    if (!rel) return false;
  }
  const candidate = resolve(distRoot, rel);
  if (!candidate.startsWith(distRoot + sep)) {
    res.writeHead(403, { 'Content-Type': 'text/plain; charset=utf-8', 'Cache-Control': 'no-store' });
    res.end('Forbidden');
    return true;
  }
  if (!existsSync(candidate)) return false;
  let real;
  try {
    real = realpathSync(candidate);
  } catch {
    return false;
  }
  if (!real.startsWith(distRoot + sep)) {
    res.writeHead(403, { 'Content-Type': 'text/plain; charset=utf-8', 'Cache-Control': 'no-store' });
    res.end('Forbidden');
    return true;
  }
  let isFile = false;
  try {
    isFile = statSync(real).isFile();
  } catch {
    return false;
  }
  if (!isFile) return false;
  const ext = extname(real).toLowerCase();
  const contentType = WEB_DIST_MIME_TYPES[ext] || 'application/octet-stream';
  let cacheControl = 'public, max-age=3600';
  if (ext === '.html') cacheControl = 'no-cache';
  else if (decodedPath.startsWith('/assets/')) cacheControl = 'public, max-age=31536000, immutable';
  const body = readFileSync(real);
  res.writeHead(200, {
    'Content-Type': contentType,
    'Cache-Control': cacheControl,
    'Content-Length': body.length,
  });
  res.end(req.method === 'HEAD' ? undefined : body);
  return true;
}

// ---------- 阶段 098（T449）：席位环境定时巡查 / 面板实例操作触发 ----------
const SEAT_ENV_AUDIT_DEFAULT_INTERVAL_MS = 10 * 60 * 1000;
const SEAT_ENV_AUDIT_MIN_INTERVAL_MS = 5_000;
const PANEL_SEAT_ENV_TRIGGER_RE = /^\/_panel\/api\/v1\/instances\/(?:resume|[^/]+\/(?:restart|switch-profile))$/;
const PANEL_SEAT_ENV_SYNC_DELAY_MS = 1_500;
let seatEnvAuditTimer = null;
let seatEnvAuditRunning = false;
let panelSeatEnvSyncTimer = null;

function noListenRequested(env = process.env) {
  return (env.CODINGHUB_NO_LISTEN ?? env.MULTI_CLI_NO_LISTEN) === '1';
}

/**
 * 解析独立席位环境巡查周期：缺省 600_000ms；`0` 关闭；非法值回落缺省；其余下限 5000ms。
 * 支持 `CODINGHUB_SEAT_ENV_AUDIT_INTERVAL_MS` 覆盖（纯函数，供单测零副作用 import）。
 */
export function resolveSeatEnvAuditIntervalMs(env = process.env) {
  const raw = env?.CODINGHUB_SEAT_ENV_AUDIT_INTERVAL_MS;
  if (raw === undefined || raw === null || String(raw).trim() === '') return SEAT_ENV_AUDIT_DEFAULT_INTERVAL_MS;
  const n = Number(String(raw).trim());
  if (!Number.isFinite(n) || n < 0) return SEAT_ENV_AUDIT_DEFAULT_INTERVAL_MS;
  if (n === 0) return 0;
  return Math.max(SEAT_ENV_AUDIT_MIN_INTERVAL_MS, Math.floor(n));
}

/** 面板实例操作触发路径：仅 POST 的 resume / <id>/restart / <id>/switch-profile；`/launch` 与 GET 绝不命中。 */
export function isPanelSeatEnvTriggerPath(method, pathname) {
  if (String(method ?? '').toUpperCase() !== 'POST') return false;
  return PANEL_SEAT_ENV_TRIGGER_RE.test(String(pathname ?? ''));
}

/**
 * 异步运行 codinghub 席位环境脚本（scripts/seat-env.mjs）：以子进程执行并收集输出，
 * 超时先发终止信号、宽限期后升级强杀；绝不在门户进程内同步探测终端，避免阻塞事件循环。
 * 测试态或设置了 HC_BIN 时由调用层安全跳过；本函数对环境参数同样做跳过判定。
 * 返回 Promise，恒不抛错：{ ok, skipped, exitCode, code, signal, timedOut, stdout, stderr, error? }。
 */
function runSeatEnvScriptAsync(scriptArguments, options = {}) {
  const environment = options.env ?? options.environment ?? process.env;
  const spawnImplementation = options.spawnImpl ?? options.spawnImplementation ?? spawn;
  const scriptPath = options.scriptPath ?? SEAT_ENV_SCRIPT;
  const timeoutMilliseconds = Math.max(1, Number(options.timeoutMs ?? options.timeoutMilliseconds ?? 180_000) || 180_000);
  const killGraceMilliseconds = Math.max(1, Number(options.killGraceMs ?? options.killGraceMilliseconds ?? 5_000) || 5_000);
  return new Promise((resolvePromise) => {
    let settled = false;
    let timedOut = false;
    let collectedStdout = '';
    let collectedStderr = '';
    let timeoutHandle = null;
    let killHandle = null;
    const finish = (result) => {
      if (settled) return;
      settled = true;
      if (timeoutHandle) clearTimeout(timeoutHandle);
      if (killHandle) clearTimeout(killHandle);
      resolvePromise(result);
    };
    let childProcess;
    try {
      childProcess = spawnImplementation(process.execPath, [scriptPath, ...scriptArguments], {
        env: environment,
        stdio: ['ignore', 'pipe', 'pipe'],
      });
    } catch (spawnError) {
      finish({
        ok: false, skipped: false, changed: false, count: 0,
        exitCode: -1, code: -1, signal: null, timedOut: false,
        stdout: '', stderr: '', error: String(spawnError?.message ?? spawnError),
      });
      return;
    }
    try {
      childProcess.stdout?.on('data', (chunk) => {
        if (collectedStdout.length < 16_384) collectedStdout += chunk.toString();
      });
      childProcess.stderr?.on('data', (chunk) => {
        if (collectedStderr.length < 16_384) collectedStderr += chunk.toString();
      });
    } catch { /* 无标准输出管道的注入实现按空输出收口 */ }
    childProcess.on?.('error', (spawnError) => finish({
      ok: false, skipped: false, changed: false, count: 0,
      exitCode: -1, code: -1, signal: null, timedOut,
      stdout: collectedStdout.trim(), stderr: collectedStderr.trim(),
      error: String(spawnError?.message ?? spawnError),
    }));
    childProcess.on?.('close', (exitCode, signal) => finish({
      ok: !timedOut && exitCode === 0, skipped: false, changed: false, count: 0,
      exitCode: exitCode ?? -1, code: exitCode ?? -1, signal: signal ?? null, timedOut,
      stdout: collectedStdout.trim(), stderr: collectedStderr.trim(),
      ...(timedOut ? { error: 'timeout' } : {}),
    }));
    timeoutHandle = setTimeout(() => {
      timedOut = true;
      try { childProcess.kill?.('SIGTERM'); } catch { /* 子进程已退出 */ }
      killHandle = setTimeout(() => {
        try { childProcess.kill?.('SIGKILL'); } catch { /* 子进程已退出 */ }
        finish({
          ok: false, skipped: false, changed: false, count: 0,
          exitCode: -1, code: -1, signal: 'SIGKILL', timedOut: true,
          stdout: collectedStdout.trim(), stderr: collectedStderr.trim(), error: 'timeout',
        });
      }, killGraceMilliseconds);
      killHandle.unref?.();
    }, timeoutMilliseconds);
    timeoutHandle.unref?.();
  });
}

/**
 * 异步刷新单个项目的席位环境（替代门户进程内同步调用）：子进程运行 seat-env.mjs --project-root。
 * options 支持 env / spawnImpl / scriptPath / timeoutMs 注入（沿用本文件既有助手签名习惯）。
 */
export function syncProjectSeatEnvAsync(projectRoot, options = {}) {
  const environment = options.env ?? options.environment ?? process.env;
  const targetProjectRoot = String(projectRoot ?? '').trim();
  if (!targetProjectRoot) {
    return Promise.resolve({ ok: false, skipped: true, changed: false, count: 0, error: 'missing_project_root' });
  }
  if (isTestMode(environment) || String(environment?.HC_BIN ?? '').trim() !== '') {
    return Promise.resolve({ ok: false, skipped: true, changed: false, count: 0, error: 'test_mode_or_hc_bin' });
  }
  return runSeatEnvScriptAsync(['--project-root', targetProjectRoot], options);
}

/** 异步刷新全部在册项目的席位环境：子进程运行 seat-env.mjs --all（定时巡查默认通道）。 */
export function syncAllActiveProjectsSeatEnvAsync(options = {}) {
  const environment = options.env ?? options.environment ?? process.env;
  if (isTestMode(environment) || String(environment?.HC_BIN ?? '').trim() !== '') {
    return Promise.resolve({ ok: false, skipped: true, changed: false, count: 0, error: 'test_mode_or_hc_bin' });
  }
  return runSeatEnvScriptAsync(['--all'], options);
}

/**
 * 面板实例操作成功后短延迟（1500ms）合并触发一轮全项目席位环境同步；测试态 / NO_LISTEN 直接跳过，
 * 定时器 `.unref?.()` 且 `syncFn` 异常静默——绝不拖住或影响代理响应。
 */
export function scheduleSeatEnvSyncAfterPanelAction({
  env = process.env,
  delayMs = PANEL_SEAT_ENV_SYNC_DELAY_MS,
  syncFn = syncAllActiveProjectsSeatEnvAsync,
} = {}) {
  if (noListenRequested(env) || isTestMode(env)) return null;
  if (panelSeatEnvSyncTimer) return panelSeatEnvSyncTimer;
  const delay = Number.isFinite(Number(delayMs)) ? Math.max(0, Number(delayMs)) : PANEL_SEAT_ENV_SYNC_DELAY_MS;
  panelSeatEnvSyncTimer = setTimeout(() => {
    panelSeatEnvSyncTimer = null;
    try {
      const syncResult = syncFn();
      if (syncResult && typeof syncResult.then === 'function') syncResult.catch(() => { /* 探测失败不影响服务 */ });
    } catch { /* 探测失败不影响服务 */ }
  }, delay);
  panelSeatEnvSyncTimer.unref?.();
  return panelSeatEnvSyncTimer;
}

/**
 * 独立 10 分钟席位环境巡查：仅在 `server.listen` 回调内挂载（NO_LISTEN=1 / EADDRINUSE 重复实例绝不启动）；
 * 周期由 `CODINGHUB_SEAT_ENV_AUDIT_INTERVAL_MS` 控制（`0` 关闭，下限 5000ms），定时器 `.unref?.()`。
 * 返回定时器句柄（关闭/已挂载/测试态时为 null），供 shutdown 清理。
 */
export function setupSeatEnvAuditScheduler({
  env = process.env,
  intervalMs = resolveSeatEnvAuditIntervalMs(env),
  syncFn = syncAllActiveProjectsSeatEnvAsync,
} = {}) {
  if (noListenRequested(env) || isTestMode(env)) return null;
  if (!Number.isFinite(intervalMs) || intervalMs <= 0) return null;
  if (seatEnvAuditTimer && seatEnvAuditTimer._destroyed !== true) return seatEnvAuditTimer;
  seatEnvAuditTimer = null;
  seatEnvAuditTimer = setInterval(() => {
    if (seatEnvAuditRunning) return; // 防重入：上一轮探测未结束时跳过本轮
    seatEnvAuditRunning = true;
    try {
      const syncResult = syncFn();
      if (syncResult && typeof syncResult.then === 'function') {
        syncResult.catch(() => { /* 探测失败不影响服务 */ }).finally(() => { seatEnvAuditRunning = false; });
      } else {
        seatEnvAuditRunning = false;
      }
    } catch { seatEnvAuditRunning = false; /* 探测失败不影响服务 */ }
  }, intervalMs);
  seatEnvAuditTimer.unref?.();
  return seatEnvAuditTimer;
}

// ---------- 阶段 138（T585 / I-297）：席位运行时只读轮询调度 ----------
const SEAT_RUNTIME_DEFAULT_INTERVAL_MS = 10 * 60 * 1000;
const SEAT_RUNTIME_MIN_INTERVAL_MS = 5_000;
let seatRuntimeTimer = null;
let seatRuntimeRunning = false;

/**
 * 解析席位运行时轮询周期：缺省 600_000ms；`0` 关闭；非法值回落缺省；其余下限 5000ms。
 * 支持 `CODINGHUB_SEAT_RUNTIME_INTERVAL_MS` 覆盖（纯函数，供单测零副作用 import）。
 */
export function resolveSeatRuntimeIntervalMs(env = process.env) {
  const raw = env?.CODINGHUB_SEAT_RUNTIME_INTERVAL_MS;
  if (raw === undefined || raw === null || String(raw).trim() === '') return SEAT_RUNTIME_DEFAULT_INTERVAL_MS;
  const n = Number(String(raw).trim());
  if (!Number.isFinite(n) || n < 0) return SEAT_RUNTIME_DEFAULT_INTERVAL_MS;
  if (n === 0) return 0;
  return Math.max(SEAT_RUNTIME_MIN_INTERVAL_MS, Math.floor(n));
}

/** 异步刷新全部在册项目的席位运行时：子进程运行 seat-runtime.mjs --all（定时轮询通道）。 */
export function syncAllProjectsSeatRuntimeAsync(options = {}) {
  const environment = options.env ?? options.environment ?? process.env;
  if (isTestMode(environment) || String(environment?.HC_BIN ?? '').trim() !== '') {
    return Promise.resolve({ ok: false, skipped: true, changed: false, count: 0, error: 'test_mode_or_hc_bin' });
  }
  return runSeatEnvScriptAsync(['--all'], { ...options, scriptPath: SEAT_RUNTIME_SCRIPT });
}

/**
 * 独立 10 分钟席位运行时轮询：仅在 `server.listen` 回调内挂载（NO_LISTEN=1 / EADDRINUSE 重复实例绝不启动）；
 * 7318 的 WEB_ONLY 进程（`CODINGHUB_WEB_ONLY=1`）不启动；周期由 `CODINGHUB_SEAT_RUNTIME_INTERVAL_MS`
 * 控制（`0` 关闭，下限 5000ms），定时器 `.unref?.()`，上一轮未结束时跳过本轮（防重入）。
 * 返回定时器句柄（关闭/已挂载/测试态/WEB_ONLY 时为 null 或既有句柄），供 shutdown 清理。
 */
export function setupSeatRuntimeScheduler({
  env = process.env,
  intervalMs = resolveSeatRuntimeIntervalMs(env),
  syncFn = syncAllProjectsSeatRuntimeAsync,
} = {}) {
  if (noListenRequested(env) || isTestMode(env)) return null;
  if (String(env?.CODINGHUB_WEB_ONLY ?? '').trim() === '1') return null;
  if (!Number.isFinite(intervalMs) || intervalMs <= 0) return null;
  if (seatRuntimeTimer && seatRuntimeTimer._destroyed !== true) return seatRuntimeTimer;
  seatRuntimeTimer = null;
  seatRuntimeTimer = setInterval(() => {
    if (seatRuntimeRunning) return; // 防重入：上一轮探测未结束时跳过本轮
    seatRuntimeRunning = true;
    try {
      const syncResult = syncFn();
      if (syncResult && typeof syncResult.then === 'function') {
        syncResult.catch(() => { /* 探测失败不影响服务 */ }).finally(() => { seatRuntimeRunning = false; });
      } else {
        seatRuntimeRunning = false;
      }
    } catch { seatRuntimeRunning = false; /* 探测失败不影响服务 */ }
  }, intervalMs);
  seatRuntimeTimer.unref?.();
  return seatRuntimeTimer;
}

/** shutdown 清理：停席位运行时轮询定时器（幂等）。 */
export function stopSeatRuntimeScheduler() {
  if (seatRuntimeTimer) {
    clearInterval(seatRuntimeTimer);
    seatRuntimeTimer = null;
  }
  seatRuntimeRunning = false;
}

/** shutdown 清理：停巡查与面板触发合并定时器（幂等）。 */
function stopSeatEnvSchedulers() {
  if (seatEnvAuditTimer) {
    clearInterval(seatEnvAuditTimer);
    seatEnvAuditTimer = null;
  }
  if (panelSeatEnvSyncTimer) {
    clearTimeout(panelSeatEnvSyncTimer);
    panelSeatEnvSyncTimer = null;
  }
  seatEnvAuditRunning = false;
  stopSeatRuntimeScheduler();
}
const expandHome = (p) => (p === '~' || p.startsWith('~/') ? join(homedir(), p.slice(1)) : p);

/**
 * 084 S2（I-158 / D2）：异步拉起 watchdog-stop（有界超时 15s；超时先 SIGTERM 再 SIGKILL 兜底），
 * 绝不使用同步外部命令阻塞事件循环。返回 { ok, code, signal, timedOut, error? }（调用方按原语义忽略失败）。
 * scriptPath / timeoutMs / killGraceMs / spawnImpl 仅测试注入用，生产沿用默认值。
 */
export function stopWatchdogProjectAsync(
  projectDir,
  { scriptPath = WATCHDOG_STOP, timeoutMs = WATCHDOG_STOP_TIMEOUT_MS, killGraceMs = 2_000, spawnImpl = spawn } = {},
) {
  return new Promise((resolve) => {
    let settled = false;
    let timedOut = false;
    let timeoutHandle = null;
    let killHandle = null;
    const finish = (result) => {
      if (settled) return;
      settled = true;
      if (timeoutHandle) clearTimeout(timeoutHandle);
      if (killHandle) clearTimeout(killHandle);
      resolve(result);
    };
    let child;
    try {
      child = spawnImpl(process.execPath, [scriptPath, '--project-root', projectDir], { stdio: 'ignore' });
    } catch (e) {
      finish({ ok: false, timedOut: false, error: e?.message ?? String(e) });
      return;
    }
    child.on('error', (e) => finish({ ok: false, timedOut, error: e?.message ?? String(e) }));
    child.on('close', (code, signal) => finish({ ok: !timedOut && code === 0, code, signal, timedOut }));
    timeoutHandle = setTimeout(() => {
      timedOut = true;
      try { child.kill('SIGTERM'); } catch { /* 已退 */ }
      killHandle = setTimeout(() => {
        try { child.kill('SIGKILL'); } catch { /* 已退 */ }
        finish({ ok: false, timedOut: true, error: 'timeout' });
      }, Math.max(1, killGraceMs));
      killHandle.unref?.();
    }, Math.max(1, timeoutMs));
    timeoutHandle.unref?.();
  });
}

/** readBody 默认上限：环境变量 CODINGHUB_MAX_BODY_BYTES 指定合法非负整数时优先，否则 1 MiB（供单测收紧阈值）。 */
function defaultReadBodyMaxBytes() {
  const raw = process.env.CODINGHUB_MAX_BODY_BYTES;
  if (raw !== undefined && /^\d+$/.test(String(raw).trim())) {
    const n = Number(String(raw).trim());
    if (Number.isSafeInteger(n) && n >= 0) return n;
  }
  return 1024 * 1024;
}

/** 请求体超过上限时抛出的统一错误（statusCode 413 / code payload_too_large），调用方据此回 413 而非 400。 */
function payloadTooLargeError() {
  const err = new Error('请求体超过大小限制');
  err.statusCode = 413;
  err.code = 'payload_too_large';
  return err;
}

/**
 * 读取并解析 JSON 请求体：按 Buffer 累加字节长度，超过 maxBytes（默认 1024 * 1024，
 * 或 CODINGHUB_MAX_BODY_BYTES）立即停止累计并抛出 413 错误；真实请求流超限后 resume 排空残流，
 * 保证 413 响应能完整送达客户端。无 `.on` 的异步迭代假请求回落 for-await 路径，超限直接抛错。
 */
export async function readBody(req, maxBytes = defaultReadBodyMaxBytes()) {
  const limit = (typeof maxBytes === 'number' && Number.isFinite(maxBytes) && maxBytes >= 0)
    ? Math.floor(maxBytes)
    : defaultReadBodyMaxBytes();
  if (req && typeof req.on === 'function') {
    return await new Promise((resolve, reject) => {
      const chunks = [];
      let total = 0;
      let settled = false;
      const cleanup = () => {
        try { req.removeListener?.('data', onData); } catch { /* ignore */ }
        try { req.removeListener?.('end', onEnd); } catch { /* ignore */ }
        try { req.removeListener?.('error', onError); } catch { /* ignore */ }
        try { req.removeListener?.('aborted', onAbort); } catch { /* ignore */ }
      };
      const onData = (chunk) => {
        if (settled) return;
        const buf = Buffer.isBuffer(chunk) ? chunk : Buffer.from(String(chunk ?? ''), 'utf8');
        total += buf.length;
        if (total > limit) {
          settled = true;
          cleanup();
          try { req.resume?.(); } catch { /* ignore */ }
          reject(payloadTooLargeError());
          return;
        }
        chunks.push(buf);
      };
      const onEnd = () => {
        if (settled) return;
        settled = true;
        cleanup();
        const text = Buffer.concat(chunks).toString('utf8');
        try {
          resolve(text ? JSON.parse(text) : {});
        } catch (e) {
          reject(e);
        }
      };
      const onError = (e) => {
        if (settled) return;
        settled = true;
        cleanup();
        reject(e);
      };
      const onAbort = () => {
        if (settled) return;
        settled = true;
        cleanup();
        reject(new Error('request aborted'));
      };
      req.on('data', onData);
      req.on('end', onEnd);
      req.on('error', onError);
      req.on('aborted', onAbort);
    });
  }
  const chunks = [];
  let total = 0;
  for await (const chunk of req) {
    const buf = Buffer.isBuffer(chunk) ? chunk : Buffer.from(String(chunk ?? ''), 'utf8');
    total += buf.length;
    if (total > limit) throw payloadTooLargeError();
    chunks.push(buf);
  }
  const text = Buffer.concat(chunks).toString('utf8');
  return text ? JSON.parse(text) : {};
}

/**
 * 成员 status 合法性：允许空值（undefined/null/''/纯空白）与既有状态符号
 * （🟢🟡🔴⏸⚪✅❌🟠🔵🟣●○— 及 '⏸ 暂停'、'🟢闲' 这类符号+短后缀、pause/paused/hold 关键词）；
 * 拒绝含换行/`|`、非字符串、或无符号任意长串注入（总长上限 16 码点）。
 */
function isValidMemberStatus(status) {
  if (status === undefined || status === null || status === '') return true;
  if (typeof status !== 'string') return false;
  if (/[\r\n|]/.test(status)) return false;
  const trimmed = status.trim();
  if (!trimmed) return true;
  if ([...trimmed].length > 16) return false;
  if (trimmed === '-') return true;
  if (/^(?:pause|paused|hold)$/i.test(trimmed)) return true;
  return /^(?:🟢|🟡|🔴|🟠|🔵|🟣|⚪|⚫|✅|❌|⏸|●|○|—)\uFE0F?(?:\s*(?:[\p{L}\p{N}_][\p{L}\p{N}_\-·：: ]{0,14}))?$/u.test(trimmed);
}

/**
 * /api/save 的 worktree 钩子换行校验：递归检查 subcliConfig 内与顶层同名字段
 * （worktreeSeed/worktreeSetup/worktreeTeardown 及下划线别名）中任意字符串是否含 \r 或 \n，
 * 命中返回字段名（供回 400），未命中返回 null。合法 null/undefined/数组种子对象放行。
 */
function findNewlineInWorktreeHooks(body) {
  const hookKeys = ['worktreeSeed', 'worktreeSetup', 'worktreeTeardown', 'worktree_seed', 'worktree_setup', 'worktree_teardown'];
  const sources = [];
  if (body && typeof body === 'object' && !Array.isArray(body)) sources.push(body);
  if (body?.subcliConfig && typeof body.subcliConfig === 'object' && !Array.isArray(body.subcliConfig)) sources.push(body.subcliConfig);
  const hasNewline = (value) => {
    if (typeof value === 'string') return /[\r\n]/.test(value);
    if (Array.isArray(value)) return value.some(hasNewline);
    if (value && typeof value === 'object') return Object.values(value).some(hasNewline);
    return false;
  };
  for (const src of sources) {
    for (const key of hookKeys) {
      if (Object.prototype.hasOwnProperty.call(src, key) && hasNewline(src[key])) return key;
    }
  }
  return null;
}

/**
 * /api/save 的 worktreeSeed 严格校验：顶层与 body.subcliConfig（若为普通对象）中的
 * worktreeSeed / worktree_seed 两键若存在且值不为 undefined，必须与 roster 现有格式一致
 * （数组，元素为含合法 mode/path 的普通对象）；不合法返回错误消息字符串，合法返回 null。
 * 本函数纯校验、绝不改写 body：仅传合法 worktree_seed 而未传 worktreeSeed 时不污染、不覆盖原值。
 */
export function validateWorktreeSeedPayload(body) {
  const sources = [];
  if (body && typeof body === 'object' && !Array.isArray(body)) sources.push(body);
  if (body?.subcliConfig && typeof body.subcliConfig === 'object' && !Array.isArray(body.subcliConfig)) sources.push(body.subcliConfig);
  for (const src of sources) {
    for (const key of ['worktreeSeed', 'worktree_seed']) {
      if (!Object.prototype.hasOwnProperty.call(src, key)) continue;
      const val = src[key];
      if (val === undefined) continue;
      if (!Array.isArray(val)) return `${key} 必须为数组（每项形如 { mode: 'link'|'copy', path: '...' }）`;
      for (let i = 0; i < val.length; i += 1) {
        const item = val[i];
        if (!item || typeof item !== 'object' || Array.isArray(item) || Object.keys(item).length === 0) {
          return `${key}[${i}] 必须为非空对象（每项形如 { mode: 'link'|'copy', path: '...' }）`;
        }
        if (item.mode !== 'link' && item.mode !== 'copy') return `${key}[${i}].mode 必须为 'link' 或 'copy'`;
        if (typeof item.path !== 'string' || item.path.trim().length === 0) return `${key}[${i}].path 必须为非空字符串`;
        if (item.path.includes('[object Object]') || /[\r\n]/.test(item.path) || item.path.includes('·')) {
          return `${key}[${i}].path 包含非法字符`;
        }
      }
    }
  }
  return null;
}

/** 校验 save 的成员表：显式 S=恰一个 agent；统一架构=恰 1 位 leader + 0–3 位 supervisor + 0–1 位 verifier；禁止同终端多角色。 */
export function validateMembers(mode, members) {
  if (!Array.isArray(members) || members.length === 0) return 'members 不能为空';
  const positions = members.map((m) => m.position || m.role);
  const names = members.map((m) => m.name || m.role);
  if (String(mode).toUpperCase() === 'S') {
    const allowed = ['agent'];
    for (const p of positions) if (!allowed.includes(p)) return `${mode} 模式不支持角色 ${p}`;
    if (new Set(names).size !== names.length) return '角色名不能重复';
    if (!positions.includes('agent')) return `${mode} 模式必须包含角色 agent`;
  } else {
    const allowed = ['leader', 'supervisor', 'verifier'];
    for (const p of positions) if (!allowed.includes(p)) return `统一项目不支持角色 ${p}`;
    const leaderIdx = positions.map((p, i) => (p === 'leader' ? i : -1)).filter((i) => i >= 0);
    if (leaderIdx.length !== 1) return '统一项目必须包含恰 1 位 leader';
    if (names[leaderIdx[0]] !== 'leader') return 'leader 席位的名字必须为 leader';
    const supervisorIdx = positions.map((p, i) => (p === 'supervisor' ? i : -1)).filter((i) => i >= 0);
    if (supervisorIdx.length > SUPERVISOR_SLOT_NAMES.length) {
      return 'supervisor 最多 3 位（超过 3 位建议引入独立架构师角色）';
    }
    const seenSupervisorNames = new Set();
    for (const i of supervisorIdx) {
      const name = names[i];
      if (!SUPERVISOR_SLOT_NAMES.includes(name)) {
        return `supervisor 席位名必须为 ${SUPERVISOR_SLOT_NAMES.join(' / ')} 之一`;
      }
      if (seenSupervisorNames.has(name)) return `supervisor 席位名不能重复：${name}`;
      seenSupervisorNames.add(name);
    }
    const verifierIdx = positions.map((p, i) => (p === 'verifier' ? i : -1)).filter((i) => i >= 0);
    if (verifierIdx.length > 1) return 'verifier 最多 1 位';
    for (const i of verifierIdx) {
      if (names[i] !== 'verifier') return 'verifier 席位的名字必须为 verifier';
    }
  }
  const seenTerms = new Map();
  for (let i = 0; i < members.length; i += 1) {
    const m = members[i];
    const mName = names[i];
    if (!isValidMemberStatus(m?.status)) return `角色 ${mName} 的 status 不合法`;
    if (!m.hcTerm || m.hcTerm === '—') return `角色 ${mName} 缺 hc 终端名`;
    if (seenTerms.has(m.hcTerm)) return `角色 ${seenTerms.get(m.hcTerm)} 与 ${mName} 不能绑定同一 hc 终端 "${m.hcTerm}"`;
    seenTerms.set(m.hcTerm, mName);
  }
  return null;
}

/** subcli 能力清单 + 席位引擎清单（I-215：/api/sessions 与 /api/project 同源下发，前端零写死）。 */
export function buildSubcliCapabilitiesPayload() {
  const engines = loadEngines().engines || {};
  const subcliCapabilities = {};
  for (const id of Object.keys(engines)) {
    const spec = getSubcliSpec(id);
    subcliCapabilities[id] = {
      id,
      canSpawn: canSpawnSubcli(id),
      canBeSubcli: Boolean(spec?.canBeSubcli === true),
      efforts: Array.isArray(spec?.efforts) ? [...spec.efforts] : null,
    };
  }
  return { subcliCapabilities, subcliClis: listSubcliClis(), seatEngines: seatEngines() };
}

/** roster 表格单元格安全化：render.mjs 以 `|` 分隔列，任何单元格内不得出现 `|` 或换行。 */
function sanitizeTableNote(text) {
  return String(text ?? '').replace(/\|/g, '／').replace(/[\r\n]+/g, ' ').trim();
}

/** 去掉上次保存时追写的「（已停用：…）」尾巴，避免反复保存时备注无限增长。 */
function stripPreviousDisableNote(note) {
  return String(note ?? '').replace(/（已停用：[^（）]*）\s*$/u, '').trim();
}

/**
 * I-194 保存侧（088 S18 / D6 + C159）：**只有**「因环境变化而失效」的行才自动停用——即该行全部错误都是
 * `父级 "X" 的引擎 "Y" 不允许派发 subcli（canSpawn=false）`（D6 原文：「某成员换引擎后若其 subcli 行变为不合法（如父级 canSpawn=false）」）。
 * 其它一切错误（名字非法 / 保留名 / 重名、行不是对象、字段含 `|` 或换行、CLI 不能做 subcli、模型或档位不合法）
 * 都属于用户输入错误，仍整表 400 让用户改正——不替用户静默保存坏行。
 */
const ENGINE_CAPABILITY_ERROR = /^subcli\[\d+\]: 父级 "[^"]*" 的引擎 "[^"]*" 不允许派发 subcli（canSpawn=false）$/u;

/**
 * 把因父级引擎能力而失效的 subcli 行置为停用（`status = '⏸'`、备注追写原因）。
 * 返回 `{ rows, warnings, blocked }`：`blocked` 非空 ⇒ 存在停用也消不掉的问题，调用方应整表 400。
 */
function disableInvalidSubcliRows(rows, rowReports) {
  const out = rows.map((row) => (row && typeof row === 'object' ? { ...row } : row));
  const warnings = [];
  const blocked = [];
  for (const rep of Array.isArray(rowReports) ? rowReports : []) {
    if (!rep || rep.ok) continue;
    const errors = rep.errors || [];
    const row = out[rep.index];
    const disableable = Array.isArray(row) === false && row && typeof row === 'object'
      && errors.length > 0 && errors.every((e) => ENGINE_CAPABILITY_ERROR.test(String(e)));
    if (!disableable) {
      blocked.push(...errors);
      continue;
    }
    const reason = sanitizeTableNote(errors.join('；')) || '配置不合法';
    const prevNote = stripPreviousDisableNote(row.note);
    row.status = '⏸';
    row.note = sanitizeTableNote(prevNote ? `${prevNote}（已停用：${reason}）` : `（已停用：${reason}）`);
    warnings.push(`subcli${rep.index} ${String(row.name || '(无名)')}（父级 ${String(row.parentName || '—')}）已停用：${reason}`);
  }
  return { rows: out, warnings, blocked };
}

function normalizeSubclisForSave(rawSubclis, resolvedMembers) {
  if (!Array.isArray(rawSubclis)) return rawSubclis;
  const memberByName = new Map(resolvedMembers.map((m) => [m.name || m.role, m]));
  const usedNames = new Set([...memberByName.keys(), ...SUBCLI_RESERVED_NAMES]);
  for (const row of rawSubclis) {
    if (row && typeof row === 'object' && typeof row.name === 'string') {
      const trimmed = row.name.trim();
      if (trimmed && !/[|\r\n]/.test(row.name)) usedNames.add(trimmed);
    }
  }
  let autoIdx = 1;
  const nextAutoName = () => {
    while (usedNames.has(`subcli${autoIdx}`) || !SUBCLI_NAME_RE.test(`subcli${autoIdx}`)) {
      autoIdx += 1;
    }
    const n = `subcli${autoIdx}`;
    usedNames.add(n);
    autoIdx += 1;
    return n;
  };
  return rawSubclis.map((row) => {
    if (!row || typeof row !== 'object') return row;
    const rawName = row.name === undefined || row.name === null ? '' : row.name;
    const needsAutoName = typeof rawName === 'string' && rawName.trim() === '' && !/[|\r\n]/.test(rawName);
    const name = needsAutoName ? nextAutoName() : rawName;
    const parentKey = typeof row.parentName === 'string' ? row.parentName.trim() : '';
    const parent = memberByName.get(parentKey);
    const parentTerm = parent ? (parent.hcTerm || '—') : '';
    const rawStatus = row.status;
    const status = (
      rawStatus === undefined ||
      rawStatus === null ||
      (typeof rawStatus === 'string' && rawStatus.trim() === '' && !/[|\r\n]/.test(rawStatus))
    ) ? '🟢' : rawStatus;
    const note = (row.note === undefined || row.note === null) ? '' : row.note;
    return {
      ...row,
      name,
      parentName: row.parentName === undefined || row.parentName === null ? '' : row.parentName,
      parentTerm,
      cli: row.cli === undefined || row.cli === null ? '' : row.cli,
      model: row.model === undefined || row.model === null ? '' : row.model,
      effort: row.effort === undefined || row.effort === null ? '' : row.effort,
      status,
      note,
    };
  });
}

/** 将文件备份到目标仓外的用户缓存目录（保留最新 10 份；I-013 / G-009 ③）。 */
export function backupRosterFile(projectRoot, filePath, prefix = 'roster.md.bak-') {
  const slug = (basename(projectRoot).replace(/[^A-Za-z0-9._-]/g, '_') || 'project').slice(0, 40);
  const hash8 = createHash('sha1').update(projectRoot).digest('hex').slice(0, 8);
  const backupBase = process.env.CODINGHUB_BACKUP_DIR || process.env.MULTI_CLI_BACKUP_DIR || join(homedir(), '.cache', 'codinghub', 'backups');
  const backupDir = join(backupBase, `${slug}-${hash8}`);
  mkdirSync(backupDir, { recursive: true });
  const ts = new Date().toISOString().replace(/[:.]/g, '-');
  const dst = join(backupDir, `${prefix}${ts}`);
  copyFileSync(filePath, dst);
  try {
    const olds = readdirSync(backupDir).filter((f) => f.startsWith(prefix)).sort().reverse();
    for (const f of olds.slice(10)) unlinkSync(join(backupDir, f));
  } catch { /* 清理旧备份失败不阻塞保存 */ }
  return dst;
}

function writeFileAtomic(targetPath, content) {
  const tmp = join(dirname(targetPath), `.${basename(targetPath)}.tmp-${process.pid}-${Date.now()}`);
  writeFileSync(tmp, content);
  renameSync(tmp, targetPath);
}

/** 团队配置并发保存临界区：按规范化 projectDir 键控的 Promise 链串行队列，绝不阻塞事件循环。 */
const projectSaveQueues = new Map();

export function withProjectSaveLock(projectDir, fn) {
  if (typeof fn !== 'function') return Promise.reject(new TypeError('withProjectSaveLock: fn 必须是函数'));
  let key = resolve(String(projectDir ?? '').trim());
  try { key = realpathSync(key); } catch { /* 目录不存在时沿用 resolve 结果 */ }
  const previous = projectSaveQueues.get(key) ?? Promise.resolve();
  const run = previous.catch(() => {}).then(() => fn());
  let tail;
  tail = run.then(
    () => { if (projectSaveQueues.get(key) === tail) projectSaveQueues.delete(key); },
    () => { if (projectSaveQueues.get(key) === tail) projectSaveQueues.delete(key); },
  );
  projectSaveQueues.set(key, tail);
  return run;
}

/**
 * 立即对单个已入表的 S/M 项目拉起一次 watchdog.mjs --tick（非阻塞后台子进程，0 秒延迟）。
 * S 模式直调工具箱本体 watchdog.mjs（不向 S 项目复制 scripts/）。
 */
const activeWatchdogProcs = new Map();

/** 项目注销/移除时取消其在途看门狗 tick（C446 方案 B）：先销账再 SIGTERM，防在途写回已停账本。 */
function cancelProjectWatchdogTick(projectDir) {
  if (!activeWatchdogProcs.has(projectDir)) return;
  const child = activeWatchdogProcs.get(projectDir);
  activeWatchdogProcs.delete(projectDir);
  try { child?.kill?.('SIGTERM'); } catch { /* ignore */ }
}

export function triggerProjectWatchdogTick(projectDir) {
  if (!projectDir || !existsSync(projectDir)) return false;
  if (activeWatchdogProcs.has(projectDir)) return false;
  const rosterPath = join(projectDir, 'ledger', 'roster.md');
  if (!existsSync(rosterPath)) return false;
  let mode = null;
  try {
    const rText = readFileSync(rosterPath, 'utf8');
    mode = /^mode:\s*([SM])\s*$/m.exec(rText)?.[1] ?? 'M';
  } catch {
    return false;
  }
  const scriptPath = mode === 'M' && existsSync(join(projectDir, 'scripts', 'watchdog.mjs'))
    ? join(projectDir, 'scripts', 'watchdog.mjs')
    : TOOLBOX_WATCHDOG;
  if (!existsSync(scriptPath)) return false;
  try {
    const child = spawn(process.execPath, [scriptPath, '--tick', '--project-root', projectDir], {
      cwd: projectDir,
      stdio: 'ignore',
    });
    activeWatchdogProcs.set(projectDir, child);
    let killGraceTimer = null;
    const killer = setTimeout(() => {
      try { child.kill('SIGTERM'); } catch { /* ignore */ }
      killGraceTimer = setTimeout(() => {
        try { child.kill('SIGKILL'); } catch { /* ignore */ }
      }, 5_000);
      killGraceTimer.unref?.();
    }, 240_000);
    killer.unref?.();
    child.on('close', () => {
      clearTimeout(killer);
      if (killGraceTimer) clearTimeout(killGraceTimer);
      if (activeWatchdogProcs.get(projectDir) === child) activeWatchdogProcs.delete(projectDir);
    });
    child.on('error', () => {
      clearTimeout(killer);
      if (killGraceTimer) clearTimeout(killGraceTimer);
      if (activeWatchdogProcs.get(projectDir) === child) activeWatchdogProcs.delete(projectDir);
    });
    return true;
  } catch {
    activeWatchdogProcs.delete(projectDir);
    return false;
  }
}

function resolveWatchdogLedgerPath(dir, mode) {
  const sPath = join(dir, 'work', 'runtime', 'watchdog.md');
  const mPath = join(dir, 'work', 'status', 'watchdog.md');
  if (mode === 'S') return existsSync(sPath) ? sPath : (existsSync(mPath) ? mPath : sPath);
  return existsSync(mPath) ? mPath : (existsSync(sPath) ? sPath : mPath);
}

// ---------- 会话新生（阶段 021 · D-014）：配置面板四个 /api/rotate/* 接口的支撑层 ----------

/** force 模式 detached 手术进程在册表（key = `<dir>::<role>`）：防双击重复强切，进程退出即销账。 */
const activeRotateProcs = new Map();

/**
 * auto 模式大字喊话发送（阶段 058 · I-097 → 079 S7 / C078 改走投递员库；087 D1 文案统一由
 * rotate.mjs buildRotateWriteInstruction 生成）：喊话以 system 信入邮局并经 deliverSystemNow 同步投递一轮
 * （D3 状态机：草稿先落邮局 .stash/ 0600 → 清空 → 投递 → D1 重生期暂缓贴回 → 解锁，享有暂存保障）；
 * 留局时 watchdog/常驻投递员补投。0 秒入局后 awaitMs 内未到终态返回 timeout（信件仍在局，不丢）。
 * 响应形状兼容：{ ok, error, letterId, draftStashed }，draftStashed = 本次投递在邮局 .stash/ 新增的
 * 暂存数 > 0（旧 .stashed-draft.txt 路径零触碰）。
 * { hc, gate, now, sleep, readStyled, awaitMs } 全部可注入（单测与 CLI 模式）；term/engine 显式钉住
 * 老会话窗格与引擎（与强制重生同一 C097 规则；未传时退回 roster）。
 */
/** 服务端内邮局 hc 子进程异步超时上限（≤2s，I-158 / G6）；可经 CODINGHUB_MAIL_HC_TIMEOUT_MS 调小，绝不超过 2000ms。 */
function serverMailHcTimeoutMs() {
  const raw = Number(process.env.CODINGHUB_MAIL_HC_TIMEOUT_MS);
  if (Number.isFinite(raw) && raw > 0) return Math.min(SERVER_MAIL_HC_TIMEOUT_MS, Math.max(100, Math.trunc(raw)));
  return SERVER_MAIL_HC_TIMEOUT_MS;
}

export async function sendAutoRotateShout(term, role, { runHc = null, projectRoot = null, engine = '', hc = null, hcAsync = null, hcTimeoutMs = null, gate = null, now = null, sleep = null, readStyled = null, claudeSocketSend = null, awaitMs = null } = {}) {
  void runHc; // 旧签名兼容：投递路由由 term/engine 显式指定，未传时退回 roster
  if (!projectRoot) return { ok: false, error: 'no_project_root', letterId: null, draftStashed: false };
  const stashDir = join(projectRoot, 'work', 'mail', role, '.stash');
  const stashCount = () => { try { return readdirSync(stashDir).filter((f) => f.endsWith('.md') && !f.startsWith('.')).length; } catch { return 0; } };
  const before = stashCount();
  const ctx = buildCourierCtx({
    root: projectRoot,
    ...(hc ? { hc } : {}),
    ...(hcAsync ? { hcAsync } : {}),
    hcTimeoutMs: hcTimeoutMs ?? serverMailHcTimeoutMs(),
    gate: gate ?? EMPTY_GATE,
    ...(now ? { now } : {}),
    ...(sleep ? { sleep } : {}),
    ...(readStyled ? { readStyled } : {}),
    // C105：允许测试显式注入假 claude socket，绝不依赖“假 pid 恰好不存在”。
    ...(typeof claudeSocketSend === 'function' ? { claudeSocketSend } : {}),
  });
  // C264 + C266：auto 写作指令绑定该席位当前原生会话（roster 缺文件/未锁会话时 boundNativeId=null）。
  let boundNativeId = null;
  try {
    const member = parseRoster(projectRoot)?.members?.find((m) => m.role === role || m.name === role);
    boundNativeId = normalizeNativeId(member?.nativeId);
  } catch { boundNativeId = null; }
  const r = await runMailExclusive(() => deliverSystemNow(ctx, role, buildRotateWriteInstruction(role, { mode: 'auto' }), {
    // C085：0 在 deliverSystemNow 里等价 60s 默认；HC_BIN 测试档用 1ms 表达「零真实等待」
    awaitMs: awaitMs ?? (process.env.HC_BIN ? 1 : PTY_SEND_TIMEOUT_MS),
    from: 'rotate',
    // C264 + C266：写作指令只服务于当前会话，换会话即作废；urgent 让投递员优先处理。
    sessionScoped: true,
    boundNativeId,
    urgent: true,
    // D1 / C097：显式钉住老会话窗格与引擎；未传时退回 roster 默认路由。
    ...(term ? { term } : {}),
    ...(engine ? { engine } : {}),
  }));
  const ok = Boolean(r.ok);
  const error = ok ? null : (r.dead ? `dead:${r.dead}` : r.timeout ? 'courier_timeout' : String(r.error ?? 'courier_hold'));
  const draftStashed = stashCount() > before;
  return { ok, error, letterId: r.id ?? null, draftStashed };
}

/**
 * 拉起 rotate.mjs 的路径选择：沿用 triggerProjectWatchdogTick 既有先例——M 项目自己的 scripts/ 优先
 * （TOOLBOX_SCRIPT_FILES 已随仓分发 rotate.mjs），S 项目与缺脚本时回退工具箱本体。
 */
function resolveRotateScriptPath(projectDir, mode) {
  return mode === 'M' && existsSync(join(projectDir, 'scripts', 'rotate.mjs'))
    ? join(projectDir, 'scripts', 'rotate.mjs')
    : TOOLBOX_ROTATE;
}

// ---------- 换 Agent 重生目标字段（阶段 042 · I-029）：严格安全字符白名单，非空才透传 ----------

const ROTATE_TARGET_VALUE_RE = /^[A-Za-z0-9._:/@-]{1,128}$/;

/**
 * 席位引擎清单（I-215 / AT6b）：由 engines.json 的 `[engine] seat = true` 按注册表顺序动态生成，
 * 供「换 Agent 重生」目标校验与前端下拉消费；绝不再写死引擎名单。
 */
export function seatEngines() {
  const engines = loadEngines().engines || {};
  return Object.entries(engines).filter(([, spec]) => spec?.seat === true).map(([id]) => id);
}

/**
 * 可选 target* 入参校验：空/未提供 → { ok, value: null }（不透传）；非法 → { ok: false, reason }（调用方 400）。
 * engine 另须 ∈ 配置声明的席位引擎集合（engines.json `seat = true`）；model/effort 仅字符白名单。
 */
export function sanitizeRotateTargetArg(raw, { isEngine = false } = {}) {
  const s = String(raw ?? '').trim();
  if (!s) return { ok: true, value: null };
  if (!ROTATE_TARGET_VALUE_RE.test(s)) {
    return { ok: false, reason: '仅允许字符 [A-Za-z0-9._:/@-] 且长度 ≤ 128' };
  }
  if (isEngine) {
    const seats = seatEngines();
    if (!seats.includes(s)) return { ok: false, reason: `仅支持 ${seats.join(' / ')}` };
  }
  return { ok: true, value: s };
}

// ---------- 只读能力清单（阶段 042 · I-029 职责红线：面板零网络消费 agent-panel 持久化快照，绝不做鉴权/拉模） ----------

/** agent-panel 只读能力快照落盘路径（S1 契约：原子写入，启动/profile 写路径/模型刷新时同步更新）。 */
function rotateCapabilitiesSnapshotPath() {
  return join(process.env.AGENT_PANEL_DATA_DIR || join(homedir(), '.agent-panel'), 'rotate-capabilities.json');
}

/**
 * GET /api/rotate/capabilities 支撑层：优先经既有 agent-panel 反代（Unix Socket / TCP，本机进程间，零上游网络）
 * 请求只读能力接口，失败回退读 agent-panel 原子落盘的快照文件；两路都无数据时返回空清单。
 * 返回恒为 { ok: true, updatedAt, agents }，绝不向调用方抛错。
 */
async function collectRotateCapabilities() {
  try {
    const r = await agentPanel.fetchJson('/api/v1/system/rotate-capabilities');
    if (r?.ok && r.data && typeof r.data === 'object' && !Array.isArray(r.data)) {
      return { ok: true, updatedAt: r.data.updatedAt ?? null, agents: Array.isArray(r.data.agents) ? r.data.agents : [] };
    }
  } catch { /* 任何异常都走文件回退 */ }
  try {
    const j = JSON.parse(readFileSync(rotateCapabilitiesSnapshotPath(), 'utf8'));
    if (j && typeof j === 'object' && !Array.isArray(j)) {
      return { ok: true, updatedAt: j.updatedAt ?? null, agents: Array.isArray(j.agents) ? j.agents : [] };
    }
  } catch { /* 无快照或坏 JSON → 空清单 */ }
  return { ok: true, updatedAt: null, agents: [] };
}

// ---------- subcli omp 模型清单（阶段 094 S8a · I-214：只读消费本机 omp CLI，绝不写 ~/.omp/agent） ----------

const execFileAsync = promisify(execFile);
const OMP_MODELS_TIMEOUT_MS = 5000;
const OMP_MODELS_CACHE_TTL_MS = 60_000;
let ompModelsCache = null; // { bin, at, result }

/** 归一 `omp models --json` 文档：支持 `{ models: [...] }` 与顶层数组，按 id 去重保序。 */
function normalizeOmpModelsDoc(doc) {
  const items = Array.isArray(doc) ? doc : (doc && Array.isArray(doc.models) ? doc.models : []);
  const out = [];
  const seen = new Set();
  for (const item of items) {
    if (!item || typeof item !== 'object') continue;
    const rawId = item.selector
      || (item.provider && item.id ? `${item.provider}/${item.id}` : item.id);
    const id = typeof rawId === 'string' ? rawId.trim() : '';
    if (!id || seen.has(id)) continue;
    seen.add(id);
    const rawName = typeof item.name === 'string' ? item.name.trim() : '';
    const label = rawName && rawName !== id ? `${rawName} (${id})` : id;
    const efforts = Array.isArray(item.thinking)
      ? item.thinking.map((v) => String(v)).filter((v) => v.length > 0)
      : [];
    out.push({ id, label, efforts });
  }
  return out;
}

/**
 * 纯函数：解析 `omp models --json` 的 stdout。
 * 坏 JSON / 空输出一律友好降级为空数组（不抛错）；真正的“坏 JSON 要带 error”由
 * collectOmpSubcliModels 在调用侧判定，保证端点永不 500。
 */
export function parseOmpModelsJson(stdout) {
  const text = String(stdout ?? '').trim();
  if (!text) return [];
  try {
    return normalizeOmpModelsDoc(JSON.parse(text));
  } catch {
    return [];
  }
}

/**
 * 只读采集 subcli 可选 omp 模型（GET /api/subcli/omp-models 支撑层）。
 * - 异步 `execFile` 运行 `<bin> models --json`（绝不 shell 拼接），超时默认 5000ms；
 * - 结果带 60s 内存缓存；`CODINGHUB_OMP_BIN` 变化或 forceRefresh=true 时绕过缓存；
 * - omp 缺失 / 超时 / 坏 JSON 一律降级 `{ ok:true, models:[], source:'omp-cli', error }`，绝不抛 500。
 */
export async function collectOmpSubcliModels({
  bin = '',
  timeoutMs = OMP_MODELS_TIMEOUT_MS,
  cacheTtlMs = OMP_MODELS_CACHE_TTL_MS,
  forceRefresh = false,
} = {}) {
  const resolvedBin = String(bin || process.env.CODINGHUB_OMP_BIN || 'omp').trim() || 'omp';
  const timeout = Number.isFinite(Number(timeoutMs)) && Number(timeoutMs) > 0
    ? Number(timeoutMs)
    : OMP_MODELS_TIMEOUT_MS;
  const ttl = Number.isFinite(Number(cacheTtlMs)) && Number(cacheTtlMs) >= 0
    ? Number(cacheTtlMs)
    : OMP_MODELS_CACHE_TTL_MS;
  const now = Date.now();
  if (
    !forceRefresh
    && ompModelsCache
    && ompModelsCache.bin === resolvedBin
    && now - ompModelsCache.at < ttl
  ) {
    return { ...ompModelsCache.result };
  }
  let result;
  try {
    const { stdout } = await execFileAsync(resolvedBin, ['models', '--json'], {
      timeout,
      maxBuffer: 4 * 1024 * 1024,
      windowsHide: true,
      env: process.env,
    });
    let doc;
    try {
      doc = JSON.parse(String(stdout ?? '').trim());
    } catch {
      throw new Error('omp models --json 输出不是合法 JSON');
    }
    result = { ok: true, models: normalizeOmpModelsDoc(doc), source: 'omp-cli' };
  } catch (e) {
    const timedOut = Boolean(e && (e.killed === true || e.signal === 'SIGTERM' || e.code === 'ETIMEDOUT'));
    const message = timedOut ? `omp models --json 超时（${timeout}ms）` : (e?.message || String(e));
    result = { ok: true, models: [], source: 'omp-cli', error: message };
  }
  ompModelsCache = { bin: resolvedBin, at: now, result };
  return { ...result };
}

/**
 * 扫描总台在管项目的会话新生活跃项（阶段 042 · I-031：:7320 门户顶栏常驻新生标数据源；
 * 阶段 139 S6 · I-314 / C648：address 仅取单次 hc get 返回的真实窗格地址，解析不出为 null；
 * rotatingPaneIds 只登记真实地址，不把 roster 终端名当作窗格编号交给 ws-gate）。
 * - 先查 work/handoffs/<role>/.rotate.lock：无锁项目零 hc 调用；命中锁的角色才单次 hc get 取标签与真实地址；
 * - lifecycle 经 isRoleRotating（hc 标签 + 锁死锁检测）判定，仅保留 rotating / rotating_blocked 两态活跃项；
 * - 探测失败一律跳过该项，绝不抛错打断整表扫描。opts: { now, runHc, gate } 供单测注入。
 */
export async function collectActiveRotates({ now = null, runHc = hcRunAsync, gate = mailGate } = {}) {
  const active = [];
  const rotatingPaneIds = [];
  let registered;
  try { registered = readWatchdogRegistry(); } catch { return active; }
  const rotateOpts = { now };
  for (const entry of registered) {
    const dir = entry?.dir;
    if (!dir || !existsSync(dir)) continue;
    let proj;
    try { proj = readProject(dir); } catch { continue; }
    if (!proj.initialized) continue;
    const handoffsDir = join(dir, 'work', 'handoffs');
    let roleEntries = [];
    try {
      roleEntries = readdirSync(handoffsDir, { withFileTypes: true }).filter((e) => e.isDirectory() && !e.name.startsWith('.'));
    } catch { continue; }
    for (const de of roleEntries) {
      const role = de.name;
      let lock = null;
      try {
        lock = JSON.parse(readFileSync(join(handoffsDir, role, '.rotate.lock'), 'utf8')); // 无锁 → 零 hc 调用
      } catch { continue; }
      if (!lock || typeof lock !== 'object' || Array.isArray(lock)) continue;
      const member = (proj.members || []).find((m) => m.role === role);
      const hcTerm = member?.hcTerm && member.hcTerm !== '—' ? member.hcTerm : (typeof lock.hcTerm === 'string' && lock.hcTerm ? lock.hcTerm : null);
      if (!hcTerm) continue;
      const detail = await fetchHcTermDetail(hcTerm, runHc);
      let lifecycle = null;
      try { lifecycle = isRoleRotating(dir, role, detail?.labels ?? {}, rotateOpts) ?? null; } catch { lifecycle = null; }
      if (lifecycle !== 'rotating' && lifecycle !== 'rotating_blocked') continue;
      // I-314 / C648：address 只认单次 hc get 返回的真实窗格地址，解析不出为 null；hcTerm 保持 roster 原值。
      const resolvedAddress = typeof detail?.address === 'string' && detail.address.trim() ? detail.address.trim() : null;
      active.push({
        project: basename(dir),
        dir,
        role,
        hcTerm,
        address: resolvedAddress,
        engine: (typeof lock.engine === 'string' && lock.engine) ? lock.engine : (member?.engine || null),
        lifecycle,
        phase: typeof lock.phase === 'string' ? lock.phase : null,
        mode: typeof lock.mode === 'string' ? lock.mode : null,
        startedAt: lock.startedAt ?? null,
      });
      // I-125 + I-314：只有正常 lifecycle==='rotating' 且真实地址可解析时拒收输入；
      // rotating_blocked 放开输入；解析不出时不登记、不报错。
      if (lifecycle === 'rotating' && resolvedAddress) rotatingPaneIds.push(resolvedAddress);
    }
  }
  // I-125：轮询刷新时同步到 ws-gate（退出 rotating 或更换终端后的旧地址自动恢复输入）。
  try {
    syncRotatingGatePanes(rotatingPaneIds, gate);
  } catch {
    /* gate 异常不影响活跃新生清单 */
  }
  return active;
}

/** 解析 codinghub.pty_lock_at 标签值：接受 epoch ms 数值/数字串（≥13 位毫秒、短数字按秒兼容）与 ISO 日期串，无效返回 null（默认有效）。 */
function parseLabelEpochMs(v) {
  if (v === undefined || v === null || v === '') return null;
  if (typeof v === 'number') return Number.isFinite(v) ? v : null;
  const s = String(v).trim();
  if (/^\d+$/.test(s)) {
    const n = Number(s);
    return s.length >= 13 ? n : n * 1000;
  }
  const t = Date.parse(s);
  return Number.isFinite(t) ? t : null;
}

/**
 * 通用 PTY 锁屏活终端扫描（阶段 056 · I-090）：收集所有挂有有效 codinghub.pty_lock 标签的活终端，
 * 供 /_portal/api/rotate/active 的 locks 字段驱动门户全覆盖锁屏遮罩。
 * - 读取路径：hc ls --json 终端对象自带 labels（与 hc get 同形状，repo/scripts/hc.mjs parseHcTerminal 即按此消费
 *   hc ls 原始行），故单次 hc ls 取全量活终端及标签（不经 sessions.mjs hcLsAsync 的 engine 过滤，防丢裸壳锁屏终端）；
 *   仅当某终端对象缺 labels 字段时（旧版 herdr-core 兼容），才回落 fetchHcTermDetail 单终端 hc get（collectActiveRotates 同款）；
 * - TTL：codinghub.pty_lock_at 存在且距今 ≤ 10 分钟视为有效，无时间戳默认有效；
 * - 任一探测失败一律跳过该项，绝不抛错打断。opts: { now, runHc } 供单测注入。
 */
export async function collectActivePtyLocks({ now = null, runHc = hcRunAsync } = {}) {
  const locks = [];
  const atMs = Number.isFinite(now) ? now : Date.now();
  let rows = [];
  try {
    const r = await runHc(['ls'], 8000);
    if (r?.error || !r?.out) return locks;
    const j = JSON.parse(r.out);
    rows = Array.isArray(j?.terminals) ? j.terminals : [];
  } catch { return locks; }
  for (const t of rows) {
    const term = t?.address ?? t?.name ?? null;
    if (!term) continue;
    let labels = t?.labels;
    if (!labels || typeof labels !== 'object') {
      labels = (await fetchHcTermDetail(term, runHc))?.labels ?? {};
    }
    const reason = labels['codinghub.pty_lock'];
    if (reason === undefined || reason === null || String(reason).trim() === '') continue;
    const lockedAt = parseLabelEpochMs(labels['codinghub.pty_lock_at']);
    if (lockedAt !== null && atMs - lockedAt > 10 * 60_000) continue; // TTL 过期
    const message = labels['codinghub.pty_lock_msg'];
    locks.push({
      hcTerm: term,
      address: term,
      name: t.name || null,
      reason: String(reason),
      message: message !== undefined && message !== null && String(message).trim() !== '' ? String(message) : null,
      lockedAt,
    });
  }
  return locks;
}

/** GET /_portal/api/rotate/active：门户会话鉴权（与 /_portal/api/pane/keys 同链），只读，watch 角色放行。 */
async function handlePortalRotateActive(req, _res, json) {
  if (req.method !== 'GET') return json(405, { error: '仅支持 GET' });
  const auth = await verifyPortalAuth(req);
  if (!auth.authenticated) {
    return json(401, { error: '未鉴权：请先完成门户设备白名单认证', code: 'unauthorized' });
  }
  return json(200, { ok: true, active: await collectActiveRotates(), locks: await collectActivePtyLocks() });
}

// ---------- 079 S6 邮局：进程内常驻投递员（contract S6-1） ----------

/** 邮局投递员开关：CODINGHUB_MAIL_COURIER=0 显式关闭（测试/特殊部署），缺省常驻。 */
const mailCourierEnabled = () => (process.env.CODINGHUB_MAIL_COURIER ?? '') !== '0';
/**
 * 投递周期：默认 3 秒（contract S6-1）；CODINGHUB_MAIL_COURIER_TICK_MS 仅供测试实例调速
 * （沿 CODINGHUB_WATCHDOG_INTERVAL_MS 先例），下限 250ms 防误配打满。
 */
const mailCourierTickMs = () => Math.max(250, Number(process.env.CODINGHUB_MAIL_COURIER_TICK_MS) || 3000);

/**
 * 邮局串行链：同一时刻全服务只跑一个 tick / 一次手动投递（contract S6-1「全服务同时只一个 tick 串行」）。
 * 周期 tick、.kick 触发 tick 与 POST manual-send 共用同一条链，绝不并发操作同一收件人的锁与暂存。
 */
let mailChainTail = Promise.resolve();
export function runMailExclusive(fn) {
  const run = mailChainTail.catch(() => {}).then(fn);
  mailChainTail = run.catch(() => {});
  return run;
}

/**
 * 创建邮局投递员循环（079 S6）：对注册表中每个项目（CODINGHUB_PROJECTS_FILE 可隔离）跑
 * runCourierTick；每 intervalMs 及 .kick 文件变化（fs.watch）触发；同一时刻全服务只一个 tick。
 * 全部依赖可注入（readRegistryList / runTickFn / recoverFn / gate / intervalMs）供单测驱动。
 */
export function createMailCourierLoop({
  gate = null,
  readRegistryList = readWatchdogRegistry,
  runTickFn = runCourierTick,
  recoverFn = recoverInFlight,
  intervalMs = null,
  log = (m) => console.log(`[courier] ${m}`),
  hcAsyncProvider = null,
} = {}) {
  const tickEvery = Math.max(250, Number(intervalMs) || mailCourierTickMs());
  const timers = [];
  const watchers = new Map(); // projectDir -> FSWatcher（watch work/mail 递归，只认 .kick 事件）
  let tickQueued = false; // 已排队未开跑的合并位：tick 排队期间重复触发只补一轮，不开多轮
  let tickRunning = false; // 084 S2：当前是否有一轮 tick 在跑（卡顿自检日志上下文）
  let stopped = false; // stop() 后 start() 不再生效（防异步 recoverNow 迟到重启泄漏定时器）

  const isProjectRoot = (dir) => Boolean(dir) && existsSync(join(dir, 'ledger', 'roster.md'));
  // 阶段 108 S3（T482）：命中 L1 快照桥时直接注入 hcAsync（零 hc 子进程读）；
  // 显式 HC_BIN / 桥未就绪时保持不传，runHcAsync 回落 hcAsyncDefault + HC_BIN 原行为。
  const resolveCourierHcAsync = () => {
    if (typeof hcAsyncProvider === 'function') {
      try {
        const provided = hcAsyncProvider();
        return typeof provided === 'function' ? provided : null;
      } catch {
        return null;
      }
    }
    if (String(process.env.HC_BIN ?? '').trim() !== '') return null;
    const snapshotHcAsync = courierSnapshotBridge?.hcAsync;
    return typeof snapshotHcAsync === 'function' ? snapshotHcAsync : null;
  };
  const courierCtx = (dir) => {
    const base = { root: dir, gate, hcTimeoutMs: serverMailHcTimeoutMs() };
    const hcAsync = resolveCourierHcAsync();
    return buildCourierCtx(hcAsync ? { ...base, hcAsync } : base);
  };

  // I-125：常驻邮局循环内低开销同步 rotating 门禁（仅挂 .rotate.lock 的角色才单次 hc get；
  // 默认 10s 节流，故障静默，不匹配真实 hc 的注入式测试因 gate 缺省为 null 而零开销）。
  const ROTATING_GATE_SYNC_MS = 10_000;
  let rotatingGateSyncedAt = 0;
  let rotatingGateSyncing = false;
  async function syncRotatingGateSafe(force = false) {
    if (!gate || typeof gate.setRotating !== 'function' || rotatingGateSyncing) return;
    const at = Date.now();
    if (!force && at - rotatingGateSyncedAt < ROTATING_GATE_SYNC_MS) return;
    rotatingGateSyncedAt = at;
    rotatingGateSyncing = true;
    try {
      await collectActiveRotates(); // 内部按 lifecycle==='rotating' 调用 syncRotatingGatePanes
    } catch { /* 下一轮周期重试 */ } finally {
      rotatingGateSyncing = false;
    }
  }

  function readRegistrySafe() {
    try {
      const rows = readRegistryList();
      return Array.isArray(rows) ? rows : [];
    } catch {
      return [];
    }
  }

  /** 给项目根挂 .kick 监听（work/mail 递归）：仅 .kick 文件事件触发 tick，避免 tick 自身写邮局目录自触发风暴。 */
  function syncKickWatcher(dir) {
    if (stopped) return; // stop() 后不得再挂监听（异步 recoverNow 迟到也不得复活循环）
    if (watchers.has(dir)) return;
    const mailDir = join(dir, 'work', 'mail');
    try {
      mkdirSync(mailDir, { recursive: true });
    } catch {
      return; // 目录建不了（只读等）：放弃监听，由周期 tick 兜底
    }
    try {
      const w = watch(mailDir, { recursive: true }, (_ev, filename) => {
        const f = String(filename ?? '');
        if (f === '.kick' || f.endsWith('/.kick') || f.endsWith('\\.kick')) scheduleTick();
      });
      w.on('error', () => {
        try { w.close(); } catch { /* ignore */ }
        watchers.delete(dir);
      });
      watchers.set(dir, w);
    } catch {
      /* 下一轮 tick 重试 */
    }
  }

  function pruneStaleWatchers(rows) {
    const alive = new Set(rows.map((p) => p?.dir).filter(Boolean));
    for (const [dir, w] of watchers) {
      if (alive.has(dir)) continue;
      try { w.close(); } catch { /* ignore */ }
      watchers.delete(dir);
    }
  }

  /** 一轮：逐在册项目 runCourierTick（单项目异常不阻断其余项目）；顺带补挂/清退 kick 监听。 */
  async function tickAllProjects() {
    tickRunning = true;
    try {
      void syncRotatingGateSafe(); // I-125：不等 hc 探测，绝不拖慢投递 tick
      const rows = readRegistrySafe();
      for (const p of rows) {
        const dir = p?.dir;
        if (!isProjectRoot(dir)) continue; // 只处理注册表中的项目（AT8 隔离注册表项目限定）
        try {
          await runTickFn(courierCtx(dir));
        } catch (e) {
          log(`tick 失败（${dir}）：${e?.message ?? e}`);
        }
        try { syncKickWatcher(dir); } catch { /* ignore */ }
      }
      pruneStaleWatchers(rows);
    } finally {
      tickRunning = false;
    }
  }

  /**
   * 触发一轮 tick：经串行链排队；已排队/运行中时合并丢弃（tick 自身写邮局目录的连锁事件、同一次
   * 写入的多重 inotify 事件都只算一次）；运行中到来的新触发由周期 tick（≤3s）兕底，绝不叠加风暴。
   */
  function scheduleTick(_reason = 'poll') {
    if (stopped || tickQueued) return; // stop() 后已挂监听/迟到事件一律不得再跑 tick
    tickQueued = true;
    void runMailExclusive(async () => {
      try {
        await tickAllProjects();
      } catch {
        /* tickAllProjects 内部已逐项目容错 */
      }
      tickQueued = false; // 收尾才清合并位：运行期间的重复触发合并丢弃，由周期 tick 兕底
    });
  }

  /** 启动恢复（contract S6-1）：逐在册项目 recoverInFlight（含清理无主 mail: 锁标签与 mail_phase 标签）。 */
  async function recoverAllProjects() {
    const rows = readRegistrySafe();
    for (const p of rows) {
      const dir = p?.dir;
      if (!isProjectRoot(dir)) continue;
      try {
        await recoverFn(courierCtx(dir));
      } catch (e) {
        log(`启动恢复失败（${dir}）：${e?.message ?? e}`);
      }
      try { syncKickWatcher(dir); } catch { /* ignore */ }
    }
    // I-125：启动恢复后立即对齐一次 rotating 门禁（gate 缺省为 null 的测试零开销）。
    await syncRotatingGateSafe(true);
  }

  function start() {
    if (stopped || timers.length) return;
    const timer = setInterval(() => scheduleTick(), tickEvery);
    timer.unref?.();
    timers.push(timer);
    log(`邮局投递员已常驻（每 ${tickEvery}ms / .kick 触发，注册表 ${getWatchdogRegistryFile()}）`);
  }

  function stop() {
    stopped = true;
    for (const t of timers.splice(0)) {
      try { clearInterval(t); } catch { /* ignore */ }
    }
    for (const w of watchers.values()) {
      try { w.close(); } catch { /* ignore */ }
    }
    watchers.clear();
  }

  return { start, stop, recoverNow: recoverAllProjects, scheduleTick, tickAllProjects, isTickRunning: () => tickRunning };
}

/**
 * 启动进程内常驻投递员（contract S6-1）：启动时逐项目 recoverInFlight + 清理无主 mail: 锁，
 * 之后每 3 秒（CODINGHUB_MAIL_COURIER_TICK_MS 可调速）及 .kick 变化触发 runCourierTick，
 * ctx.gate = S5 ws-gate 实例；CODINGHUB_MAIL_COURIER=0 关闭（返回 null）。返回循环句柄供 stop。
 */
export function startMailCourier(gate = mailGate) {
  if (!mailCourierEnabled()) return null;
  const loop = createMailCourierLoop({ gate });
  loop
    .recoverNow()
    .catch(() => { /* 恢复失败不阻断常驻 */ })
    .then(() => loop.start());
  return loop;
}

// ---------- 079 S6 邮局：/_portal/api/mail/* 接口（contract S6-2，AT8） ----------

/**
 * POST 同源 JSON + 门户会话鉴权 + watch 403（与 handlePortalPaneKeys 同一鉴权链与顺序，contract S6-2）。
 * 通过返回 null；不通过直接已写响应并返回结果。
 */
async function guardMailJsonPost(req, json) {
  const og = checkSameOrigin(req);
  if (!og.ok) return json(403, { error: og.reason, code: 'invalid_origin' });
  const ct = String(req.headers['content-type'] || '');
  if (!/^application\/json\b/i.test(ct)) {
    return json(415, { error: 'POST 请求必须携带 Content-Type: application/json', code: 'unsupported_media_type' });
  }
  const auth = await verifyPortalAuth(req);
  if (!auth.authenticated) {
    return json(401, { error: '未鉴权：请先完成门户设备白名单认证', code: 'unauthorized' });
  }
  if (auth.role === 'watch') {
    return json(403, { error: '只读观察设备无权操作邮局投递', code: 'forbidden_watch_role' });
  }
  return null;
}

// ---------- 阶段 131 S1b（T550）：工作区 / 席位接口与看门狗事件提速桥（I-270） ----------

function workspacePickText(...values) {
  for (const value of values) {
    if (typeof value === 'string' && value.trim() !== '') return value.trim();
    if (typeof value === 'number' && Number.isFinite(value)) return String(value);
  }
  return '';
}

function workspaceSnapshotListFromValue(value) {
  if (Array.isArray(value)) return value;
  if (value && typeof value === 'object') {
    if (Array.isArray(value.terminals)) return value.terminals;
    if (Array.isArray(value.sessions)) return value.sessions;
  }
  return null;
}

function normalizeLiveTerminalEntry(entry) {
  if (!entry || typeof entry !== 'object') return null;
  const wrapped = entry.terminal && typeof entry.terminal === 'object' ? entry.terminal : null;
  const rawBase = entry.raw && typeof entry.raw === 'object'
    ? entry.raw
    : (wrapped?.raw && typeof wrapped.raw === 'object' ? wrapped.raw : wrapped);
  const base = rawBase || entry;
  const merged = { ...base, ...entry };
  if (wrapped) Object.assign(merged, wrapped, entry);
  const hcTerm = workspacePickText(merged.hcTerm, merged.name, merged.address, merged.id, merged.terminal_id, merged.terminalId);
  const labels = merged.labels && typeof merged.labels === 'object' && Object.keys(merged.labels).length > 0
    ? merged.labels
    : (base.labels && typeof base.labels === 'object' ? base.labels : (merged.labels ?? {}));
  return {
    ...merged,
    hcTerm: hcTerm || null,
    address: workspacePickText(merged.address, hcTerm) || null,
    name: typeof merged.name === 'string' && merged.name.trim() !== '' ? merged.name : null,
    id: merged.id ?? hcTerm ?? null,
    terminal: typeof merged.terminal === 'string' && merged.terminal.trim() !== '' ? merged.terminal : (hcTerm || null),
    labels,
  };
}

/**
 * 实时终端快照：优先读 L1 herdr 客户端内存快照（snapshot / listRawTerminals / listTerminals，
 * 零子进程），无可用快照时异步回退 hcLsAsync；一切失败回退 []，绝不抛错。
 */
export async function getLiveTerminalsSnapshot() {
  try {
    let snapList = null;
    try {
      snapList = workspaceSnapshotListFromValue(await coreHerdrClient?.snapshot?.());
    } catch { snapList = null; }
    if (snapList && snapList.length > 0) {
      return snapList.map(normalizeLiveTerminalEntry).filter(Boolean);
    }
    if (typeof coreHerdrClient?.listRawTerminals === 'function') {
      try {
        const rawList = workspaceSnapshotListFromValue(coreHerdrClient.listRawTerminals());
        if (rawList && rawList.length > 0) {
          return rawList.map(normalizeLiveTerminalEntry).filter(Boolean);
        }
      } catch { /* 继续回退 listTerminals */ }
    }
    try {
      snapList = workspaceSnapshotListFromValue(await coreHerdrClient?.listTerminals?.());
    } catch { snapList = null; }
    if (snapList && snapList.length > 0) {
      return snapList.map(normalizeLiveTerminalEntry).filter(Boolean);
    }
  } catch { /* 落入 hcLsAsync 回退 */ }
  try {
    const r = await hcLsAsync();
    const list = workspaceSnapshotListFromValue(r);
    return list ? list.map(normalizeLiveTerminalEntry).filter(Boolean) : [];
  } catch {
    return [];
  }
}

function watchdogBridgeIsPlainObject(value) {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}

function watchdogBridgeFirstText(...values) {
  for (const value of values) {
    if (typeof value === 'string' && value.trim() !== '') return value.trim();
    if (typeof value === 'number' && Number.isFinite(value)) return String(value);
  }
  return '';
}

function watchdogBridgeTermIdFromValue(value) {
  if (typeof value === 'string') return value.trim();
  if (typeof value === 'number' && Number.isFinite(value)) return String(value);
  if (watchdogBridgeIsPlainObject(value)) {
    return watchdogBridgeFirstText(value.address, value.name, value.id, value.terminal_id, value.terminalId, value.terminal, value.pane);
  }
  return '';
}

/** 归一 herdr 事件的多形态入参（subscribe 的 (method,params)、单对象、('event',obj)、onEvent 回调 (params,method)）。 */
function normalizeWatchdogBridgeEvent(args) {
  const [first, second] = Array.isArray(args) ? args : [];
  let method = '';
  let root = {};
  if (typeof first === 'string') {
    method = first;
    root = watchdogBridgeIsPlainObject(second) ? second : {};
  } else if (watchdogBridgeIsPlainObject(first)) {
    root = first;
    if (typeof second === 'string') method = second;
  } else {
    return null;
  }
  let payload = root;
  const unwrapParams = (node) => {
    if (watchdogBridgeIsPlainObject(node?.params) && node.type === undefined && node.kind === undefined) return node.params;
    return node;
  };
  payload = unwrapParams(payload);
  if (watchdogBridgeIsPlainObject(payload?.event) && payload.type === undefined && payload.kind === undefined) {
    payload = unwrapParams(payload.event);
  }
  const params = unwrapParams(payload);
  let type = watchdogBridgeFirstText(params.type, params.kind, payload.type, payload.kind, root.type, root.kind);
  if (!type && method !== '' && method !== 'event') type = method;
  if (!type && typeof payload.method === 'string' && payload.method !== 'event') type = payload.method;
  if (!type && typeof root.method === 'string' && root.method !== 'event') type = root.method;
  return { type: String(type || ''), params, payload, root };
}

// T608 (I-337)：仅会改变「终端存在 / 地址 / 名字 / 标签」或全量同步的 herdr 事件才直接调度席位缓存刷新；
// status（非 null）与 turn 事件最多每 2 秒轻量 stat 一次登记表与各项目 roster.md，有变更才调度刷新（不读内容）；
// title / size / foreground / keep 等高频事件直接忽略。
const WATCHDOG_BRIDGE_REFRESH_EVENT_TYPES = new Set([
  'created',
  'restarted',
  'labels',
  'renamed',
  'name',
  'missed',
]);
const WATCHDOG_BRIDGE_STAT_CHECK_EVENT_TYPES = new Set([
  'status',
  'turn',
]);

function extractWatchdogBridgeTermId({ params, payload }) {
  const sources = [params, payload, params?.data, payload?.data].filter(watchdogBridgeIsPlainObject);
  const keys = ['terminal', 'terminal_id', 'terminalId', 'address', 'pane', 'pane_id', 'id', 'name'];
  for (const source of sources) {
    for (const key of keys) {
      const value = watchdogBridgeTermIdFromValue(source[key]);
      if (value) return value;
    }
  }
  return '';
}

function watchdogBridgeSnapshotList(value) {
  if (Array.isArray(value)) return value;
  if (watchdogBridgeIsPlainObject(value)) {
    if (Array.isArray(value.terminals)) return value.terminals;
    if (Array.isArray(value.sessions)) return value.sessions;
    if (Array.isArray(value.snapshots)) return value.snapshots;
  }
  return [];
}

function watchdogBridgeTerminalIdentifiers(term) {
  if (typeof term === 'string' || typeof term === 'number') {
    const value = watchdogBridgeFirstText(term);
    return value ? [value] : [];
  }
  if (!watchdogBridgeIsPlainObject(term)) return [];
  const keys = ['hcTerm', 'id', 'name', 'address', 'pane_id', 'terminal_id', 'terminal', 'terminalId', 'pane', 'term', 'termId', 'hcTerminal'];
  const out = [];
  const seen = new Set();
  for (const key of keys) {
    const value = watchdogBridgeTermIdFromValue(term[key]);
    if (value && !seen.has(value)) {
      seen.add(value);
      out.push(value);
    }
  }
  return out;
}

function extractWatchdogBridgeTermIds(normalized) {
  const { params, payload } = normalized || {};
  const sources = [params, payload, params?.data, payload?.data].filter(watchdogBridgeIsPlainObject);
  const keys = ['terminal', 'terminal_id', 'terminalId', 'address', 'pane', 'pane_id', 'id', 'name'];
  const out = [];
  const seen = new Set();
  for (const source of sources) {
    for (const key of keys) {
      const value = watchdogBridgeTermIdFromValue(source[key]);
      if (value && !seen.has(value)) {
        seen.add(value);
        out.push(value);
      }
    }
  }
  return out;
}

/**
 * 看门狗事件提速桥（I-270）：herdr 终端 exited/finished/lost/removed 或 status 新状态为 null 时，
 * 若该终端命中已登记项目在职席位，按项目独立防抖（debounceMs）+ 最小间隔（minIntervalMs）调 triggerTick。
 * 订阅方式与 createEventDrivenCourierBridge 同源：优先 subscribe(listener)（返回退订函数），
 * 其次 on('event', listener) / onEvent(listener)；stop() 时正确解绑并清全部挂起定时器。
 */
export function createEventDrivenWatchdogBridge({ herdrClient, triggerTick, findSeatByTerminal, getTerminalsSnapshot, isProjectRegistered, debounceMs = 3000, minIntervalMs = 10000, cacheRefreshMinIntervalMs = 1000, rosterStatMinIntervalMs = 2000, now = () => Date.now() } = {}) {
  const debounce = Math.max(0, Number(debounceMs) || 0);
  const minInterval = Math.max(0, Number(minIntervalMs) || 0);
  const refreshMinInterval = Math.max(0, Number(cacheRefreshMinIntervalMs) || 0);
  const rosterStatMinInterval = Math.max(0, Number(rosterStatMinIntervalMs) || 0);
  const clock = typeof now === 'function' ? now : () => Date.now();
  const tickFn = typeof triggerTick === 'function' ? triggerTick : triggerProjectWatchdogTick;
  const useBatchSeatIndex = !findSeatByTerminal || findSeatByTerminal === findActiveSeatByTerminalAsync;
  const perProject = new Map();
  const terminalSeatCache = new Map();
  let stopped = false;
  let unsubscribeDone = false;
  let eventTriggeredTicks = 0;
  let scheduledTicks = 0;
  let lastEventAt = null;
  let lastEventKind = null;
  let lastProjectDir = null;
  let refreshInFlight = null;
  let refreshPending = false;
  let refreshTimer = null;
  let lastRefreshAt = 0;
  let watchedConfigPaths = [];
  let watchedStatFingerprints = new Map();
  let statCheckInFlight = false;
  let lastStatCheckAt = 0;

  const safeNow = () => {
    try {
      const value = Number(clock());
      return Number.isFinite(value) ? value : Date.now();
    } catch {
      return Date.now();
    }
  };

  function normalizeProjectDirForRegistry(dir) {
    if (typeof dir !== 'string' || dir.trim() === '') return '';
    const abs = resolve(dir.trim());
    try { return existsSync(abs) ? realpathSync(abs) : abs; } catch { return abs; }
  }

  async function isProjectCurrentlyRegistered(projectDir) {
    if (!projectDir) return false;
    if (typeof isProjectRegistered === 'function') {
      try { return Boolean(await isProjectRegistered(projectDir)); } catch { return false; }
    }
    try {
      const targetNorm = normalizeProjectDirForRegistry(projectDir);
      const targetAbs = resolve(projectDir);
      const rows = readWatchdogRegistry();
      if (!Array.isArray(rows)) return false;
      return rows.some((row) => {
        const rawDir = typeof row?.dir === 'string' ? row.dir.trim() : '';
        if (!rawDir) return false;
        return resolve(rawDir) === targetAbs || normalizeProjectDirForRegistry(rawDir) === targetNorm;
      });
    } catch {
      return false;
    }
  }

  function evictProjectFromSeatCache(projectDir) {
    if (!projectDir) return;
    const targetAbs = resolve(projectDir);
    for (const [key, value] of [...terminalSeatCache.entries()]) {
      const dir = hitProjectDir(value);
      if (dir && resolve(dir) === targetAbs) terminalSeatCache.delete(key);
    }
  }

  function scheduleProjectTick(projectDir) {
    if (stopped || !projectDir) return;
    let state = perProject.get(projectDir);
    if (!state) {
      state = { timer: null, lastTriggeredAt: null };
      perProject.set(projectDir, state);
    }
    if (state.timer) {
      clearTimeout(state.timer);
      state.timer = null;
    }
    let delay = debounce;
    if (state.lastTriggeredAt !== null && state.lastTriggeredAt !== undefined) {
      const elapsed = safeNow() - state.lastTriggeredAt;
      if (elapsed < minInterval) delay = Math.max(debounceMs, minIntervalMs - elapsed);
    }
    scheduledTicks += 1;
    state.timer = setTimeout(async () => {
      state.timer = null;
      if (stopped) return;
      if (!(await isProjectCurrentlyRegistered(projectDir))) {
        evictProjectFromSeatCache(projectDir);
        return;
      }
      if (stopped) return;
      state.lastTriggeredAt = safeNow();
      eventTriggeredTicks += 1;
      lastProjectDir = projectDir;
      try {
        const result = tickFn(projectDir);
        if (result && typeof result.catch === 'function') result.catch(() => { /* tick 失败不影响事件循环 */ });
      } catch { /* tick 抛错不影响事件循环 */ }
    }, delay);
    state.timer.unref?.();
  }

  async function fetchTerminalsSnapshot() {
    try {
      const raw = typeof getTerminalsSnapshot === 'function'
        ? await getTerminalsSnapshot()
        : await getLiveTerminalsSnapshot();
      return watchdogBridgeSnapshotList(raw);
    } catch {
      return [];
    }
  }

  async function findSeatForTerminalId(termId, terminalsSnapshot) {
    try {
      const hit = typeof findSeatByTerminal === 'function'
        ? await findSeatByTerminal(termId, { terminalsSnapshot })
        : await findActiveSeatByTerminalAsync(termId, { terminalsSnapshot });
      return hit || null;
    } catch {
      return null;
    }
  }

  function hitProjectDir(hit) {
    const dir = hit?.projectDir || hit?.dir || hit?.projectRoot || hit?.workspace?.dir || null;
    return dir ? String(dir) : null;
  }

  function rosterConfirmsCachedSeat(cached, termId) {
    const projectDir = hitProjectDir(cached);
    if (!projectDir) return null;
    if (!existsSync(join(projectDir, 'ledger', 'roster.md'))) return null;
    const cachedMember = cached?.member && typeof cached.member === 'object' ? cached.member : null;
    const cachedNameRaw = cachedMember?.name ?? cachedMember?.role ?? null;
    const cachedName = typeof cachedNameRaw === 'string' ? cachedNameRaw.trim() : '';
    const hcRaw = cachedMember?.hcTerm;
    const hcTerm = typeof hcRaw === 'string' ? hcRaw.trim() : '';
    const target = hcTerm && hcTerm !== '—' && hcTerm !== '-' ? hcTerm : String(termId || '').trim();
    if (!target || target === '—' || target === '-') return false;
    let members;
    try {
      members = parseRoster(projectDir)?.members;
    } catch {
      return null;
    }
    if (!Array.isArray(members)) return null;
    return members.some((m) => {
      if (String(m?.hcTerm ?? '').trim() !== target) return false;
      if (cachedName) {
        const memberName = String(m?.name ?? m?.role ?? '').trim();
        if (memberName && memberName !== cachedName) return false;
      }
      return true;
    });
  }

  async function confirmCachedSeatStillActive(cached, termId) {
    const rosterResult = rosterConfirmsCachedSeat(cached, termId);
    if (rosterResult !== null) return rosterResult;
    const cachedMember = cached?.member && typeof cached.member === 'object' ? cached.member : null;
    const hcRaw = cachedMember?.hcTerm;
    const hcTerm = typeof hcRaw === 'string' ? hcRaw.trim() : '';
    const target = hcTerm && hcTerm !== '—' && hcTerm !== '-' ? hcTerm : String(termId || '').trim();
    if (!target) return false;
    const cachedDir = hitProjectDir(cached);
    const acceptHit = (candidate) => {
      if (!hitProjectDir(candidate)) return false;
      const candidateDir = hitProjectDir(candidate);
      return !(cachedDir && candidateDir && cachedDir !== candidateDir);
    };
    const hit = await findSeatForTerminalId(cached.member?.hcTerm, []);
    if (acceptHit(hit)) return true;
    if (target !== String(cached.member?.hcTerm ?? '').trim()) {
      const hitByTermId = await findSeatForTerminalId(target, []);
      if (acceptHit(hitByTermId)) return true;
    }
    return false;
  }

  async function statFileFingerprint(filePath) {
    try {
      const st = await fsStatAsync(filePath);
      return `${st.ino}:${st.mtimeMs}:${st.size}`;
    } catch {
      return 'missing';
    }
  }

  async function recordWatchedStatFingerprints(paths) {
    const unique = [...new Set(paths.filter((p) => typeof p === 'string' && p.length > 0))];
    const nextMap = new Map();
    for (const p of unique) {
      if (stopped) return;
      nextMap.set(p, await statFileFingerprint(p));
    }
    if (stopped) return;
    watchedConfigPaths = unique;
    watchedStatFingerprints = nextMap;
  }

  function maybeCheckRosterStatOnHeartbeatEvent() {
    if (stopped || statCheckInFlight || refreshInFlight || watchedConfigPaths.length === 0) return;
    const nowMs = safeNow();
    if (lastStatCheckAt > 0 && nowMs - lastStatCheckAt < rosterStatMinInterval) return;
    lastStatCheckAt = nowMs;
    statCheckInFlight = true;
    void (async () => {
      try {
        for (const p of watchedConfigPaths) {
          if (stopped) return;
          const cur = await statFileFingerprint(p);
          if (cur !== watchedStatFingerprints.get(p)) {
            scheduleSeatCacheRefresh();
            return;
          }
        }
      } finally {
        statCheckInFlight = false;
      }
    })();
  }

  async function refreshSeatCache(snapshot) {
    let terminalsSnapshot;
    if (snapshot === undefined) {
      terminalsSnapshot = await fetchTerminalsSnapshot();
    } else if (typeof snapshot === 'function') {
      try { terminalsSnapshot = watchdogBridgeSnapshotList(await snapshot()); } catch { terminalsSnapshot = []; }
    } else if (snapshot && typeof snapshot.then === 'function') {
      try { terminalsSnapshot = watchdogBridgeSnapshotList(await snapshot); } catch { terminalsSnapshot = []; }
    } else {
      terminalsSnapshot = watchdogBridgeSnapshotList(snapshot);
    }
    if (stopped) return terminalSeatCache;
    const nextCache = new Map();
    const nextWatchedPaths = new Set();
    if (useBatchSeatIndex) {
      // T608 (I-337)：单次读取登记表与每个项目 roster.md，建内存索引后批量匹配全部终端
      const batchHits = await findActiveSeatsForSnapshotAsync(terminalsSnapshot, { outWatchedPaths: nextWatchedPaths });
      if (stopped) return terminalSeatCache;
      for (const [identifier, hit] of batchHits) {
        const projectDir = hitProjectDir(hit);
        if (!projectDir) continue;
        nextCache.set(identifier, {
          projectDir,
          workspaceId: hit.workspaceId ?? hit.workspace?.id ?? null,
          member: hit.member ?? hit,
        });
      }
    } else {
      let processed = 0;
      for (const term of terminalsSnapshot) {
        if (stopped) return terminalSeatCache;
        if (processed > 0 && processed % 16 === 0) {
          await new Promise((r) => setImmediate(r));
          if (stopped) return terminalSeatCache;
        }
        processed += 1;
        const identifiers = watchdogBridgeTerminalIdentifiers(term);
        if (identifiers.length === 0) continue;
        let hit = null;
        for (const identifier of identifiers) {
          hit = await findSeatForTerminalId(identifier, terminalsSnapshot);
          if (hitProjectDir(hit)) break;
          hit = null;
        }
        if (!hit || !hitProjectDir(hit)) continue;
        const projectDir = hitProjectDir(hit);
        nextWatchedPaths.add(join(projectDir, 'ledger', 'roster.md'));
        const cached = {
          projectDir,
          workspaceId: hit.workspaceId ?? hit.workspace?.id ?? null,
          member: hit.member ?? hit,
        };
        for (const identifier of identifiers) nextCache.set(identifier, cached);
      }
    }
    if (stopped) return terminalSeatCache;
    terminalSeatCache.clear();
    for (const [k, v] of nextCache) terminalSeatCache.set(k, v);
    lastRefreshAt = safeNow();
    await recordWatchedStatFingerprints([...nextWatchedPaths]);
    return terminalSeatCache;
  }

  function scheduleSeatCacheRefresh() {
    if (stopped) return;
    if (refreshInFlight) {
      refreshPending = true;
      return;
    }
    const elapsed = lastRefreshAt > 0 ? Math.max(0, safeNow() - lastRefreshAt) : refreshMinInterval;
    if (lastRefreshAt > 0 && elapsed < refreshMinInterval) {
      refreshPending = true;
      if (!refreshTimer) {
        const waitMs = Math.max(1, refreshMinInterval - elapsed);
        refreshTimer = setTimeout(() => {
          refreshTimer = null;
          if (stopped || !refreshPending) return;
          refreshPending = false;
          runCoalescedSeatCacheRefresh();
        }, waitMs);
        refreshTimer.unref?.();
      }
      return;
    }
    runCoalescedSeatCacheRefresh();
  }

  function runCoalescedSeatCacheRefresh() {
    if (stopped || refreshInFlight) return;
    refreshInFlight = (async () => {
      // 让出当前微任务队列，避免在事件派发同步帧内抢占网络与定时器
      await new Promise((r) => setImmediate(r));
      if (stopped) return;
      await refreshSeatCache();
    })().catch(() => { /* 刷新失败由后续事件补齐 */ }).finally(() => {
      refreshInFlight = null;
      if (stopped) {
        refreshPending = false;
        return;
      }
      if (refreshPending) {
        refreshPending = false;
        scheduleSeatCacheRefresh();
      }
    });
  }

  async function onHerdrEvent(...args) {
    if (stopped) return;
    try {
      const normalized = normalizeWatchdogBridgeEvent(args);
      if (!normalized) return;
      const { type, params, payload } = normalized;
      const isTerminalGone = type === 'exited' || type === 'finished' || type === 'lost' || type === 'removed';
      const isStatusCleared = type === 'status' && (
        params.status === null || params.to === null || params.value === null
        || params.data?.status === null || params.data?.to === null || params.data?.value === null
        || payload?.status === null || payload?.data?.status === null
      );
      if (!isTerminalGone && !isStatusCleared) {
        // 白名单事件直接合并调度刷新；status(非null)/turn 最多每 2 秒异步 stat 登记表与 roster.md，有变才刷新；
        // title / size / foreground / keep 等直接忽略，零 stat、零快照、零读盘。
        if (WATCHDOG_BRIDGE_REFRESH_EVENT_TYPES.has(type)) {
          scheduleSeatCacheRefresh();
        } else if (WATCHDOG_BRIDGE_STAT_CHECK_EVENT_TYPES.has(type)) {
          maybeCheckRosterStatOnHeartbeatEvent();
        }
        return;
      }
      // 触发事件（removed/exited/finished/lost/status:null）：绝不先刷新/清空缓存，
      // 否则 L1 已删终端快照后仅带地址的事件将无从回查缓存命中在职席位。
      let terminalsSnapshot = [];
      try {
        terminalsSnapshot = typeof getTerminalsSnapshot === 'function'
          ? watchdogBridgeSnapshotList(await getTerminalsSnapshot())
          : watchdogBridgeSnapshotList(await getLiveTerminalsSnapshot());
      } catch {
        terminalsSnapshot = [];
      }
      if (stopped) return;
      const termIds = extractWatchdogBridgeTermIds(normalized);
      if (termIds.length === 0) return;
      lastEventAt = safeNow();
      lastEventKind = type;
      for (const termId of termIds) {
        let hit = await findSeatForTerminalId(termId, terminalsSnapshot);
        let fromCache = false;
        if (!hitProjectDir(hit)) {
          const cached = terminalSeatCache.get(termId) || null;
          if (cached) {
            const stillActive = await confirmCachedSeatStillActive(cached, termId);
            if (!stillActive) {
              for (const [cachedKey, cachedValue] of [...terminalSeatCache.entries()]) {
                if (cachedValue === cached) terminalSeatCache.delete(cachedKey);
              }
              terminalSeatCache.delete(termId);
              continue;
            }
            hit = cached;
            fromCache = true;
          }
        }
        const projectDir = hitProjectDir(hit);
        if (!projectDir || stopped) continue;
        // C505：触发前校验项目目录当前仍在 projects.json 登记中（缓存命中与正常匹配两条路径统一校验）；
        // 已移出/注销的项目（即使磁盘 roster.md 仍在）一律 0 次 tick 并清缓存。
        if (!(await isProjectCurrentlyRegistered(projectDir))) {
          evictProjectFromSeatCache(projectDir);
          continue;
        }
        if (!fromCache) {
          terminalSeatCache.set(termId, {
            projectDir,
            workspaceId: hit.workspaceId ?? hit.workspace?.id ?? null,
            member: hit.member ?? hit,
          });
        }
        scheduleProjectTick(projectDir);
        break;
      }
    } catch { /* 事件处理异常绝不冒泡 */ }
  }

  let unsubscribe = null;
  let subscribeVia = null;
  const attachAttempts = [
    () => {
      if (typeof herdrClient?.subscribe === 'function') {
        const result = herdrClient.subscribe(onHerdrEvent);
        subscribeVia = 'subscribe';
        if (typeof result === 'function') unsubscribe = result;
        return true;
      }
      return false;
    },
    () => {
      if (typeof herdrClient?.on === 'function') {
        subscribeVia = 'on';
        if (herdrClient.on.length >= 2) herdrClient.on('event', onHerdrEvent);
        else herdrClient.on(onHerdrEvent);
        return true;
      }
      return false;
    },
    () => {
      if (typeof herdrClient?.onEvent === 'function') {
        const result = herdrClient.onEvent(onHerdrEvent);
        subscribeVia = 'onEvent';
        if (typeof result === 'function') unsubscribe = result;
        return true;
      }
      return false;
    },
    () => {
      if (typeof herdrClient?.addEventListener === 'function') {
        herdrClient.addEventListener('event', onHerdrEvent);
        subscribeVia = 'addEventListener';
        return true;
      }
      return false;
    },
  ];
  for (const attempt of attachAttempts) {
    if (subscribeVia) break;
    try { attempt(); } catch { /* 下一种订阅方式继续尝试 */ }
  }

  // 构造时立即用最新快照预热席位缓存（异步执行，失败静默；不阻塞构造与事件循环）。
  void refreshSeatCache().catch(() => { /* 预热失败由后续事件刷新补齐 */ });

  function stop() {
    if (stopped && unsubscribeDone) return;
    stopped = true;
    refreshPending = false;
    if (refreshTimer) {
      try { clearTimeout(refreshTimer); } catch { /* ignore */ }
      refreshTimer = null;
    }
    for (const state of perProject.values()) {
      if (state?.timer) {
        try { clearTimeout(state.timer); } catch { /* ignore */ }
        state.timer = null;
      }
    }
    perProject.clear();
    terminalSeatCache.clear();
    if (unsubscribeDone) return;
    unsubscribeDone = true;
    try {
      if (typeof unsubscribe === 'function') unsubscribe();
    } catch { /* 解绑失败不影响停机 */ }
    try {
      if (subscribeVia === 'on') {
        if (herdrClient?.on?.length >= 2) {
          if (typeof herdrClient?.off === 'function') herdrClient.off('event', onHerdrEvent);
          else if (typeof herdrClient?.removeListener === 'function') herdrClient.removeListener('event', onHerdrEvent);
        } else if (typeof herdrClient?.off === 'function') {
          herdrClient.off(onHerdrEvent);
        } else if (typeof herdrClient?.removeListener === 'function') {
          herdrClient.removeListener(onHerdrEvent);
        }
      } else if (subscribeVia === 'onEvent') {
        if (typeof herdrClient?.offEvent === 'function') herdrClient.offEvent(onHerdrEvent);
        else if (typeof herdrClient?.off === 'function') herdrClient.off('event', onHerdrEvent);
        else if (typeof herdrClient?.removeListener === 'function') herdrClient.removeListener('event', onHerdrEvent);
      } else if (subscribeVia === 'addEventListener') {
        if (typeof herdrClient?.removeEventListener === 'function') herdrClient.removeEventListener('event', onHerdrEvent);
      }
    } catch { /* 解绑失败不影响停机 */ }
  }

  function getMetrics() {
    return {
      eventTriggeredTicks,
      scheduledTicks,
      lastEventAt,
      lastEventKind,
      lastProjectDir,
      pendingProjects: perProject.size,
    };
  }

  return { stop, getMetrics, refreshSeatCache, terminalSeatCache };
}

/** 运维脚本同源执行器别名：透传 core/l2/ops-runner 的 runGlobalScriptOp（本文件既有导入）。 */
async function runOpsExec(options = {}) {
  return runGlobalScriptOp(options);
}

/** 异步拉起 rotate.mjs（剥离 HC_TERMINAL_ID 以宿主 human 身份）；透传 runRotateChild 的超时收割语义。 */
async function runRotateAsync(args, cwd, env, timeoutMs = 30_000) {
  return runRotateChild(args, cwd, env ?? buildRotateChildEnv(), timeoutMs);
}

const WORKSPACE_SEAT_NAME_RE = /^[A-Za-z0-9_-]+$/;
const WORKSPACE_KIND_PATH_RE = /^\/_portal\/api\/workspaces\/([^/]+)\/kind$/;
const WORKSPACE_ID_PATH_RE = /^\/_portal\/api\/workspaces\/([^/]+)$/;

function pickWorkspaceBodyFields(body, keys) {
  const src = body && typeof body === 'object' && !Array.isArray(body) ? body : {};
  const out = {};
  for (const key of keys) {
    if (Object.prototype.hasOwnProperty.call(src, key)) out[key] = src[key];
  }
  return out;
}

function findWorkspaceRecord(workspaceId) {
  const id = String(workspaceId ?? '').trim();
  if (!id) return null;
  try {
    const store = readWorkspacesStore();
    const list = Array.isArray(store?.workspaces) ? store.workspaces : [];
    return list.find((ws) => String(ws?.id ?? '') === id) ?? null;
  } catch {
    return null;
  }
}

async function readWorkspaceJsonBody(req, json) {
  try {
    return { body: await readBody(req) };
  } catch (err) {
    if (err?.statusCode === 413 || err?.code === 'payload_too_large') {
      json(413, { error: err.message || '请求体超过大小限制', code: 'payload_too_large' });
    } else {
      json(400, { error: '非法 JSON 请求体' });
    }
    return { done: true };
  }
}

/**
 * 阶段 131 S1b：/_portal/api/workspaces*、/_portal/api/seat/revive、/_portal/api/rotate/cancel。
 * 非 GET：同源校验 + Content-Type 含 application/json（DELETE 无体时只在显式声明了非 JSON 类型才拦）
 * + 设备鉴权（verifyPortalAuth）+ watch 角色 403；GET 仅鉴权（watch 放行）。
 */
async function handlePortalWorkspacesApi(req, _res, json, pathname) {
  const method = String(req.method || 'GET').toUpperCase();
  if (method !== 'GET' && method !== 'HEAD' && method !== 'OPTIONS') {
    const og = checkSameOrigin(req);
    if (!og.ok) return json(403, { error: og.reason, code: 'invalid_origin' });
    const ct = String(req.headers['content-type'] || '').toLowerCase();
    const contentTypeApplies = method !== 'DELETE' || ct.trim() !== '';
    if (contentTypeApplies && !ct.includes('application/json')) {
      return json(415, { error: '请求必须携带 Content-Type: application/json', code: 'unsupported_media_type' });
    }
  }
  const auth = await verifyPortalAuth(req);
  if (!auth.authenticated) {
    return json(401, { error: '未鉴权：请先完成门户设备白名单认证', code: 'unauthorized' });
  }
  if (method !== 'GET' && method !== 'HEAD' && method !== 'OPTIONS' && auth.role === 'watch') {
    return json(403, { error: '只读观察设备无权修改工作区', code: 'forbidden_watch_role' });
  }

  if (pathname === '/_portal/api/workspaces') {
    if (method === 'GET') {
      try { await reconcileWorkspacesWithProjectsAsync(); } catch { /* 对账失败回落既有登记簿直读 */ }
      const terminalsSnapshot = await getLiveTerminalsSnapshot();
      const workspaces = await listWorkspacesEnrichedAsync({ terminalsSnapshot });
      return json(200, { workspaces });
    }
    if (method === 'POST') {
      const parsed = await readWorkspaceJsonBody(req, json);
      if (parsed.done) return true;
      const cleanBody = pickWorkspaceBodyFields(parsed.body, ['dir', 'parent', 'folderName', 'kind', 'name', 'confirmBak', 'reuseProject']);
      const result = await createWorkspaceAsync(cleanBody);
      if (result?.ok && result.workspace?.kind === 'project') {
        triggerProjectWatchdogTick(result.workspace.dir);
      }
      return json(result?.ok ? 200 : (result?.status || 500), result);
    }
    return json(405, { error: '仅支持 GET / POST' });
  }

  if (pathname === '/_portal/api/workspaces/preflight') {
    if (method !== 'POST') return json(405, { error: '仅支持 POST' });
    const parsed = await readWorkspaceJsonBody(req, json);
    if (parsed.done) return true;
    const cleanBody = pickWorkspaceBodyFields(parsed.body, ['dir', 'parent', 'folderName', 'kind']);
    const result = await preflightWorkspaceAsync(cleanBody);
    return json(result?.ok ? 200 : (result?.status || 400), result);
  }

  const kindMatch = WORKSPACE_KIND_PATH_RE.exec(pathname);
  if (kindMatch) {
    if (method !== 'POST') return json(405, { error: '仅支持 POST' });
    let id = kindMatch[1];
    try { id = decodeURIComponent(kindMatch[1]); } catch { return json(400, { error: '非法 id', code: 'invalid_id' }); }
    const parsed = await readWorkspaceJsonBody(req, json);
    if (parsed.done) return true;
    const prevKind = findWorkspaceRecord(id)?.kind ?? null;
    const cleanBody = pickWorkspaceBodyFields(parsed.body, ['kind', 'confirmBak', 'force', 'reuseProject']);
    const terminalsSnapshot = await getLiveTerminalsSnapshot();
    const result = await changeWorkspaceKindAsync(id, cleanBody, { terminalsSnapshot });
    if (result?.ok && result.workspace?.dir) {
      if (prevKind === 'project' && result.workspace.kind === 'chat') {
        cancelProjectWatchdogTick(result.workspace.dir);
      } else if (prevKind === 'chat' && result.workspace.kind === 'project') {
        triggerProjectWatchdogTick(result.workspace.dir);
      } else if (!prevKind && cleanBody?.kind === 'chat' && result.workspace.kind === 'chat') {
        cancelProjectWatchdogTick(result.workspace.dir);
      } else if (!prevKind && cleanBody?.kind === 'project' && result.workspace.kind === 'project') {
        triggerProjectWatchdogTick(result.workspace.dir);
      }
    }
    return json(result?.ok ? 200 : (result?.status || 500), result);
  }

  const workspaceIdMatch = WORKSPACE_ID_PATH_RE.exec(pathname);
  if (workspaceIdMatch) {
    let id = workspaceIdMatch[1];
    try { id = decodeURIComponent(workspaceIdMatch[1]); } catch { return json(400, { error: '非法 id', code: 'invalid_id' }); }
    if (method === 'PATCH') {
      const parsed = await readWorkspaceJsonBody(req, json);
      if (parsed.done) return true;
      const cleanBody = pickWorkspaceBodyFields(parsed.body, ['name', 'pinned', 'order']);
      const result = await updateWorkspaceAsync(id, cleanBody);
      return json(result?.ok ? 200 : (result?.status || 500), result);
    }
    if (method === 'DELETE') {
      const prevKind = findWorkspaceRecord(id)?.kind ?? null;
      const terminalsSnapshot = await getLiveTerminalsSnapshot();
      const result = await deleteWorkspaceAsync(id, { terminalsSnapshot });
      if (result?.ok && (result.workspace?.kind === 'project' || prevKind === 'project') && result.dir) {
        cancelProjectWatchdogTick(result.dir);
      }
      return json(result?.ok ? 200 : (result?.status || 500), result);
    }
    return json(405, { error: '仅支持 PATCH / DELETE' });
  }

  if (pathname === '/_portal/api/seat/revive') {
    if (method !== 'POST') return json(405, { error: '仅支持 POST' });
    const parsed = await readWorkspaceJsonBody(req, json);
    if (parsed.done) return true;
    const body = parsed.body && typeof parsed.body === 'object' ? parsed.body : {};
    const workspaceId = String(body.workspaceId ?? '').trim();
    const ws = findWorkspaceRecord(workspaceId);
    if (!ws) return json(404, { error: '工作区不存在', code: 'not_found', workspaceId });
    if (ws.kind !== 'project') return json(400, { error: '仅项目型工作区可复活席位', code: 'not_project', workspaceId });
    const name = String(body.name ?? '').trim();
    if (!WORKSPACE_SEAT_NAME_RE.test(name)) {
      return json(400, { error: 'name 非法：仅允许 [A-Za-z0-9_-]+', code: 'invalid_name', workspaceId });
    }
    try {
      const opRes = await runOpsExec({
        op: 'revive',
        args: [name, '--project-root', ws.dir],
        projectRoot: ws.dir,
        cwd: ws.dir,
        env: process.env,
        caller: null,
      });
      const stdout = opRes?.stdout ?? '';
      const stderr = opRes?.stderr ?? '';
      if (opRes?.exitCode === 0) {
        return json(200, { ok: true, workspaceId, name, exitCode: 0, stdout, stderr });
      }
      return json(502, {
        ok: false,
        error: String(stderr).trim() || 'revive 执行失败',
        code: 'revive_failed',
        workspaceId,
        name,
        exitCode: opRes?.exitCode ?? -1,
        stdout,
        stderr,
      });
    } catch (e) {
      return json(502, {
        ok: false,
        error: String(e?.message ?? e),
        code: e?.code || 'revive_failed',
        workspaceId,
        name,
        exitCode: e?.exitCode ?? -1,
        stdout: e?.stdout ?? '',
        stderr: e?.stderr ?? '',
      });
    }
  }

  if (pathname === '/_portal/api/rotate/cancel') {
    if (method !== 'POST') return json(405, { error: '仅支持 POST' });
    const parsed = await readWorkspaceJsonBody(req, json);
    if (parsed.done) return true;
    const body = parsed.body && typeof parsed.body === 'object' ? parsed.body : {};
    const workspaceId = String(body.workspaceId ?? '').trim();
    const ws = findWorkspaceRecord(workspaceId);
    if (!ws) return json(404, { error: '工作区不存在', code: 'not_found', workspaceId });
    if (ws.kind !== 'project') return json(400, { error: '仅项目型工作区可取消会话新生', code: 'not_project', workspaceId });
    const name = String(body.name ?? '').trim();
    if (!WORKSPACE_SEAT_NAME_RE.test(name)) {
      return json(400, { error: 'name 非法：仅允许 [A-Za-z0-9_-]+', code: 'invalid_name', workspaceId });
    }
    let mode = 'M';
    try { mode = readProject(ws.dir)?.mode || 'M'; } catch { mode = 'M'; }
    const rotateScript = resolveRotateScriptPath(ws.dir, mode);
    const r = await runRotateAsync([rotateScript, name, '--project-root', ws.dir, '--cancel'], ws.dir, buildRotateChildEnv(), 30_000);
    if (r.spawnError) {
      return json(502, {
        ok: false,
        error: `rotate.mjs --cancel 执行失败：${r.spawnError.message}`,
        code: 'rotate_spawn_failed',
        workspaceId,
        name,
        exitCode: r.exitCode ?? -1,
        stdout: r.stdout ?? '',
        stderr: r.stderr ?? '',
      });
    }
    if (r.timedOut) {
      return json(502, {
        ok: false,
        error: 'rotate.mjs --cancel 超过 30s 未退出，已 SIGTERM/SIGKILL 终止',
        code: 'rotate_spawn_failed',
        workspaceId,
        name,
        exitCode: r.exitCode ?? -1,
        stdout: r.stdout ?? '',
        stderr: r.stderr ?? '',
        timeout: true,
      });
    }
    if (r.exitCode !== 0) {
      return json(502, {
        ok: false,
        error: String(r.stderr ?? '').trim() || 'rotate.mjs --cancel 执行失败',
        code: 'rotate_cancel_failed',
        workspaceId,
        name,
        exitCode: r.exitCode ?? -1,
        stdout: r.stdout ?? '',
        stderr: r.stderr ?? '',
      });
    }
    return json(200, { ok: true, workspaceId, name, stdout: r.stdout ?? '' });
  }

  return json(404, { error: 'not found' });
}

/**
 * 阶段 133 · S2a：GET /_portal/api/sessions/preview?ids=agent:id,pureId
 * 历史会话首句/尾句只读预览（与 /_portal/api/workspaces 同级门户鉴权链）：
 * 未鉴权 401；非 GET 405；ids 空返回空预览；非法 id 400；软链逃逸 403；正常 200。
 */
async function handlePortalSessionPreviewApi(req, _res, json, url) {
  const method = String(req.method || 'GET').toUpperCase();
  const auth = await verifyPortalAuth(req);
  if (!auth.authenticated) {
    return json(401, { error: '未鉴权：请先完成门户设备白名单认证', code: 'unauthorized' });
  }
  if (method !== 'GET') {
    return json(405, { ok: false, error: '仅支持 GET', code: 'method_not_allowed' });
  }
  const parsed = parseSessionPreviewIdsParam(url.searchParams.getAll('ids'));
  if (!parsed.ok) {
    return json(400, { ok: false, code: parsed.code || 'invalid_session_id', error: parsed.error || 'session id 非法' });
  }
  try {
    const result = await readSessionPreviews(parsed.items, { homeDir: homedir() });
    return json(200, { ok: true, previews: result.previews });
  } catch (e) {
    if (e?.code === 'forbidden_path') {
      return json(403, { ok: false, code: 'forbidden_path', error: String(e?.message ?? '会话文件路径越界，已拒绝读取') });
    }
    if (e?.code === 'invalid_session_id') {
      return json(400, { ok: false, code: 'invalid_session_id', error: String(e?.message ?? 'session id 非法') });
    }
    return json(500, { ok: false, code: e?.code || 'session_preview_failed', error: String(e?.message ?? e) });
  }
}

/**
 * 阶段 135 · S3a：GET/PUT /_portal/api/launch-defaults —— 全局启动默认配置（launch-defaults.json）。
 * 与 workspaces / sessions/preview 同级门户鉴权链：未鉴权 401；GET 允许只读（含 watch）；
 * PUT 阻断 watch（403 forbidden_watch_role），并经同源 + Content-Type: application/json 守卫后
 * 严格校验 JSON 体（非法 400、超限 413），成功回最新保存配置本身 { version, agents }；
 * 其余方法 405。路径每次请求经 launch-defaults 模块按 process.env 动态解析，
 * 跟随 CODINGHUB_PROJECTS_FILE 所在目录，绝不缓存构造期路径。
 */
async function handlePortalLaunchDefaultsApi(req, _res, json) {
  const method = String(req.method || 'GET').toUpperCase();
  const auth = await verifyPortalAuth(req);
  if (!auth.authenticated) {
    return json(401, { ok: false, error: '未鉴权：请先完成门户设备白名单认证', code: 'unauthorized' });
  }
  if (method !== 'GET' && method !== 'PUT') {
    return json(405, { ok: false, error: '仅支持 GET / PUT', code: 'method_not_allowed' });
  }
  if (method === 'GET') {
    try {
      return json(200, readLaunchDefaults(process.env));
    } catch (e) {
      return json(500, { ok: false, code: e?.code || 'launch_defaults_read_failed', error: String(e?.message ?? e) });
    }
  }
  // PUT
  if (auth.role === 'watch') {
    return json(403, { ok: false, error: '只读观察设备无权修改全局启动默认配置', code: 'forbidden_watch_role' });
  }
  const og = checkSameOrigin(req);
  if (!og.ok) return json(403, { ok: false, error: og.reason, code: 'invalid_origin' });
  const ct = String(req.headers?.['content-type'] || '').toLowerCase();
  if (!ct.includes('application/json')) {
    return json(415, { ok: false, error: '请求必须携带 Content-Type: application/json', code: 'unsupported_media_type' });
  }
  let body;
  try {
    body = await readBody(req);
  } catch (err) {
    if (err?.statusCode === 413 || err?.code === 'payload_too_large') {
      return json(413, { ok: false, error: err.message || '请求体超过大小限制', code: 'payload_too_large' });
    }
    return json(400, { ok: false, error: '非法 JSON 请求体', code: 'invalid_json' });
  }
  const validated = validateLaunchDefaultsPayload(body);
  if (!validated.ok) {
    return json(400, { ok: false, code: validated.code || 'invalid_launch_defaults', error: validated.error });
  }
  try {
    const saved = writeLaunchDefaults(validated.value, process.env);
    return json(200, saved);
  } catch (e) {
    if (e?.statusCode === 400 || e?.code === 'invalid_launch_defaults') {
      return json(400, { ok: false, code: e.code, error: String(e?.message ?? e) });
    }
    return json(500, { ok: false, code: e?.code || 'launch_defaults_write_failed', error: String(e?.message ?? e) });
  }
}

/**
 * 阶段 134 · S6b（T564 / I-277）：GET /_portal/api/sessions/storage?engine=<e>&nativeId=<id>[&fgPid=<pid>]
 * 会话存储占用量只读接口（与 sessions/preview 同级门户鉴权链：未鉴权 401，非 GET 405）：
 * 直接复用 scripts/engines.mjs 的 measureSessionStorage，不另写测量逻辑；
 * 短时内存缓存（TTL 15s、上限 500 条）避免每次悬停都扫盘；响应只回占用量，
 * 绝不回传 jsonlPath/dbPath 等宿主机内部绝对路径。
 */
const SESSION_STORAGE_CACHE_TTL_MS = 15_000;
const SESSION_STORAGE_CACHE_MAX = 500;
const sessionStorageCache = new Map();

async function handlePortalSessionStorageApi(req, _res, json, url) {
  const method = String(req.method || 'GET').toUpperCase();
  const auth = await verifyPortalAuth(req);
  if (!auth.authenticated) {
    return json(401, { error: '未鉴权：请先完成门户设备白名单认证', code: 'unauthorized' });
  }
  if (method !== 'GET') {
    return json(405, { ok: false, error: '仅支持 GET', code: 'method_not_allowed' });
  }
  const engine = String(url.searchParams.get('engine') ?? '');
  if (!/^[a-z0-9_-]{1,24}$/i.test(engine)) {
    return json(400, { ok: false, code: 'invalid_engine', error: 'engine 非法' });
  }
  const nativeId = String(url.searchParams.get('nativeId') ?? '');
  if (
    !/^[A-Za-z0-9._-]{1,128}$/.test(nativeId)
    || nativeId.includes('..')
    || nativeId.includes('/')
    || nativeId.includes('\\')
    || nativeId.includes('\0')
  ) {
    return json(400, { ok: false, code: 'invalid_native_id', error: 'nativeId 非法' });
  }
  let fgPid = null;
  const fgPidRaw = url.searchParams.get('fgPid');
  if (fgPidRaw !== null && fgPidRaw !== '') {
    if (!/^\d+$/.test(fgPidRaw)) {
      return json(400, { ok: false, code: 'invalid_fg_pid', error: 'fgPid 非法' });
    }
    const parsedFgPid = Number(fgPidRaw);
    if (!Number.isInteger(parsedFgPid) || parsedFgPid <= 0) {
      return json(400, { ok: false, code: 'invalid_fg_pid', error: 'fgPid 非法' });
    }
    fgPid = parsedFgPid;
  }
  const cacheKey = `${engine}::${nativeId}::${fgPid || ''}`;
  const now = Date.now();
  const hit = sessionStorageCache.get(cacheKey);
  if (hit && hit.expiresAt > now) {
    return json(200, { ok: true, engine, nativeId, ...hit.payload, cached: true });
  }
  if (hit) sessionStorageCache.delete(cacheKey);
  let measured = null;
  try {
    measured = measureSessionStorage(engine, { nativeId, fgPid });
  } catch {
    measured = null;
  }
  const numOrNull = (v) => (typeof v === 'number' && Number.isFinite(v) ? v : null);
  const dbBytes = numOrNull(measured?.dbBytes);
  const jsonlBytes = numOrNull(measured?.jsonlBytes);
  const rssMb = numOrNull(measured?.rssMb);
  let bytes = null;
  if (dbBytes !== null && jsonlBytes !== null) bytes = dbBytes + jsonlBytes;
  else if (jsonlBytes !== null) bytes = jsonlBytes;
  else if (dbBytes !== null) bytes = dbBytes;
  const payload = {
    displayLabel: typeof measured?.displayLabel === 'string' ? measured.displayLabel : null,
    bytes,
    dbBytes,
    jsonlBytes,
    rssMb,
  };
  sessionStorageCache.delete(cacheKey);
  while (sessionStorageCache.size >= SESSION_STORAGE_CACHE_MAX) {
    const oldest = sessionStorageCache.keys().next().value;
    if (oldest === undefined) break;
    sessionStorageCache.delete(oldest);
  }
  sessionStorageCache.set(cacheKey, { expiresAt: now + SESSION_STORAGE_CACHE_TTL_MS, payload });
  return json(200, { ok: true, engine, nativeId, ...payload, cached: false });
}

/** 列出项目邮局某收件人的全部暂存（GET mail/state 用）：{stashId, meta, text}；坏档跳过、绝不抛错。 */
function listProjectStashes(dir, role) {
  const stashDir = join(dir, 'work', 'mail', String(role ?? ''), '.stash');
  const out = [];
  let files = [];
  try {
    files = readdirSync(stashDir);
  } catch {
    return out;
  }
  for (const f of files) {
    if (!f.endsWith('.json') || f.startsWith('.')) continue;
    try {
      const meta = JSON.parse(readFileSync(join(stashDir, f), 'utf8'));
      let text = '';
      try { text = readFileSync(join(stashDir, f.replace(/\.json$/, '.md')), 'utf8'); } catch { /* 正文缺失按空 */ }
      out.push({ stashId: String(meta?.stashId ?? f.slice(0, -'.json'.length)), meta: meta ?? {}, text: String(text) });
    } catch {
      /* 坏档跳过 */
    }
  }
  return out;
}

/**
 * 裸 hc ls 的 name→address 索引（窗格键统一用 address，roster 名只用于路由）。
 * 不经 sessions.mjs hcLsAsync 的 engine 过滤（防丢裸壳终端）；失败返回 null（调用方 404 / 空态）。
 */
async function loadPaneAddressIndex(runHc = hcRunAsync) {
  const r = await runHc(['ls'], 8_000);
  if (!r || r.error || r.status !== 0) return null;
  let j;
  try { j = JSON.parse(r.out); } catch { return null; }
  const rows = Array.isArray(j?.terminals) ? j.terminals : [];
  const byName = new Map();
  const addresses = new Set();
  for (const t of rows) {
    const address = String(t?.address ?? '').trim();
    if (!address) continue; // 只接受真实 address；旧 hc 无 address 的窗格不参与映射
    addresses.add(address);
    const name = String(t?.name ?? '').trim();
    if (name) byName.set(name, address);
  }
  return { byName, addresses };
}

/** roster 成员 → 真实窗格 address；roster 写地址也接受，其余一律 null。 */
function memberPaneAddress(member, index) {
  const term = String(member?.hcTerm ?? '').trim();
  if (!term || term === '—') return null;
  if (index.addresses.has(term)) return term;
  if (index.byName.has(term)) return index.byName.get(term);
  return null;
}

/**
 * 遍历在册项目找绑定该窗格地址的项目根与角色；找不到返回 null（manual-send 路由用）。
 * 只接受裸 hc ls 里的真实 address：hc ls 失败或传入 roster 名 → null（调用方 404）。
 */
async function findProjectByPane(paneId, { runHc = hcRunAsync } = {}) {
  const id = String(paneId ?? '');
  if (!id || id.startsWith('-')) return null;
  const index = await loadPaneAddressIndex(runHc);
  if (!index || !index.addresses.has(id)) return null;
  let rows = [];
  try {
    rows = readWatchdogRegistry();
  } catch {
    return null;
  }
  for (const p of Array.isArray(rows) ? rows : []) {
    const dir = p?.dir;
    if (!dir || !existsSync(join(dir, 'ledger', 'roster.md'))) continue;
    try {
      for (const m of parseRoster(dir).members) {
        if (memberPaneAddress(m, index) === id) return { dir, role: m.role };
      }
    } catch {
      /* 下一个项目 */
    }
  }
  return null;
}

/**
 * GET /_portal/api/mail/state（contract S6-2 / 080 S1）：每窗格 {phase, until, manualClear, cards}。
 * 窗格键统一为 hc address（roster 名只用于路由）；空闲态零 hc ls，仅在 gate 活动或邮局暂存活动时
 * 才用裸 hc ls 做一次 name→address 映射。phase/until 以 S5 gate 真源（投递员 setPhase 写入）；
 * manualClear 取 gate 阶段与 manual_clear 暂存并集；cards 为 state=card 暂存；卡片全文只返回给
 * 非 watch 角色（watch 只给 stashId/createdAt）。只输出有邮局活动的窗格；未鉴权 401（watch 放行）。
 */
async function handlePortalMailState(req, _res, json) {
  if (req.method !== 'GET') return json(405, { error: '仅支持 GET' });
  const auth = await verifyPortalAuth(req);
  if (!auth.authenticated) {
    return json(401, { error: '未鉴权：请先完成门户设备白名单认证', code: 'unauthorized' });
  }
  const isWatch = auth.role === 'watch';
  let snap = { panes: {} };
  try { snap = mailGate.snapshot(); } catch { /* gate 异常按空阶段 */ }
  let rows = [];
  try { rows = readWatchdogRegistry(); } catch { /* 注册表读不了按空 */ }
  const entries = [];
  let hasMailActivity = false;
  for (const p of Array.isArray(rows) ? rows : []) {
    const dir = p?.dir;
    if (!dir || !existsSync(join(dir, 'ledger', 'roster.md'))) continue;
    let roster;
    try {
      roster = parseRoster(dir);
    } catch {
      continue;
    }
    for (const m of roster.members) {
      if (!m.hcTerm || m.hcTerm === '—') continue;
      const stashes = listProjectStashes(dir, m.role);
      const hasVisible = stashes.some((s) => {
        const st = String(s.meta?.state ?? '');
        return st === 'manual_clear' || st === 'card';
      });
      entries.push({ dir, member: m, stashes });
      if (hasVisible) hasMailActivity = true;
      // 081 S6：仅 escalated 信（无暂存）也必须出卡信卡片；本地队列扫描不新增 hc ls。
      if (!hasMailActivity && listQueue(dir, m.role).some((l) => String(l.state ?? '') === 'escalated')) hasMailActivity = true;
    }
  }
  const gateActive = Object.values(snap?.panes ?? {}).some((p) => String(p?.phase ?? '') !== '');
  if (!hasMailActivity && !gateActive) return json(200, { ok: true, panes: {} }); // 空闲态不新增 hc ls
  const index = await loadPaneAddressIndex();
  if (!index) return json(200, { ok: true, panes: {} });
  // 080 C097 P1-2：带目标的信/暂存按它们自己的真实 address 出键；meta.term 不是地址的旧暂存
  // 仍归 roster 窗格。目标 preview/lock 期间信件在 queue（claimed/sending），据此补出目标窗格。
  const buckets = new Map();
  const bucketFor = (pane) => {
    let b = buckets.get(pane);
    if (!b) { b = { manualClear: false, manualClearStashIds: [], cards: [], stuckCards: [] }; buckets.set(pane, b); }
    return b;
  };
  /** 卡信提醒账本（work/status/mail-stuck.json）：只取提醒时间做展示，不出正文；不参与卡片生成。 */
  const reminderAtById = (dir) => {
    const map = new Map();
    try {
      const j = JSON.parse(readFileSync(join(dir, 'work', 'status', MAIL_STUCK_LEDGER), 'utf8'));
      for (const r of Array.isArray(j?.reminders) ? j.reminders : []) {
        if (String(r?.event ?? '') !== 'escalated') continue;
        for (const id of Array.isArray(r?.ids) ? r.ids : []) map.set(String(id), Number(r.at) || null);
      }
    } catch { /* 账本缺失按无提醒时间 */ }
    return map;
  };
  for (const e of entries) {
    const rosterPane = memberPaneAddress(e.member, index);
    for (const s of e.stashes) {
      const st = String(s.meta?.state ?? '');
      if (st !== 'manual_clear' && st !== 'card') continue;
      const metaTerm = String(s.meta?.term ?? '').trim();
      const pane = metaTerm && index.addresses.has(metaTerm) ? metaTerm : rosterPane;
      if (!pane) continue;
      const b = bucketFor(pane);
      if (st === 'manual_clear') { b.manualClear = true; b.manualClearStashIds.push(s.stashId); }
      else {
        b.cards.push(isWatch
          ? { stashId: s.stashId, createdAt: s.meta?.createdAt ?? null }
          : { stashId: s.stashId, createdAt: s.meta?.createdAt ?? null, text: s.text });
      }
    }
    const reminders = reminderAtById(e.dir);
    for (const l of listQueue(e.dir, e.member.role)) {
      const target = String(l.targetTerm ?? '').trim();
      const pane = target && index.addresses.has(target) ? target : rosterPane;
      if (!pane) continue;
      const b = bucketFor(pane); // 目标 preview/lock 期间信件在 queue，据此补出目标窗格键
      // 081 S6（C107/C108）：escalated 信已停止重传，门户用「卡信卡片」展示 ID/原因（绝不出正文）；
      // 目标信归目标窗格，legacy 归 roster 默认窗格。
      if (String(l.state ?? '') === 'escalated') {
        b.stuckCards.push({
          id: l.id,
          reason: String(l.holdReason ?? 'unknown'),
          heldSince: Number(l.holdSince) || null,
          remindedAt: reminders.get(String(l.id)) ?? null,
        });
      }
    }
    if (rosterPane && String(snap.panes?.[rosterPane]?.phase ?? '') !== '') bucketFor(rosterPane);
  }
  const panes = {};
  for (const [pane, b] of buckets) {
    const gp = snap.panes?.[pane] ?? {};
    const phase = String(gp.phase ?? '');
    const until = gp.until ?? null;
    const manualClear = b.manualClear || phase === 'manual_clear';
    if (phase === '' && !manualClear && b.cards.length === 0 && b.stuckCards.length === 0) continue;
    panes[pane] = { phase, until, manualClear, manualClearStashIds: b.manualClearStashIds, cards: b.cards, stuckCards: b.stuckCards };
  }
  return json(200, { ok: true, panes });
}

/**
 * POST /_portal/api/mail/manual-send {pane_id}（contract S6-2）：CLEAR_FAILED 手动投递。
 * 复查输入框为空才投（courier.mjs::manualSend）；经邮局串行链与 tick 互斥。
 */
async function handlePortalMailManualSend(req, _res, json) {
  if (req.method !== 'POST') return json(405, { error: '仅支持 POST' });
  const guard = await guardMailJsonPost(req, json);
  if (guard) return guard;
  let body;
  try {
    body = await readBody(req);
  } catch (err) {
    if (err?.statusCode === 413 || err?.code === 'payload_too_large') return json(413, { error: err.message || '请求体超过大小限制', code: 'payload_too_large' });
    return json(400, { error: '非法 JSON 请求体' });
  }
  const paneId = String(body?.pane_id || '').trim();
  if (!paneId || paneId.startsWith('-') || !PANE_ID_RE.test(paneId)) {
    return json(400, { error: '缺少或非法的 pane_id', code: 'invalid_pane_id' });
  }
  const route = await findProjectByPane(paneId);
  if (!route) return json(404, { error: `未找到绑定终端地址 ${paneId} 的在册项目`, code: 'no_route' });
  let result;
  try {
    result = await runMailExclusive(() => manualSend(buildCourierCtx({ root: route.dir, gate: mailGate, hcTimeoutMs: serverMailHcTimeoutMs() }), paneId, { role: route.role }));
  } catch (e) {
    return json(500, { ok: false, error: String(e?.message ?? e) });
  }
  return json(200, { ok: Boolean(result?.ok), ...result });
}

/** 在注册表项目里扫描暂存归属（recall by stash_id 用）；找不到返回 null。 */
function findStashOwner(stashId) {
  let rows = [];
  try { rows = readWatchdogRegistry(); } catch { return null; }
  for (const p of Array.isArray(rows) ? rows : []) {
    const dir = p?.dir;
    if (!dir || !existsSync(join(dir, 'ledger', 'roster.md'))) continue;
    let roster;
    try { roster = parseRoster(dir); } catch { continue; }
    for (const m of roster.members) {
      const s = listProjectStashes(dir, m.role).find((x) => x.stashId === stashId);
      if (s) return { dir, role: m.role, stash: s };
    }
  }
  return null;
}

/** 在注册表项目里找信件归属；重号或未找到返回 { error }。 */
function findLetterOwner(id) {
  const hits = [];
  let rows = [];
  try { rows = readWatchdogRegistry(); } catch { return { error: 'registry_unreadable' }; }
  for (const p of Array.isArray(rows) ? rows : []) {
    const dir = p?.dir;
    if (!dir || !existsSync(join(dir, 'ledger', 'roster.md'))) continue;
    let roster;
    try { roster = parseRoster(dir); } catch { continue; }
    for (const m of roster.members) {
      let rec = null;
      try { rec = readMail(dir, m.role, id); } catch { rec = null; }
      if (rec) hits.push({ dir, role: m.role });
    }
  }
  if (hits.length === 0) return { error: 'not_found' };
  if (hits.length > 1) return { error: 'ambiguous' };
  return hits[0];
}

/**
 * 解析撤回成功后需要复核的门禁窗格候选：优先 roster 中该成员的 hcTerm，
 * 门禁快照里没有该键时再用真实 address 索引补充（hc ls 只读、短超时、失败静默）。
 */
async function resolveRecallGatePaneCandidates(projectDirectory, role) {
  const candidatePaneIdentifiers = new Set();
  let targetMember = null;
  try {
    const roster = parseRoster(projectDirectory);
    targetMember = roster.members.find((candidateMember) => candidateMember.role === role || candidateMember.name === role) ?? null;
  } catch { targetMember = null; }
  const rosterTerminal = String(targetMember?.hcTerm ?? '').trim();
  if (rosterTerminal && rosterTerminal !== '—') candidatePaneIdentifiers.add(rosterTerminal);
  try {
    const gateSnapshot = mailGate.snapshot();
    if (rosterTerminal && gateSnapshot?.panes && Object.prototype.hasOwnProperty.call(gateSnapshot.panes, rosterTerminal)) {
      return candidatePaneIdentifiers;
    }
  } catch { /* 快照不可用时继续尝试 address 解析 */ }
  try {
    const paneAddressIndex = await loadPaneAddressIndex((args, timeoutMs) => hcRunAsync(args, Math.min(Number(timeoutMs) || 2_000, 2_000)));
    const resolvedPaneAddress = paneAddressIndex && targetMember ? memberPaneAddress(targetMember, paneAddressIndex) : null;
    if (resolvedPaneAddress) candidatePaneIdentifiers.add(resolvedPaneAddress);
  } catch { /* address 解析失败时仅用 roster 终端名 */ }
  return candidatePaneIdentifiers;
}

/**
 * 撤回成功后复核目标窗格：仍有活跃 manual_clear 暂存或待投信则保留横幅；
 * 两者皆无且目标窗格不在 rotating 锁态时，立即解除门禁相位（绝不误清 rotating 锁）。
 * 调用方须已在邮局串行链内执行撤回，本函数只做同步复核与相位解除。
 */
function clearManualClearGateAfterRecall(projectDirectory, role, candidatePaneIdentifiers) {
  if (!candidatePaneIdentifiers || candidatePaneIdentifiers.size === 0) return false;
  let hasActiveManualClearStash = false;
  try {
    hasActiveManualClearStash = listProjectStashes(projectDirectory, role).some((stashEntry) => {
      if (String(stashEntry.meta?.state ?? '') !== 'manual_clear') return false;
      const stashTerminal = String(stashEntry.meta?.term ?? '').trim();
      return !stashTerminal || candidatePaneIdentifiers.has(stashTerminal);
    });
  } catch { hasActiveManualClearStash = false; }
  if (hasActiveManualClearStash) return false;
  let hasPendingMail = false;
  try {
    hasPendingMail = listQueue(projectDirectory, role).some((queueLetter) => {
      const letterState = String(queueLetter.state ?? '');
      if (letterState === 'delivered' || letterState === 'dead') return false;
      const targetTerminal = String(queueLetter.targetTerm ?? '').trim();
      return !targetTerminal || candidatePaneIdentifiers.has(targetTerminal);
    });
  } catch { hasPendingMail = false; }
  if (hasPendingMail) return false;
  let snapshotPanes = {};
  try { snapshotPanes = mailGate.snapshot()?.panes ?? {}; } catch { snapshotPanes = {}; }
  const presentCandidates = [...candidatePaneIdentifiers].filter((paneIdentifier) => Object.prototype.hasOwnProperty.call(snapshotPanes, paneIdentifier));
  const targetCandidates = presentCandidates.length > 0 ? presentCandidates : [...candidatePaneIdentifiers].slice(0, 1);
  let clearedGatePhase = false;
  for (const paneIdentifier of targetCandidates) {
    const paneState = snapshotPanes[paneIdentifier] ?? {};
    if (paneState.rotating === true) continue;
    try {
      mailGate.setPhase(paneIdentifier, '');
      clearedGatePhase = true;
    } catch { /* 单窗格解除失败不影响其余候选 */ }
  }
  return clearedGatePhase;
}

/**
 * POST /_portal/api/mail/recall {id} | {stash_id}（C107/C108 + I-134）：门户【丢弃】。
 * 只做逻辑终结：信→dead/recalled，信体保留；关联暂存删除；mail.log 记 recalled。不物理删除。
 * 在途 claimed/sending 拒绝；已读拒绝。watch/跨源由 guardMailJsonPost 拦。
 */
async function handlePortalMailRecall(req, _res, json) {
  if (req.method !== 'POST') return json(405, { error: '仅支持 POST' });
  const guard = await guardMailJsonPost(req, json);
  if (guard) return guard;
  let body;
  try {
    body = await readBody(req);
  } catch (err) {
    if (err?.statusCode === 413 || err?.code === 'payload_too_large') return json(413, { error: err.message || '请求体超过大小限制', code: 'payload_too_large' });
    return json(400, { error: '非法 JSON 请求体' });
  }
  const id = String(body?.id || '').trim();
  const stashId = String(body?.stash_id || '').trim();
  if ((!id && !stashId) || (id && stashId)) {
    return json(400, { error: '必须且只能提供 id 或 stash_id', code: 'invalid_target' });
  }
  let owner;
  let mailId = id;
  if (stashId) {
    const found = findStashOwner(stashId);
    if (!found) return json(404, { error: `未找到暂存 ${stashId}`, code: 'stash_not_found' });
    mailId = String(found.stash?.meta?.mailId ?? '').trim();
    if (!mailId) return json(409, { error: '暂存未绑定信件，无法撤回', code: 'stash_without_mail' });
    owner = { dir: found.dir, role: found.role };
  } else {
    owner = findLetterOwner(mailId);
    if (owner?.error === 'ambiguous') return json(409, { error: '信件 ID 在多个项目重号，拒绝猜测', code: 'ambiguous_id' });
    if (owner?.error) return json(404, { error: `未找到信件 ${mailId}`, code: 'not_found' });
  }
  let result;
  try {
    const candidatePaneIdentifiers = await resolveRecallGatePaneCandidates(owner.dir, owner.role);
    result = await runMailExclusive(() => {
      const recallResult = recallMail(owner.dir, owner.role, mailId);
      if (recallResult.ok) {
        try { clearManualClearGateAfterRecall(owner.dir, owner.role, candidatePaneIdentifiers); } catch { /* 门禁复核失败不改变撤回结果 */ }
      }
      return recallResult;
    });
  } catch (e) {
    return json(500, { ok: false, error: String(e?.message ?? e) });
  }
  if (!result.ok) {
    const code = String(result.error ?? 'recall_failed');
    const status = code === 'not_found' ? 404 : code === 'log_failed' || code === 'transition_refused' ? 500 : 409;
    return json(status, { ok: false, error: code, code, state: result.state ?? null, deadReason: result.deadReason ?? null });
  }
  return json(200, {
    ok: true,
    id: mailId,
    role: owner.role,
    deadReason: 'recalled',
    stashesDeleted: result.stashesDeleted ?? 0,
    idempotent: result.idempotent === true,
  });
}

/**
 * POST /_portal/api/mail/copied {stash_id}（contract S6-2）：复制卡片回执（courier.mjs::markCopied，
 * 打 copiedAt；满 10 分钟后由 sweepStashes 删除暂存）。
 */
async function handlePortalMailCopied(req, _res, json) {
  if (req.method !== 'POST') return json(405, { error: '仅支持 POST' });
  const guard = await guardMailJsonPost(req, json);
  if (guard) return guard;
  let body;
  try {
    body = await readBody(req);
  } catch (err) {
    if (err?.statusCode === 413 || err?.code === 'payload_too_large') return json(413, { error: err.message || '请求体超过大小限制', code: 'payload_too_large' });
    return json(400, { error: '非法 JSON 请求体' });
  }
  const stashId = String(body?.stash_id || '').trim();
  if (!stashId) return json(400, { error: '缺少 stash_id', code: 'invalid_stash_id' });
  let copiedResult = null;
  try {
    await runMailExclusive(() => {
      let rows = [];
      try { rows = readWatchdogRegistry(); } catch { /* 按空 */ }
      for (const p of Array.isArray(rows) ? rows : []) {
        const dir = p?.dir;
        if (!dir || !existsSync(join(dir, 'ledger', 'roster.md'))) continue;
        try {
          const r = markCopied(buildCourierCtx({ root: dir, gate: mailGate, hcTimeoutMs: serverMailHcTimeoutMs() }), stashId);
          if (r?.ok) { copiedResult = r; break; }
        } catch {
          /* 下一个项目 */
        }
      }
    });
  } catch { /* 串行链异常按未找到收口 */ }
  if (copiedResult?.ok) return json(200, { ok: true, stashId, role: copiedResult.role });
  return json(404, { error: `未找到暂存 ${stashId}`, code: 'stash_not_found' });
}

/**
 * 本机内部同步投递接口（080 S1）：rotate / watchdog 经 server 的 gate 投递已在邮局里的信。
 * 仅接受 loopback socket + 本机当前端口的 Host + checkSameOrigin；body 只收 {root,role,id,awaitMs,engine,term}，
 * 不收正文 / from / type（接口是“已入局信件的投递触发器”，不是邮件注入 API）。
 */
const INTERNAL_MAIL_BODY_MAX_BYTES = 8 * 1024;
const INTERNAL_MAIL_FIELDS = new Set(['root', 'role', 'id', 'awaitMs', 'engine', 'term']);
const INTERNAL_MAIL_INFLIGHT = new Set();
const LOOPBACK_REMOTE_ADDRESSES = new Set(['127.0.0.1', '::1', '::ffff:127.0.0.1']);

/** 只信 req.socket.remoteAddress；绝不读 X-Forwarded-For / Forwarded / X-Real-IP。 */
export function isLoopbackRequest(req) {
  return LOOPBACK_REMOTE_ADDRESSES.has(String(req?.socket?.remoteAddress ?? ''));
}

/** Host 白名单：只允许本机当前端口（DNS rebinding / 同机反代纵深防御）。 */
export function isAllowedInternalHost(req) {
  const host = String(req?.headers?.host ?? '').trim().toLowerCase();
  return host === `127.0.0.1:${PORT}` || host === `localhost:${PORT}` || host === `[::1]:${PORT}`;
}

/** 严格 JSON + 有限 body（声明长度时须 ≤ 8 KiB 且与实际一致；chunked 体按实际字节封顶）。 */
async function readInternalMailBody(req) {
  const rawLen = req.headers?.['content-length'];
  let declared = null;
  if (rawLen !== undefined) {
    if (!/^\d+$/.test(String(rawLen).trim())) return { error: { status: 400, code: 'invalid_body' } };
    declared = Number(rawLen);
    if (!Number.isFinite(declared) || declared > INTERNAL_MAIL_BODY_MAX_BYTES) {
      return { error: { status: 413, code: 'body_too_large' } };
    }
  }
  const chunks = [];
  let size = 0;
  for await (const chunk of req) {
    const buf = Buffer.isBuffer(chunk) ? chunk : Buffer.from(String(chunk));
    size += buf.length;
    if (size > INTERNAL_MAIL_BODY_MAX_BYTES) return { error: { status: 413, code: 'body_too_large' } };
    chunks.push(buf);
  }
  if (declared !== null && size !== declared) return { error: { status: 400, code: 'invalid_body' } };
  let body;
  try {
    body = JSON.parse(Buffer.concat(chunks).toString('utf8'));
  } catch {
    return { error: { status: 400, code: 'invalid_json' } };
  }
  if (!body || typeof body !== 'object' || Array.isArray(body)) {
    return { error: { status: 400, code: 'invalid_body' } };
  }
  for (const k of Object.keys(body)) {
    if (!INTERNAL_MAIL_FIELDS.has(k)) return { error: { status: 400, code: 'unknown_field' } };
  }
  return { body };
}

/** 精确匹配注册表项目根（双侧 realpath）：防 .. / 前缀 / symlink 逃逸。 */
function findRegisteredProjectRoot(rawRoot) {
  const raw = String(rawRoot ?? '').trim();
  if (!raw) return null;
  let real;
  try { real = realpathSync(raw); } catch { return null; }
  let rows = [];
  try { rows = readWatchdogRegistry(); } catch { return null; }
  for (const p of Array.isArray(rows) ? rows : []) {
    const dir = p?.dir;
    if (!dir || !existsSync(join(dir, 'ledger', 'roster.md'))) continue;
    try {
      if (realpathSync(dir) === real) return real;
    } catch { /* 下一个 */ }
  }
  return null;
}

/** 校验并归一内部投递参数；失败返回 { error:{status,code} }。 */
function resolveInternalMailRequest(body) {
  const dir = findRegisteredProjectRoot(body.root);
  if (!dir) return { error: { status: 404, code: 'no_route' } };
  const role = String(body.role ?? '').trim();
  if (!role) return { error: { status: 400, code: 'invalid_role' } };
  let roster;
  try { roster = parseRoster(dir); } catch { return { error: { status: 404, code: 'no_route' } }; }
  const member = roster.members.find((m) => m.role === role) ?? null;
  if (!member || role === 'human' || !member.hcTerm || member.hcTerm === '—') {
    return { error: { status: 404, code: 'no_route' } };
  }
  const id = String(body.id ?? '').trim();
  if (!MAIL_ID_RE.test(id)) return { error: { status: 400, code: 'invalid_id' } };
  const record = readMail(dir, role, id);
  if (!record) return { error: { status: 404, code: 'unknown_id' } };
  let engine = null;
  if (body.engine !== undefined && body.engine !== null && body.engine !== '') {
    engine = String(body.engine);
    if (!/^[a-z0-9-]{1,16}$/.test(engine)) return { error: { status: 400, code: 'invalid_engine' } };
  }
  let term = null;
  if (body.term !== undefined && body.term !== null && body.term !== '') {
    term = String(body.term);
    if (term.startsWith('-') || !PANE_ID_RE.test(term)) return { error: { status: 400, code: 'invalid_term' } };
  }
  let awaitMs = 60_000;
  if (body.awaitMs !== undefined && body.awaitMs !== null) {
    awaitMs = Number(body.awaitMs);
    if (!Number.isFinite(awaitMs)) return { error: { status: 400, code: 'invalid_await_ms' } };
    awaitMs = Math.min(90_000, Math.max(1, Math.trunc(awaitMs)));
  }
  return { dir, role, id, record, engine, term, awaitMs };
}

/** 响应白名单：只回投递结果，绝不回正文 / 绝对路径。 */
function publicInternalMailResult(id, result) {
  const out = { ok: Boolean(result?.ok), id };
  // 080 F1（C097）：响应带回落盘目标，调用方可核对实际投递窗格（不泄正文/路径）。
  for (const k of ['via', 'state', 'hold', 'dead', 'timeout', 'code', 'targetTerm', 'targetEngine']) {
    const v = result?.[k];
    if (v !== undefined && v !== null) out[k] = v;
  }
  return out;
}

/** POST /_internal/mail/system-now：loopback → Host → 同源 → 方法/体 → 串行链投递（client abort 不写已毁响应）。 */
export async function handleInternalMailSystemNow(req, res, json) {
  const send = (code, obj) => {
    if (res.writableEnded || res.destroyed) return;
    try { json(code, obj); } catch { /* client 已断开：不向已毁 response 补写 */ }
  };
  if (!isLoopbackRequest(req)) return send(403, { ok: false, code: 'forbidden' });
  if (!isAllowedInternalHost(req)) return send(403, { ok: false, code: 'forbidden' });
  const og = checkSameOrigin(req);
  if (!og.ok) return send(403, { ok: false, code: 'invalid_origin' });
  if (req.method !== 'POST') return send(405, { ok: false, code: 'method_not_allowed' });
  const ct = String(req.headers?.['content-type'] || '');
  if (!/^application\/json\b/i.test(ct)) return send(415, { ok: false, code: 'unsupported_media_type' });
  let parsed;
  try {
    parsed = await readInternalMailBody(req);
  } catch {
    // 体未读完即 abort/流出错：不冒泡成外层 500，也不向已毁 response 补写
    return send(400, { ok: false, code: 'invalid_body' });
  }
  if (parsed.error) return send(parsed.error.status, { ok: false, code: parsed.error.code });
  const v = resolveInternalMailRequest(parsed.body);
  if (v.error) return send(v.error.status, { ok: false, code: v.error.code });
  const inflightKey = `${v.dir}::${v.role}`;
  if (INTERNAL_MAIL_INFLIGHT.has(inflightKey)) return send(409, { ok: false, id: v.id, code: 'busy' });
  INTERNAL_MAIL_INFLIGHT.add(inflightKey);
  const startedAt = Date.now();
  try {
    const result = await runMailExclusive(() => deliverSystemNow(
      buildCourierCtx({ root: v.dir, gate: mailGate, hcTimeoutMs: serverMailHcTimeoutMs() }),
      v.role,
      v.record.signed,
      {
        enqueuedId: v.id,
        from: v.record.from,
        type: v.record.type,
        awaitMs: v.awaitMs,
        engine: v.engine,
        term: v.term,
      },
    ));
    const out = publicInternalMailResult(v.id, result);
    console.log(`[mail-internal] ${v.role}/${v.id} ${out.ok ? 'ok' : 'fail'} ${Date.now() - startedAt}ms`);
    return send(200, out);
  } catch {
    return send(500, { ok: false, id: v.id, code: 'internal_error' });
  } finally {
    INTERNAL_MAIL_INFLIGHT.delete(inflightKey);
  }
}

/**
 * 构造 rotate.mjs 子进程环境：继承服务进程环境，但必须剥掉 HC_TERMINAL_ID——门户运行在宿主机
 * （不在任何 hc 终端内），rotate.mjs 身份解析据此判 human（D-014：human 全权），透传会把终端内
 * 身份错误带进手术脚本。
 */
function buildRotateChildEnv() {
  const env = { ...process.env };
  delete env.HC_TERMINAL_ID;
  return env;
}

/**
 * 异步拉起 rotate.mjs 并收集 stdout/stderr 至进程退出——门户是单线程服务且代理终端 WebSocket，
 * 严禁同步外部命令阻塞事件循环（cancel 冲刷 .inbox 每封信都可能等 hc send，很容易撞满时限）。
 * 超时先 SIGTERM，宽限 5s 仍不退再 SIGKILL；返回 { exitCode, stdout, stderr, timedOut, spawnError }。
 * （竞态说明：恰在超时边界完成的进程也按超时处理返回 502，宁可保守不猜边界结果。）
 */
function runRotateChild(args, cwd, env, timeoutMs) {
  return new Promise((resolve) => {
    const child = spawn(process.execPath, args, { cwd, env, stdio: ['ignore', 'pipe', 'pipe'] });
    let stdout = '';
    let stderr = '';
    let timedOut = false;
    let spawnError = null;
    let settled = false;
    let killer = null;
    let graceKiller = null;
    const finish = (exitCode) => {
      if (settled) return;
      settled = true;
      clearTimeout(killer);
      clearTimeout(graceKiller);
      resolve({ exitCode, stdout, stderr, timedOut, spawnError });
    };
    killer = setTimeout(() => {
      timedOut = true;
      try { child.kill('SIGTERM'); } catch { /* ignore */ }
      graceKiller = setTimeout(() => {
        try { child.kill('SIGKILL'); } catch { /* ignore */ }
      }, 5_000);
      graceKiller.unref?.();
    }, timeoutMs);
    child.stdout?.on('data', (c) => { stdout += c.toString(); });
    child.stderr?.on('data', (c) => { stderr += c.toString(); });
    child.on('error', (e) => { spawnError = e; finish(-1); });
    child.on('close', (code) => finish(code ?? -1));
  });
}

/** .inbox 待发条数：work/handoffs/<role>/.inbox/ 下非隐藏 .json 文件数（目录缺失视为 0，绝不抛错）。 */
function countInboxPending(dir, role) {
  try {
    const inbox = join(dir, 'work', 'handoffs', role, '.inbox');
    return readdirSync(inbox).filter((f) => f.endsWith('.json') && !f.startsWith('.')).length;
  } catch {
    return 0;
  }
}

/** hc get 单终端细节（真实 address + labels + 前台 pid/argv），供 lifecycle/新生窗格地址判定与体积探测；失败返回 null。 */
async function fetchHcTermDetail(term, runHc = hcRunAsync) {
  try {
    const r = await runHc(['get', term], 5000);
    if (r.error || !r.out) return null;
    const j = JSON.parse(r.out);
    const address = typeof j?.address === 'string' && j.address.trim() ? j.address.trim() : null;
    return {
      address,
      labels: j?.labels ?? {},
      fgPid: Number.isFinite(j?.foreground?.pid) ? j.foreground.pid : null,
      fgArgv: Array.isArray(j?.foreground?.argv) ? j.foreground.argv : null,
    };
  } catch {
    return null;
  }
}

/**
 * 单成员新生态补充：lifecycle（hc 标签 + .rotate.lock 经 isRoleRotating 判定）、
 * storageLabel（measureSessionStorage().displayLabel 原样直用，不另拼格式）、
 * inboxCount（.inbox 待发条数）。任一探测失败一律回落 null / 0，绝不抛错打断整表扫描。
 */
async function enrichWatchdogMember(dir, m) {
  const fallback = { lifecycle: null, storageLabel: null, inboxCount: 0 };
  try {
    if (!m.hcTerm || m.hcTerm === '—') return fallback;
    const detail = await fetchHcTermDetail(m.hcTerm);
    let lifecycle = null;
    try {
      lifecycle = isRoleRotating(dir, m.role, detail?.labels ?? {}) ?? null;
    } catch { lifecycle = null; }
    let storageLabel = null;
    try {
      const rosterNid = m.nativeId && m.nativeId !== '—' && m.nativeId !== '?' ? m.nativeId : null;
      // 前台 argv 里的原生会话 id 优先（比 roster 第 4 列更实时），argv 提不出再回 roster
      const nativeId = extractIdFromArgv(m.engine, detail?.fgArgv) || rosterNid;
      const st = measureSessionStorage(m.engine, { nativeId, fgPid: detail?.fgPid ?? null });
      storageLabel = st?.displayLabel ?? null;
    } catch { storageLabel = null; }
    return { lifecycle, storageLabel, inboxCount: countInboxPending(dir, m.role) };
  } catch {
    return fallback;
  }
}

/** 小并发上限的 map（enrichment 每成员一次 hc get，限 8 并发防 hc 瞬时压力）。 */
async function mapWithLimit(items, limit, worker) {
  const results = new Array(items.length);
  let next = 0;
  const run = async () => {
    while (next < items.length) {
      const i = next++;
      results[i] = await worker(items[i], i);
    }
  };
  await Promise.all(Array.from({ length: Math.min(limit, items.length) }, run));
  return results;
}

/** 总台卡片阵容徽章统计：按 roster `position` 计实际非 human 成员（旧版 S 为 0/0/0）。 */
function buildRegistryLineup(members) {
  const lineup = { leaders: 0, supervisors: 0, verifiers: 0 };
  for (const m of members || []) {
    const name = String(m?.name || m?.role || '').trim();
    if (!name || name === 'human') continue;
    const position = String(m?.position || m?.role || '').trim();
    if (position === 'leader') lineup.leaders += 1;
    else if (position === 'supervisor') lineup.supervisors += 1;
    else if (position === 'verifier') lineup.verifiers += 1;
  }
  return lineup;
}

function decorateRegistryEntry(base, mode, members) {
  return {
    ...base,
    mode,
    legacyModeS: mode === 'S',
    lineup: buildRegistryLineup(members),
  };
}

/**
 * 只读扫描总台在管项目记录表（~/.config/codinghub/projects.json）：
 * - 零静默删表副作用（目录或 roster 缺失时仅标记 health='missing'，由人工显式删表）；
 * - 支持 S 与 M 双模式；
 * - runTicks=true 时，对表内所有正常在册项目逐一拉起 watchdog.mjs --tick；
 * - enrich=true（默认）时经 hc get / measureSessionStorage / isRoleRotating 为每个成员补
 *   lifecycle / storageLabel / inboxCount（阶段 021 · D-014；调度器与告警收集等只需要项目壳
 *   信息的热路径传 enrich:false 免去每成员一次 hc get）。异步化：返回 Promise。
 */
export async function scanWatchdogRegistry({ runTicks = false, liveTerminals = null, enrich = true } = {}) {
  const entries = readWatchdogRegistry();
  // I-314 同类核对：roster 第四列可写终端名或真实地址，termMap 同时按 hcTerm / address / name 建索引。
  const termMap = new Map();
  for (const t of liveTerminals || []) {
    if (t?.hcTerm) termMap.set(t.hcTerm, t);
    if (t?.address && !termMap.has(t.address)) termMap.set(t.address, t);
    if (t?.name && !termMap.has(t.name)) termMap.set(t.name, t);
  }
  const result = [];
  for (const item of entries) {
    const dir = item?.dir;
    if (!dir) continue;
    if (!existsSync(dir)) {
      const entryMode = item.mode || 'M';
      result.push(decorateRegistryEntry({ ...item, health: 'missing', warning: '项目目录不存在', members: [] }, entryMode, []));
      continue;
    }
    const rosterPath = join(dir, 'ledger', 'roster.md');
    if (!existsSync(rosterPath)) {
      const entryMode = item.mode || 'M';
      result.push(decorateRegistryEntry({ ...item, health: 'missing', warning: '缺少 ledger/roster.md', members: [] }, entryMode, []));
      continue;
    }
    let proj;
    try {
      proj = readProject(dir);
    } catch {
      const entryMode = item.mode || 'M';
      result.push(decorateRegistryEntry({ ...item, health: 'error', warning: 'roster.md 解析失败', members: [] }, entryMode, []));
      continue;
    }
    const mode = proj.mode || item.mode || 'M';
    const wdPath = resolveWatchdogLedgerPath(dir, mode);
    let wdState = 'normal';
    if (existsSync(wdPath)) {
      try {
        const wText = readFileSync(wdPath, 'utf8');
        wdState = /^state:\s*(\w+)\s*$/m.exec(wText)?.[1] ?? 'normal';
      } catch { /* ignore */ }
    }
    const members = (proj.members || []).map((m) => {
      const liveInfo = termMap.get(m.hcTerm);
      return {
        role: m.role,
        engine: m.engine,
        hcTerm: m.hcTerm,
        nativeId: m.nativeId,
        status: m.status,
        live: liveInfo ? liveInfo.state === 'live' : null,
        state: liveInfo?.state || null,
      };
    });
    if (enrich && members.length > 0) {
      const extras = await mapWithLimit(members, 8, (m) => enrichWatchdogMember(dir, m));
      for (let i = 0; i < members.length; i++) Object.assign(members[i], extras[i]);
    }
    result.push({
      ...decorateRegistryEntry(item, mode, proj.members || []),
      health: wdState === 'paused' ? 'paused' : (wdState === 'stopped' ? 'stopped' : 'ok'),
      wdState,
      members,
    });
    if (runTicks && (mode === 'S' || mode === 'M')) {
      triggerProjectWatchdogTick(dir);
    }
  }
  return result;
}

/** stat 安全包装：路径不存在/不可读返回 null，绝不抛错（I-091 对账提醒闭环核查专用）。 */
function statMtimeSafe(p) {
  try { return statSync(p); } catch { return null; }
}

/**
 * I-235：取项目 roster 中的 supervisor 名字列表（按 `职位`，缺失时回落名字）。
 * 无 roster.md / 解析失败 ⇒ 返回 []（安全降级：`isContractAssignedToSupervisor` 对 <=1 席恒 true，不误消警）。
 */
function reconcileSupervisorNames(dir) {
  try {
    return parseRoster(dir).members
      .filter((m) => (m.position || m.role) === 'supervisor')
      .map((m) => m.name || m.role)
      .filter(Boolean);
  } catch {
    return [];
  }
}

/** I-235：从「待开工契约对账提醒」行解析目标 supervisor（优先 `execution-<name>.md`，次选事件名前缀）。 */
function reconcileTargetSupervisorRole(text, supervisorNames) {
  const mExe = /\bexecution(?:-([A-Za-z0-9_-]+))?\.md\b/.exec(text);
  if (mExe) return mExe[1] ?? 'supervisor';
  const mEvt = /(?:^|\|)\s*([A-Za-z0-9_-]+)\s+待开工契约对账提醒/.exec(text);
  if (mEvt) return mEvt[1];
  return supervisorNames[0] ?? 'supervisor';
}

/**
 * I-091：判断一条「对账提醒」看门狗行是否仍未闭环（collectWatchdogAlerts 的 isRowStillActive 专用，
 * 并 export 供 test-stage056.mjs 直接单测）。非对账提醒行原样返回 true 不影响既有判定链；
 * 对账提醒行按磁盘真实闭环状态核验：
 * 1) 命中 <slug>/submission.md：目录已不存在 / 已有更大序号阶段目录 / contract.md 已结案（I-235 同源）
 *    / contract.md mtime >= submission.md mtime ⇒ 已闭环 false；
 * 2) 命中 <slug>/contract.md：目录已不存在 / 更大序号阶段 / contract.md 已结案（I-235）/ 未分配给该 supervisor
 *    （多 supervisor 单轨阶段，I-235）/ execution.md 存在且大于模板或 mtime >= contract.md mtime ⇒ false；
 * 3) 命中 C###-request.md：work/coordination/C###-reply.md 存在且 mtime >= request.md mtime ⇒ false；
 * 4) 其余未命中已知结构的行保守 true。
 */
export function isReconcileAlertStillActive(dir, row) {
  const text = String(row ?? '');
  if (!/对账提醒/.test(text)) return true;
  const stagesDir = join(dir, 'work', 'stages');
  const mSub = /([0-9]{3}-[^/\s|]+)\/(submission(?:-[A-Za-z0-9_-]+)?\.md)/.exec(text);
  const mCon = mSub ? null : /([0-9]{3}-[^/\s|]+)\/contract\.md/.exec(text);
  const mReq = (mSub || mCon) ? null : /(C\d{3,})-request\.md/.exec(text);
  if (mSub || mCon) {
    const slug = (mSub || mCon)[1];
    const stageDir = join(stagesDir, slug);
    if (!existsSync(stageDir)) return false; // 目录已不存在 ⇒ 必然已收口
    const stageNum = parseInt(slug.slice(0, 3), 10);
    if (Number.isFinite(stageNum)) {
      let entries = [];
      try { entries = readdirSync(stagesDir, { withFileTypes: true }); } catch { entries = []; }
      for (const e of entries) {
        if (!e.isDirectory() || e.name === '_template') continue;
        const n = parseInt(e.name.slice(0, 3), 10);
        if (Number.isFinite(n) && n > stageNum) return false; // 已有更大序号阶段 ⇒ 旧阶段必然已收口
      }
    }
    const conPath = join(stageDir, 'contract.md');
    const conStat = statMtimeSafe(conPath);
    // I-235：契约已结案（验收结论已定稿，含「不通过/打回」）⇒ 任何对账提醒均不再活跃。
    if (isContractClosed(conPath)) return false;
    if (mSub) {
      const subStat = statMtimeSafe(join(stageDir, mSub[2]));
      if (conStat && subStat && conStat.mtimeMs >= subStat.mtimeMs) return false;
    } else {
      // I-235：多 supervisor 单轨阶段——合同未分配给本席时及时消警（无 roster.md 时安全降级不误消）。
      if (/待开工契约对账提醒/.test(text)) {
        const supervisorNames = reconcileSupervisorNames(dir);
        const role = reconcileTargetSupervisorRole(text, supervisorNames);
        if (!isContractAssignedToSupervisor(conPath, role, supervisorNames)) return false;
      }
      const mExe = /\b(execution(?:-[A-Za-z0-9_-]+)?\.md)\b/.exec(text);
      const execFile = mExe ? mExe[1] : 'execution.md';
      const exeStat = statMtimeSafe(join(stageDir, execFile));
      if (exeStat) {
        const tplSize = statMtimeSafe(join(stagesDir, '_template', 'execution.md'))?.size ?? 0;
        if (exeStat.size > tplSize || (conStat && exeStat.mtimeMs >= conStat.mtimeMs)) return false;
      }
    }
    return true;
  }
  if (mReq) {
    const coordDir = join(dir, 'work', 'coordination');
    const reqStat = statMtimeSafe(join(coordDir, `${mReq[1]}-request.md`));
    const repStat = statMtimeSafe(join(coordDir, `${mReq[1]}-reply.md`));
    if (reqStat && repStat && repStat.mtimeMs >= reqStat.mtimeMs) return false;
    return true;
  }
  return true; // 未命中已知结构：保守视为仍活跃
}

/**
 * 仅按总台在管项目记录表（~/.config/codinghub/projects.json）收集 S/M 看门狗告警（纯只读，不删表）。
 * 阶段 021：识别会话新生阻塞（rotating_blocked / 会话新生阻塞）事件，且随
 * machine.members[].rotateBlocked 变回 false 自动解除过滤（watchdog 恢复正常态即置 false）。
 */
export async function collectWatchdogAlerts() {
  const registered = await scanWatchdogRegistry({ runTicks: false, enrich: false });
  const alerts = [];
  const WARN_RE = /全员死|项目暂停|映射断裂|原生进程幸存|死且自愈失败|blocked|判定卡死|疑似假闲置|内存占用偏高|对账提醒|hc core 不可达|会话新生阻塞/;
  const RESOLVED_RE = /回到在线|告警解除|问询后有活动|卡死后恢复|已停止|恢复监控|hc core 恢复/;
  for (const entry of registered) {
    if (entry.health === 'missing' || entry.health === 'error') continue;
    const dir = entry.dir;
    const wdPath = resolveWatchdogLedgerPath(dir, entry.mode);
    if (!existsSync(wdPath)) continue;
    try {
      const wText = readFileSync(wdPath, 'utf8');
      const state = /^state:\s*(\w+)\s*$/m.exec(wText)?.[1] ?? 'normal';
      if (state === 'stopped') continue;
      // 解析机读状态块（<!-- machine ... -->）用于过滤已被 watchdog 解除的陈年状态型事件（blocked / RSS / 假闲置 / 卡死）
      // I-078：保留完整 machine 对象——机器级 hcCoreDown 判定「hc core 不可达」陈年行是否已恢复
      let machineObj = null;
      let membersArr = null;
      let machineMembersByName = null;
      const machineMatch = /<!--\s*machine\s*([\s\S]*?)-->/m.exec(wText);
      if (machineMatch) {
        try {
          const machine = JSON.parse(machineMatch[1].trim());
          if (machine && typeof machine === 'object') {
            machineObj = machine;
            if (machine?.members && typeof machine.members === 'object') {
              machineMembersByName = machine.members;
              membersArr = Object.values(machine.members);
            }
          }
        } catch { /* ignore malformed machine json */ }
      }
      // 按成员维度消警：账本行格式为 | 时间 | 事件 | 详情 |，事件以成员名开头（如 supervisor 回到在线）；
      // 机器级事件（hc core / 全员死 / 项目暂停）无具体成员，归机器维度。
      const extractRowCells = (row) => String(row).split('|').map((c) => c.trim()).filter(Boolean);
      const extractRowMemberName = (row) => {
        const eventText = extractRowCells(row)[1] ?? '';
        const firstToken = eventText.split(/\s+/).filter(Boolean)[0] ?? '';
        if (!firstToken || firstToken === 'hc') return null;
        if (machineMembersByName && Object.prototype.hasOwnProperty.call(machineMembersByName, firstToken)) return firstToken;
        if (/^[A-Za-z0-9_-]+$/.test(firstToken) && eventText.length > firstToken.length) return firstToken;
        return null;
      };
      const watchdogRowDimension = (row) => {
        const eventText = extractRowCells(row)[1] ?? '';
        if (/hc core/.test(eventText)) return 'machine:hc-core';
        if (/全员死|项目暂停|成员复活/.test(eventText)) return 'machine:project-pause';
        const memberName = extractRowMemberName(row);
        return memberName ? `member:${memberName}` : 'machine:project';
      };
      const isResolvedWatchdogRow = (row) => {
        if (!RESOLVED_RE.test(row)) return false;
        if (!WARN_RE.test(row)) return true;
        return /告警解除/.test(row);
      };
      const isRowStillActive = (row) => {
        // I-078 机器级行先于成员级判定：hc core 不可达 / 全员死·项目暂停 归 machine.hcCoreDown 与全局 state 管，不依赖 membersArr
        if (/hc core 不可达/.test(row)) {
          if (machineObj && machineObj.hcCoreDown !== undefined) return machineObj.hcCoreDown === true;
          // 旧账本缺 hcCoreDown 字段：state 已回 normal 且全员 st === normal 视为已恢复（watchdog 健康 tick 已补记「hc core 恢复」）
          return !(state === 'normal' && membersArr && membersArr.length > 0 && membersArr.every((m) => m?.st === 'normal'));
        }
        if (/全员死|项目暂停/.test(row)) return state === 'paused';
        // I-091：对账提醒行按磁盘闭环事实核验；必须排在 membersArr 早退之前，否则无 machine 块的账本永远 return true 不可达
        if (/对账提醒/.test(row)) return isReconcileAlertStillActive(dir, row);
        if (!membersArr || membersArr.length === 0) return true;
        // 成员级行优先看该成员自身机读状态（已恢复成员不再冒充其它成员的活跃告警）；查不到才回落全员 some 判定。
        const rowMemberName = extractRowMemberName(row);
        const specificMember = rowMemberName && machineMembersByName ? machineMembersByName[rowMemberName] : null;
        const membersToCheck = specificMember && typeof specificMember === 'object' ? [specificMember] : membersArr;
        // 会话新生阻塞行须先于通用 blocked 判定：看 rotateBlocked 而非 bl（watchdog 恢复后置 false 即自动解除）
        if (/会话新生阻塞|rotating_blocked/.test(row)) return membersToCheck.some((m) => m?.rotateBlocked === true);
        if (/blocked/i.test(row)) return membersToCheck.some((m) => m?.bl === true);
        if (/内存占用偏高/.test(row)) return membersToCheck.some((m) => m?.rssWarned === true);
        if (/疑似假闲置/.test(row)) return membersToCheck.some((m) => m?.falseIdleMtimeMs != null);
        if (/判定卡死/.test(row)) return membersToCheck.some((m) => m?.st === 'stuck');
        return true;
      };
      const rows = wText.split('\n').filter((l) => l.startsWith('| 2')).slice(0, 8);
      // 按维度从新到旧扫描（新在上）：某维度最新一行已恢复（RESOLVED_RE 且非 WARN_RE，
      // 「告警解除」行事件名词本身含 WARN 词形时同样视为该维度已恢复）则其旧告警不再触发，
      // 但绝不因一条已恢复行跳过整项目——其它成员仍活跃的告警行必须照常浮出。
      const resolvedDimensions = new Set();
      let topWarn = null;
      for (const row of rows) {
        const dimension = watchdogRowDimension(row);
        if (resolvedDimensions.has(dimension)) continue;
        if (isResolvedWatchdogRow(row)) {
          resolvedDimensions.add(dimension);
          continue;
        }
        if (WARN_RE.test(row) && isRowStillActive(row)) {
          topWarn = row;
          break;
        }
      }
      if (state === 'paused' || topWarn) {
        const cells = (topWarn || '').split('|').map((c) => c.trim()).filter(Boolean);
        alerts.push({
          project: basename(dir),
          dir,
          mode: entry.mode,
          registeredAt: entry.time,
          state,
          time: cells[0] || '',
          event: cells[1] || (state === 'paused' ? '项目暂停' : ''),
          detail: cells[2] || '',
        });
      }
    } catch { /* ignore */ }
  }
  return alerts;
}

// ---------- 079 S6（AT8/T276）邮局服务端接入：代理门禁 + 进程内常驻投递员 + /_portal/api/mail/* 接口 ----------

/**
 * 邮局代理门禁（S5 ws-gate 实例，全服务单例）：attachUpgrade 帧拦截/在看登记、proxyHttp HTTP 423、
 * 自有 POST /_portal/api/pane/keys 的 locked 423、投递员 ctx.gate（setPhase/isViewed/sawTypedInput）
 * 与 GET /_portal/api/mail/state 的 phase/until 真源，共用同一份窗格阶段。
 */
/**
 * 阶段 134 S1b（I-271/T559）：subcli 任务窗格只读判定（零阻塞、零同步子进程）。
 * 只查 L1 herdr 客户端内存快照（getRawTerminal / listRawTerminals），按 address / name / pane_id
 * 匹配终端；labels.kind === 'subcli' 时返回 { readOnly: true, jobId }，否则 false。绝不抛错。
 */
export function isSubcliReadOnlyPane(paneId) {
  const id = String(paneId || '');
  if (!id) return false;
  try {
    const client = coreHerdrClient;
    if (!client) return false;
    const labelsOf = (term) => {
      if (!term || typeof term !== 'object') return null;
      const candidates = [term.labels, term.raw?.labels, term.terminal?.labels, term.terminal?.raw?.labels];
      for (const candidate of candidates) {
        if (candidate && typeof candidate === 'object' && !Array.isArray(candidate)) return candidate;
      }
      return null;
    };
    const matchesId = (term) => Boolean(term && typeof term === 'object'
      && [term.address, term.name, term.pane_id, term.paneId, term.id, term.terminal_id, term.terminalId, term.hcTerm, term.terminal]
        .some((value) => value === id));
    let terminal = null;
    if (typeof client.getRawTerminal === 'function') {
      try {
        const raw = client.getRawTerminal(id);
        if (raw && typeof raw === 'object') terminal = raw;
      } catch { /* 继续走列表查找 */ }
    }
    if (!terminal || !matchesId(terminal)) {
      let list = null;
      if (typeof client.listRawTerminals === 'function') {
        try {
          list = workspaceSnapshotListFromValue(client.listRawTerminals());
        } catch {
          list = null;
        }
      }
      const found = Array.isArray(list) ? list.find((entry) => matchesId(entry) || matchesId(entry?.terminal) || matchesId(entry?.raw)) : null;
      if (found) terminal = found;
    }
    const labels = labelsOf(terminal);
    if (labels?.kind === 'subcli') {
      return { readOnly: true, jobId: labels.job ? String(labels.job) : '' };
    }
    return false;
  } catch {
    return false;
  }
}

export const mailGate = createWsGate({
  log: (msg) => console.warn(`[mail-gate] ${msg}`),
  isReadOnlyPane: (paneId) => isSubcliReadOnlyPane(paneId),
});

/** I-125 + I-314：按 gate 实例独立记录已标记为 rotating 的门禁窗格（跨轮次比对；离开 rotating 集合或更换终端后旧地址显式恢复输入）。 */
const rotatingGatePaneIdsByGate = new WeakMap();
function getTrackedRotatingPanes(gate) {
  if (!gate || typeof gate !== 'object') return new Set();
  let set = rotatingGatePaneIdsByGate.get(gate);
  if (!set) {
    set = new Set();
    rotatingGatePaneIdsByGate.set(gate, set);
  }
  return set;
}

/**
 * I-125：把 `lifecycle === 'rotating'` 的窗格集合同步到 ws-gate（严格排除 rotating_blocked）。
 * 集合内新窗格 `setRotating(paneId,true)` 拒收浏览器 / Ovis 原生 App 输入；先前标记但已离开集合
 * 的窗格 `setRotating(paneId,false)` 恢复。幂等、绝不抛错（gate 异常只跳过）。
 */
export function syncRotatingGatePanes(activeRotatingPaneIds, gate = mailGate) {
  const next = new Set();
  try {
    const list = activeRotatingPaneIds instanceof Set ? Array.from(activeRotatingPaneIds) : activeRotatingPaneIds;
    if (Array.isArray(list)) {
      for (const raw of list) {
        const id = String(raw ?? '').trim();
        if (id) next.add(id);
      }
    }
  } catch {
    return { rotating: [], released: [] };
  }
  const tracked = getTrackedRotatingPanes(gate);
  const released = [];
  if (!gate || typeof gate.setRotating !== 'function') {
    tracked.clear();
    return { rotating: Array.from(next), released };
  }
  const apply = (id, active) => {
    try { gate.setRotating(id, active); } catch { /* 单窗格失败不阻断其余 */ }
  };
  for (const id of tracked) {
    if (next.has(id)) continue;
    apply(id, false);
    released.push(id);
  }
  for (const id of next) {
    if (!tracked.has(id)) apply(id, true);
  }
  tracked.clear();
  for (const id of next) tracked.add(id);
  return { rotating: Array.from(next), released };
}

const ovis = createOvisProxy(undefined, mailGate);
ovis.setCodingHubAuthResolver(resolveCodingHubDeviceAuth);
ovis.setStrictWebBrowserCheck(isStrictWebBrowserRequest);
const agyProxy = createAgyProxy({ fetchUpstreamJson: ovis.fetchUpstreamJson });
const agentPanel = createAgentPanelProxy(WEB_ONLY ? { managed: false } : {});

export const ALLOWED_PORTAL_KEYS = new Set([
  'alt+m',
  'esc',
  'ctrl+c',
  'ctrl+o',
  'shift+tab',
  'ctrl+u',
]);

const PANE_ID_RE = /^[A-Za-z0-9._:@/-]{1,64}$/;

/**
 * 信号源判定（D-013）：识别 Ovis 手机原生 App（Android WebView X-Requested-With 或 iOS Capacitor 种植的 ch_native_app=1 Cookie）。
 * 命中时 GET / 直出顶层原生 Ovis 页面（不套 portal.html iframe），保留原生桥与 Change PC。
 */
export function isNativeOvisAppRequest(req) {
  const xrw = String(req?.headers?.['x-requested-with'] || '').trim().toLowerCase();
  if (xrw === 'sh.ovis.app') return true;
  const cookies = parseCookies(req?.headers?.cookie || '');
  if (cookies.get('ch_native_app') === '1') return true;
  return false;
}

export function isStrictWebBrowserRequest(req) {
  return isWebAuthScope() && !isNativeOvisAppRequest(req);
}

const OVIS_UPDATE_BLOCKED_PREFIXES = ['/api/updates', '/api/herdr/update'];

/**
 * 阶段 138（T585 / I-268 + C620）：Ovis 更新接口屏蔽判定（纯函数）。
 * `/api/updates`、`/api/herdr/update`（精确及 `/` 前缀）的非 GET 且非 HEAD 请求一律拦截；
 * GET / HEAD 放行透传。判定与请求来源无关（浏览器/手机 App、7320/7318 同口径），
 * 故 handler 必须在 `!isNativeOvisAppRequest(req)` 判断之前执行本判定。
 */
export function isOvisUpdatePathBlocked(method, pathname) {
  const verb = String(method ?? '').trim().toUpperCase();
  if (verb === 'GET' || verb === 'HEAD') return false;
  const path = String(pathname ?? '');
  return OVIS_UPDATE_BLOCKED_PREFIXES.some(
    (prefix) => path === prefix || path.startsWith(`${prefix}/`),
  );
}

/** 识别指定终端的引擎（供 POST /_portal/api/pane/keys 的 steer 智能映射使用）。 */
export async function detectPaneEngine(paneId, runHc = hcRunAsync) {
  const r = await runHc(['get', paneId], 4000);
  if (r.error || !r.out) return { ok: false, error: r.error || `无法查询终端 ${paneId}` };
  let j;
  try { j = JSON.parse(r.out); } catch { return { ok: false, error: `hc get ${paneId} 输出非 JSON` }; }
  if (j?.error) return { ok: false, error: j.error.message || `终端 ${paneId} 不存在` };
  if (j.state && j.state !== 'live') return { ok: false, error: `终端 ${paneId} 当前状态为 ${j.state}` };
  const fgName = String(j?.foreground?.name || '');
  const fgArgv = Array.isArray(j?.foreground?.argv) ? j.foreground.argv.join(' ') : String(j?.foreground?.argv || '');
  const hcAgentName = String(j.agent || j?.status?.app || '');
  let engine =
    engineFromHcAgent(hcAgentName) ||
    // Kimi Code CLI（阶段 042 · I-047）：hc 原生 agent 名 kimi-code；注册表未收录时显式映射（兼容旧 engines.json）
    (hcAgentName.toLowerCase() === 'kimi-code' ? 'kimi' : null) ||
    matchCustomShellEngine(fgArgv, fgName) ||
    null;
  if (!engine) {
    const low = fgName.toLowerCase();
    if (low === 'agy') engine = 'agy';
    else if (low === 'codex') engine = 'codex';
    else if (low === 'claude') engine = 'claude';
    else if (low === 'kimi' || low === 'kimi-code') engine = 'kimi';
  }
  return { ok: true, engine, pane: j };
}

/** 根据引擎推导插话快捷键（D-013：agy→alt+m，codex/zcode/pi/kimi→esc，claude 直接回车无需前置键；kimi 与 pi 同为 ESC 中断/聚焦输入的终端 TUI，随阶段 042 纳管）。 */
export function resolveSteerKeyForEngine(engine) {
  if (engine === 'agy') return { key: 'alt+m', skipped: false };
  if (engine === 'codex' || engine === 'zcode' || engine === 'pi' || engine === 'kimi') return { key: 'esc', skipped: false };
  if (engine === 'claude') {
    return { key: null, skipped: true, message: 'Claude 直接回车即可插话，无需前置快捷键' };
  }
  return { key: null, skipped: false, error: `暂不支持对引擎 "${engine || 'unknown'}" 自动插话，请使用右侧快捷键下拉手动发送` };
}

/**
 * 079 S6（D6/AT8）：自有 pane/keys 路由复用 S5 ws-gate 门禁读体。httpGuard 只对门禁路径生效且
 * 会消费请求流：locked → {locked:true}（调用方回 423）；否则把已消费前缀 + 剩余流按原字节拼回
 * 请求体 JSON（空体回 {}，与旧 readBody 行为一致；解析失败由调用方回 400）。
 */
async function readPaneBodyViaGate(req) {
  const guard = await mailGate.httpGuard(req);
  if (guard && guard.engaged && (guard.status === 413 || guard.code === 'payload_too_large')) {
    if (guard.rest) guard.rest.resume(); // 排空剩余请求体残流
    return { locked: false, status: 413, code: 'payload_too_large', error: guard.error || '请求体超过 1 MiB 限制', tooLarge: true };
  }
  if (guard && guard.engaged && guard.locked) {
    if (guard.rest) guard.rest.resume(); // 丢弃剩余请求体
    // I-125：保留门禁原因码（rotating / mail_delivering），由调用方回 423 时原样带出。
    // 阶段 134 S1b：只读窗格保留 subcli_readonly 码与提示文案（error 字段）。
    return {
      locked: true,
      code: guard.code || 'mail_delivering',
      ...(guard.code === WS_GATE_READONLY_CODE || guard.readOnly
        ? { readOnly: true, error: guard.error || WS_GATE_READONLY_MESSAGE, jobId: guard.jobId || '' }
        : {}),
    };
  }
  let text = guard && guard.prefix && guard.prefix.length ? guard.prefix.toString('utf8') : '';
  if (guard && guard.rest) {
    try {
      for await (const chunk of guard.rest) text += chunk.toString('utf8');
    } catch {
      /* 截断体交由 JSON.parse 失败 → 400 */
    }
  }
  return { locked: false, body: JSON.parse(text || '{}') };
}

async function handlePortalPaneKeys(req, _res, json, { runHc = hcRunAsync } = {}) {
  if (req.method !== 'POST') return json(405, { error: '仅支持 POST' });
  const og = checkSameOrigin(req);
  if (!og.ok) return json(403, { error: og.reason, code: 'invalid_origin' });
  const ct = String(req.headers['content-type'] || '');
  if (!/^application\/json\b/i.test(ct)) {
    return json(415, { error: 'POST 请求必须携带 Content-Type: application/json', code: 'unsupported_media_type' });
  }
  const auth = await verifyPortalAuth(req);
  if (!auth.authenticated) {
    return json(401, { error: '未鉴权：请先完成门户设备白名单认证', code: 'unauthorized' });
  }
  if (auth.role === 'watch') {
    return json(403, { error: '只读观察设备无权向终端发送快捷键', code: 'forbidden_watch_role' });
  }
  let body;
  try {
    // 079 S6（D6/AT8）：自有 POST /_portal/api/pane/keys 复用 S5 ws-gate 的 isGuardedMailPost/httpGuard
    // 实现 locked 真锁——pane_id 处于 locked → 423 {ok:false, code:"mail_delivering"}；未拦截时把门禁
    // 已消费的请求体前缀按原字节恢复（httpGuard 消费过流，旧 readBody 无法再读）。
    const guarded = await readPaneBodyViaGate(req);
    if (guarded.tooLarge || guarded.status === 413 || guarded.code === 'payload_too_large') {
      return json(413, { ok: false, code: 'payload_too_large', error: guarded.error || '请求体超过 1 MiB 限制' });
    }
    if (guarded.locked) {
      if (guarded.code === WS_GATE_READONLY_CODE || guarded.readOnly) {
        return json(423, { ok: false, code: WS_GATE_READONLY_CODE, error: guarded.error || WS_GATE_READONLY_MESSAGE });
      }
      if (guarded.code && guarded.code !== 'mail_delivering') return json(423, { ok: false, code: guarded.code });
      return json(423, { ok: false, code: 'mail_delivering' });
    }
    body = guarded.body;
  } catch (err) {
    if (err?.statusCode === 413 || err?.code === 'payload_too_large') return json(413, { ok: false, code: 'payload_too_large', error: err.message || '请求体超过 1 MiB 限制' });
    return json(400, { error: '非法 JSON 请求体' });
  }
  const paneId = String(body?.pane_id || '').trim();
  if (!paneId || paneId.startsWith('-') || !PANE_ID_RE.test(paneId)) {
    return json(400, { error: '缺少或非法的 pane_id', code: 'invalid_pane_id' });
  }
  const action = String(body?.action || (body?.key ? 'key' : 'steer')).trim().toLowerCase();
  let resolvedKey = null;
  let engine = null;
  if (action === 'steer') {
    const det = await detectPaneEngine(paneId, runHc);
    if (!det.ok) return json(404, { error: det.error, code: 'pane_unavailable' });
    engine = det.engine;
    const mapped = resolveSteerKeyForEngine(engine);
    if (mapped.skipped) {
      return json(200, { ok: true, skipped: true, pane_id: paneId, engine, message: mapped.message });
    }
    if (!mapped.key) {
      return json(400, { error: mapped.error, code: 'unsupported_engine', engine });
    }
    resolvedKey = mapped.key;
  } else if (action === 'key') {
    const rawKey = String(body?.key || '').trim().toLowerCase();
    if (!ALLOWED_PORTAL_KEYS.has(rawKey)) {
      return json(400, {
        error: `不允许的快捷键 "${rawKey}"（白名单：${[...ALLOWED_PORTAL_KEYS].join(', ')}）`,
        code: 'disallowed_key',
      });
    }
    resolvedKey = rawKey;
  } else {
    return json(400, { error: `非法 action: ${action}`, code: 'invalid_action' });
  }

  const sent = await runHc(['keys', paneId, resolvedKey], 5000);
  if (sent.error || sent.status !== 0) {
    return json(502, {
      error: sent.error || `hc keys ${paneId} ${resolvedKey} 执行失败 (exit ${sent.status})`,
      code: 'hc_keys_failed',
    });
  }
  return json(200, { ok: true, pane_id: paneId, engine, key: resolvedKey });
}

const PORTAL_DEVICE_COOKIE_NAMES = [
  DEVICE_COOKIE_NAME,
  'ch_ovis_device',
  'mc_device',
  'mc_ovis_device',
  'ovis_device',
  'ch_herdr_web_device',
  'mc_herdr_web_device',
  'herdr_web_device',
];

/** 提取与 verifyPortalAuth 完全一致的设备令牌候选（8 个 Cookie + Authorization: Device/Bearer）。 */
function extractPortalDeviceCandidates(req) {
  if (isStrictWebBrowserRequest(req)) {
    const cookies = parseCookies(req?.headers?.cookie || '');
    return [cookies.get(WEB_DEVICE_COOKIE_NAME)].filter(Boolean);
  }
  const cookies = parseCookies(req.headers?.cookie || '');
  const authHdr = String(req.headers?.authorization || '').trim();
  const deviceHdr = /^device\s+(.+)$/i.exec(authHdr)?.[1]?.trim() ?? null;
  const bearerHdr = /^bearer\s+(.+)$/i.exec(authHdr)?.[1]?.trim() ?? null;
  return [
    ...PORTAL_DEVICE_COOKIE_NAMES.map((name) => cookies.get(name)),
    deviceHdr,
    bearerHdr,
  ].filter(Boolean);
}

/**
 * 086 S1（D4 / C144）：供 Ovis 代理代为鉴权使用——只查 CodingHub 白名单，绝不回落问 Ovis。
 * 返回 { matched: true, role, deviceId } 或 null；watch 角色由调用方自行决定不注入主令牌。
 */
export function resolveCodingHubDeviceAuth(req) {
  const hit = matchWhitelistedToken(extractPortalDeviceCandidates(req));
  if (!hit) return null;
  return { matched: true, role: hit.device.role || 'drive', deviceId: hit.device.id || null };
}

/** 统一门户鉴权：优先核验 CodingHub 独立白名单（绝不回落同步 Ovis 名单），并向下兼容 Ovis 原生 Token/设备鉴权。 */
async function verifyPortalAuth(req) {
  const mcHit = matchWhitelistedToken(extractPortalDeviceCandidates(req));
  if (mcHit) {
    return {
      required: true,
      authenticated: true,
      via: 'device',
      source: mcHit.device.source || 'codinghub',
      role: mcHit.device.role || 'drive',
      deviceId: mcHit.device.id,
      label: mcHit.device.label,
    };
  }

  if (isStrictWebBrowserRequest(req)) {
    return {
      required: true,
      authenticated: false,
      reason: 'codinghub_auth_required',
    };
  }

  const ovisAuth = await ovis.verifyRequestAuth(req);
  if (ovisAuth.authenticated) {
    // 仅在 Ovis 确实配置了鉴权且验证通过时放行；若 Ovis 未配鉴权（authConfigured=false），门户仍须走 CodingHub 独立鉴权！
    if (ovisAuth.required) {
      return ovisAuth;
    }
  }
  return {
    required: true,
    authenticated: false,
    reason: 'codinghub_auth_required',
  };
}

/** 已鉴权 agy 会话只读接口接管：供主调度器在通用代理与浏览器拒绝名单之前调用，未鉴权零进入。 */
async function tryHandleAgyConversation(req, res, url) {
  const auth = await verifyPortalAuth(req);
  if (!auth.authenticated) return false;
  return agyProxy.tryHandle(req, res, url);
}

function getClientIp(req) {
  const raw = String(req.socket?.remoteAddress || '127.0.0.1');
  return raw.startsWith('::ffff:') ? raw.slice(7) : raw;
}

function defaultDeviceLabel(req) {
  const ua = String(req.headers?.['user-agent'] || '');
  if (/iPhone|iPad/i.test(ua)) return 'iOS Browser';
  if (/Android/i.test(ua)) return 'Android Browser';
  if (/Edg\//i.test(ua)) return 'Edge Browser';
  if (/Chrome\//i.test(ua)) return 'Chrome Browser';
  if (/Firefox\//i.test(ua)) return 'Firefox Browser';
  if (/Safari\//i.test(ua)) return 'Safari Browser';
  return 'Web Browser';
}

async function handlePortalAuthApi(subPath, req, res, json) {
  if (!['GET', 'HEAD', 'OPTIONS'].includes(req.method || 'GET')) {
    const og = checkSameOrigin(req);
    if (!og.ok) return json(403, { error: og.reason, code: 'invalid_origin' });
    const ct = String(req.headers['content-type'] || '');
    if (!/^application\/json\b/i.test(ct)) {
      return json(415, { error: 'POST 请求必须携带 Content-Type: application/json', code: 'unsupported_media_type' });
    }
  }

  // 退出登录只清本机 Cookie（绝不吊销白名单）；放在鉴权检查之前，已过期/已吊销浏览器也能清干净。
  if (req.method === 'POST' && subPath === '/logout') {
    res.writeHead(200, {
      'Content-Type': 'application/json; charset=utf-8',
      'Cache-Control': 'no-store',
      'Set-Cookie': [clearPasswordStepCookie(), ...clearDeviceCookies()],
    });
    return res.end(JSON.stringify({ ok: true, loggedOut: true }));
  }

  if (req.method === 'GET' && subPath === '/status') {
    const auth = await verifyPortalAuth(req);
    const state = ensureAuthState();
    const tokStatus = getPairingTokenStatus();
    const cookies = parseCookies(req.headers?.cookie || '');
    const pwStepPassed = verifyPasswordStepToken(cookies.get(getPasswordStepCookieName()));
    const firstBootstrapAvailable = isFirstDeviceBootstrapAvailable();
    if (!auth.authenticated) {
      return json(200, {
        ok: true,
        authenticated: false,
        passwordStepPassed: pwStepPassed,
        firstBootstrapAvailable,
        // 阶段 097 / T448：首机仍为默认初始密码时，第一步通过后必须停留在强制改密框（刷新不回退、不错进 Token 框）。
        bootstrapPasswordChangeRequired: Boolean(pwStepPassed && firstBootstrapAvailable && state.isDefaultPassword),
        tokenWindowOpen: tokStatus.open,
        tokenExpiresAt: tokStatus.expiresAt,
        tokenRemainingSeconds: tokStatus.remainingSeconds,
      });
    }
    return json(200, {
      ok: true,
      authenticated: true,
      via: auth.via,
      role: auth.role || 'drive',
      deviceId: auth.deviceId || null,
      username: state.username,
      isDefaultPassword: Boolean(state.isDefaultPassword),
      tokenWindowOpen: tokStatus.open,
      tokenExpiresAt: tokStatus.expiresAt,
      tokenRemainingSeconds: tokStatus.remainingSeconds,
      tokenCreatedBy: tokStatus.createdBy,
      devices: listSafeDevices(),
    });
  }

  if (req.method === 'POST' && subPath === '/login-password') {
    let body;
    try { body = await readBody(req); } catch (err) { if (err?.statusCode === 413 || err?.code === 'payload_too_large') return json(413, { error: err.message || '请求体超过大小限制', code: 'payload_too_large' }); return json(400, { error: '非法 JSON 请求体' }); }
    const v = verifyCredentials(body.username, body.password, getClientIp(req));
    if (!v.ok) return json(v.status || 401, { error: v.error });
    // Docker 友好首设备免 SSH 直通（D-020 / 阶段 067）：全新安装态密码校验通过后免一次性 Token 直接入白名单。
    // 阶段 097 / T448：全新安装仍为默认初始密码时必须先强制改密——绝不调用 markFirstDeviceClaimed()、
    // 绝不入白名单、绝不签 ch_device，只签发短效 ch_pw_ok 供 /bootstrap-complete 完成改密。
    // 任何 await 之前先同步判定引导可用性；非默认密码（管理员已 SSH 预先改密）保持原一步直入白名单。
    if (isFirstDeviceBootstrapAvailable()) {
      if (v.isDefaultPassword === true) {
        const pwStepToken = signPasswordStepToken(v.username);
        res.writeHead(200, {
          'Content-Type': 'application/json; charset=utf-8',
          'Cache-Control': 'no-store',
          'Set-Cookie': buildPasswordStepCookie(pwStepToken),
        });
        return res.end(JSON.stringify({
          ok: true,
          step: 'bootstrap_change_password_required',
          bootstrap: true,
          username: v.username,
          isDefaultPassword: true,
        }));
      }
      markFirstDeviceClaimed();
      const label = String(body.label || defaultDeviceLabel(req)).trim().slice(0, 48);
      const added = addWhitelistedDevice({
        label,
        role: 'drive',
        source: 'codinghub',
      });
      res.writeHead(200, {
        'Content-Type': 'application/json; charset=utf-8',
        'Cache-Control': 'no-store',
        'Set-Cookie': [clearPasswordStepCookie(), ...buildDeviceCookies(added.rawToken)],
      });
      return res.end(JSON.stringify({
        ok: true,
        step: 'done',
        whitelisted: true,
        bootstrap: true,
        username: v.username,
        isDefaultPassword: v.isDefaultPassword,
        device: { id: added.device.id, label: added.device.label, role: added.device.role },
      }));
    }
    const stepToken = signPasswordStepToken(v.username);
    const tokStatus = getPairingTokenStatus();
    res.writeHead(200, {
      'Content-Type': 'application/json; charset=utf-8',
      'Cache-Control': 'no-store',
      'Set-Cookie': buildPasswordStepCookie(stepToken),
    });
    return res.end(JSON.stringify({
      ok: true,
      step: 'token_required',
      username: v.username,
      isDefaultPassword: v.isDefaultPassword,
      tokenWindowOpen: tokStatus.open,
      tokenExpiresAt: tokStatus.expiresAt,
      tokenRemainingSeconds: tokStatus.remainingSeconds,
    }));
  }

  if (req.method === 'POST' && subPath === '/verify-token') {
    const cookies = parseCookies(req.headers?.cookie || '');
    if (!verifyPasswordStepToken(cookies.get(getPasswordStepCookieName()))) {
      return json(401, { error: '请先完成第一步账号密码验证', code: 'password_step_required' });
    }
    let body;
    try { body = await readBody(req); } catch (err) { if (err?.statusCode === 413 || err?.code === 'payload_too_large') return json(413, { error: err.message || '请求体超过大小限制', code: 'payload_too_large' }); return json(400, { error: '非法 JSON 请求体' }); }
    const consumed = consumePairingToken(body.token);
    if (!consumed.ok) {
      return json(403, { error: consumed.error, code: consumed.code });
    }
    const label = String(body.label || defaultDeviceLabel(req)).trim().slice(0, 48);
    const added = addWhitelistedDevice({
      label,
      role: 'drive',
      source: 'codinghub',
    });
    res.writeHead(200, {
      'Content-Type': 'application/json; charset=utf-8',
      'Cache-Control': 'no-store',
      'Set-Cookie': [clearPasswordStepCookie(), ...buildDeviceCookies(added.rawToken)],
    });
    return res.end(JSON.stringify({
      ok: true,
      whitelisted: true,
      device: { id: added.device.id, label: added.device.label, role: added.device.role },
    }));
  }

  // 阶段 097 / T448：全新安装首机强制改密并免配对码入永久白名单（仅接受第一步签发的短效 ch_pw_ok）。
  if (req.method === 'POST' && subPath === '/bootstrap-complete') {
    const cookies = parseCookies(req.headers?.cookie || '');
    if (!verifyPasswordStepToken(cookies.get(getPasswordStepCookieName()))) {
      return json(401, { error: '请先完成第一步账号密码验证', code: 'password_step_required' });
    }
    // ② 任何 await 之前先同步校验引导可用性：已被并发或既有设备锁闭则立刻 409，改密与入白名单都不发生。
    if (!isFirstDeviceBootstrapAvailable()) {
      return json(409, { error: '首机免配对码引导已关闭，请走标准两步配对登录', code: 'bootstrap_already_claimed' });
    }
    let body;
    try { body = await readBody(req); } catch (err) { if (err?.statusCode === 413 || err?.code === 'payload_too_large') return json(413, { error: err.message || '请求体超过大小限制', code: 'payload_too_large' }); return json(400, { error: '非法 JSON 请求体' }); }
    // ④ readBody 期间可能被另一请求抢占：await 之后再次同步复检，杜绝并发竞态。
    if (!isFirstDeviceBootstrapAvailable()) {
      return json(409, { error: '首机免配对码引导已关闭，请走标准两步配对登录', code: 'bootstrap_already_claimed' });
    }
    // ⑤ 零 await 同步完成改密与入白名单（改密不合规时尚未锁闭 firstDeviceClaimed，允许重填）。
    const r = completeFirstDeviceBootstrapPassword(body.newPassword);
    if (!r.ok) return json(r.status || 400, { error: r.error, code: r.code });
    const label = String(body.label || defaultDeviceLabel(req)).trim().slice(0, 48);
    const added = addWhitelistedDevice({
      label,
      role: 'drive',
      source: 'codinghub',
    });
    res.writeHead(200, {
      'Content-Type': 'application/json; charset=utf-8',
      'Cache-Control': 'no-store',
      'Set-Cookie': [clearPasswordStepCookie(), ...buildDeviceCookies(added.rawToken)],
    });
    return res.end(JSON.stringify({
      ok: true,
      step: 'done',
      whitelisted: true,
      bootstrap: true,
      username: r.username,
      isDefaultPassword: false,
      device: { id: added.device.id, label: added.device.label, role: added.device.role },
    }));
  }

  // 以下管理接口仅允许已入白名单设备访问
  const auth = await verifyPortalAuth(req);
  if (!auth.authenticated) {
    return json(401, { error: '未鉴权：仅白名单设备可执行此操作', code: 'unauthorized' });
  }
  if (auth.role === 'watch') {
    return json(403, { error: '只读观察设备无权执行管理操作' });
  }

  if (req.method === 'POST' && subPath === '/change-password') {
    let body;
    try { body = await readBody(req); } catch (err) { if (err?.statusCode === 413 || err?.code === 'payload_too_large') return json(413, { error: err.message || '请求体超过大小限制', code: 'payload_too_large' }); return json(400, { error: '非法 JSON 请求体' }); }
    const r = changePassword(body.currentPassword, body.newPassword);
    if (!r.ok) return json(r.status || 400, { error: r.error });
    return json(200, { ok: true, isDefaultPassword: r.isDefaultPassword });
  }

  if (req.method === 'POST' && subPath === '/token/generate') {
    const resTok = generatePairingToken({ createdBy: 'web' });
    return json(200, { ok: true, ...resTok });
  }

  if (req.method === 'POST' && subPath === '/token/close') {
    const r = closePairingToken();
    return json(200, { ok: true, ...r });
  }

  if (req.method === 'POST' && subPath === '/devices/revoke') {
    let body;
    try { body = await readBody(req); } catch (err) { if (err?.statusCode === 413 || err?.code === 'payload_too_large') return json(413, { error: err.message || '请求体超过大小限制', code: 'payload_too_large' }); return json(400, { error: '非法 JSON 请求体' }); }
    if (!body.id) return json(400, { error: '缺少设备 id' });
    const r = revokeWhitelistedDevice(String(body.id));
    if (!r.ok) return json(404, { error: r.error });
    if (!isWebAuthScope()) await ovis.revokeDeviceInOvis(String(body.id));
    return json(200, { ok: true, removed: r.removed, devices: listSafeDevices() });
  }

  return json(404, { error: 'not found' });
}

async function handleInitializer(subUrl, req, res, json) {
  const parsedUrl = new URL(subUrl, 'http://x');
  const subPath = parsedUrl.pathname;

  // 静态页面与图标脚本允许加载壳页，由前端调 /_init/api/health 判定鉴权态并引导登录
  if (req.method === 'GET' && (subPath === '/' || subPath === '/index.html')) {
    if (!existsSync(INDEX_HTML)) return json(500, { error: 'web/index.html 缺失' });
    res.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8', 'Cache-Control': 'no-cache' });
    return res.end(readFileSync(INDEX_HTML));
  }
  if (req.method === 'GET' && subPath === '/agent-icons.js') {
    if (!existsSync(AGENT_ICONS_JS)) return json(404, { error: 'agent-icons.js 缺失' });
    res.writeHead(200, { 'Content-Type': 'application/javascript; charset=utf-8', 'Cache-Control': 'no-cache' });
    return res.end(readFileSync(AGENT_ICONS_JS));
  }
  // 全局中英双语引擎（阶段 069 · S1）：与 agent-icons.js 同型静态路由，鉴权前放行由页面自判登录态
  if (req.method === 'GET' && subPath === '/i18n.js') {
    if (!existsSync(I18N_JS)) return json(404, { error: 'i18n.js 缺失' });
    res.writeHead(200, { 'Content-Type': 'application/javascript; charset=utf-8', 'Cache-Control': 'no-cache' });
    return res.end(readFileSync(I18N_JS));
  }

  // 非 GET/HEAD/OPTIONS 请求强制校验同源 Origin/Sec-Fetch-Site 与 Content-Type: application/json（防跨站 CSRF）
  if (!['GET', 'HEAD', 'OPTIONS'].includes(req.method || 'GET')) {
    const og = checkSameOrigin(req);
    if (!og.ok) return json(403, { error: og.reason, code: 'invalid_origin' });
    const ct = String(req.headers['content-type'] || '');
    if (!/^application\/json\b/i.test(ct)) {
      return json(415, { error: 'POST 请求必须携带 Content-Type: application/json', code: 'unsupported_media_type' });
    }
  }

  // 统一门户鉴权（独立 CodingHub 白名单 + Ovis 原生鉴权兼容）
  const auth = await verifyPortalAuth(req);
  if (!auth.authenticated) {
    return json(401, {
      error: '未鉴权：请先完成门户登录认证（账号密码 + 一次性 Token），认证通过后本设备永久入白名单',
      code: 'unauthorized',
      reason: auth.reason || 'codinghub_auth_required',
      authRequired: true,
    });
  }

  // watch 只读角色统一拦截：所有非 GET/HEAD/OPTIONS 写/管理请求一律 403（覆盖 schedules/preview/scaffold/save/sync/watchdogs/remove/rotate/subcli gc 等全部写接口）。
  if (!['GET', 'HEAD', 'OPTIONS'].includes(req.method || 'GET') && auth.role === 'watch') {
    const code = subPath.startsWith('/api/rotate/') ? 'forbidden_watch_role' : 'forbidden_watch';
    return json(403, { error: '只读角色无权执行写操作', code });
  }

  if (req.method === 'GET' && subPath === '/api/health') {
    return json(200, {
      ok: true,
      v: PKG_VERSION,
      port: PORT,
      homeDir: homedir(),
      allowedRoots: allowedRoots(),
      auth: { required: auth.required, authenticated: true, via: auth.via, role: auth.role || 'drive' },
    });
  }

  if (req.method === 'GET' && subPath === '/api/alerts') {
    return json(200, { ok: true, alerts: await collectWatchdogAlerts(), projects: readWatchdogRegistry() });
  }

  if (req.method === 'GET' && (subPath === '/api/watchdogs' || subPath === '/api/watchdog/registry')) {
    const ls = await hcLsAsync();
    return json(200, { ok: true, projects: await scanWatchdogRegistry({ runTicks: false, liveTerminals: ls.terminals }) });
  }

  if (req.method === 'POST' && subPath === '/api/watchdogs/remove') {
    let body;
    try { body = await readBody(req); } catch (err) { if (err?.statusCode === 413 || err?.code === 'payload_too_large') return json(413, { error: err.message || '请求体超过大小限制', code: 'payload_too_large' }); return json(400, { error: '非法 JSON 请求体' }); }
    if (!body.dir) return json(400, { error: '缺少 dir' });
    const dir = expandHome(body.dir);
    const guard = forBrowse(dir);
    if (!guard.ok) return json(403, { error: guard.reason });
    const realTarget = existsSync(guard.resolved) ? realpathSync(guard.resolved) : guard.resolved;
    cancelProjectWatchdogTick(realTarget);
    await stopWatchdogProjectAsync(realTarget);
    unregisterWatchdogProject(realTarget);
    const remaining = await scanWatchdogRegistry({ runTicks: false, enrich: false });
    return json(200, { ok: true, removed: realTarget, projects: remaining });
  }

  // ---------- 会话新生（阶段 021 · D-014 第 5 条）：全局配置读写 + 面板触发 ----------

  if (req.method === 'GET' && subPath === '/api/rotate/settings') {
    return json(200, {
      ok: true,
      settings: readRotateSettings(),
      defaults: { ...DEFAULT_ROTATE_SETTINGS },
      path: getRotateSettingsPath(),
    });
  }

  if (req.method === 'POST' && subPath === '/api/rotate/settings') {
    if (auth.role === 'watch') {
      return json(403, { error: '只读观察设备无权修改全局会话新生设置', code: 'forbidden_watch_role' });
    }
    let body;
    try { body = await readBody(req); } catch (err) { if (err?.statusCode === 413 || err?.code === 'payload_too_large') return json(413, { error: err.message || '请求体超过大小限制', code: 'payload_too_large' }); return json(400, { error: '非法 JSON 请求体' }); }
    // 兼容两种承载形状：{ settings: {...} } 或键平铺 body 本身（前端表单直发 settings）
    const patch = body?.settings && typeof body.settings === 'object' && !Array.isArray(body.settings)
      ? body.settings
      : body;
    try {
      const next = writeRotateSettings(patch);
      return json(200, { ok: true, settings: next, path: getRotateSettingsPath() });
    } catch (e) {
      // writeRotateSettings 抛错 = 入参非法（未知键 / 非布尔 warnEnabled / 数值键非 number），一律 400 带原因
      return json(400, { error: `保存全局会话新生设置失败：${e.message}`, code: 'invalid_rotate_settings' });
    }
  }

  if (req.method === 'POST' && subPath === '/api/rotate/settings/reset') {
    if (auth.role === 'watch') {
      return json(403, { error: '只读观察设备无权重置全局会话新生设置', code: 'forbidden_watch_role' });
    }
    const next = resetRotateSettings();
    return json(200, { ok: true, settings: next, path: getRotateSettingsPath() });
  }

  // 换 Agent 重生能力清单（阶段 042 · I-029）：纯只读消费 agent-panel 持久化数据，零鉴权管理、零上游网络拉模
  // 红线：本端点返回结构（{ ok, updatedAt, agents }）是 test-stage042 V2/V3 逐字契约，绝不因新增端点改动。
  if (req.method === 'GET' && subPath === '/api/rotate/capabilities') {
    return json(200, await collectRotateCapabilities());
  }

  // subcli omp 模型清单（阶段 094 S8a · I-214）：只读、异步 execFile、60s 缓存；
  // omp 缺失/超时/坏 JSON 一律优雅降级为空清单，绝不 500；watch 只读角色放行（同 capabilities 鉴权链）。
  if (req.method === 'GET' && subPath === '/api/subcli/omp-models') {
    return json(200, await collectOmpSubcliModels());
  }

  if (req.method === 'POST' && subPath === '/api/rotate/trigger') {
    if (auth.role === 'watch') {
      return json(403, { error: '只读观察设备无权触发会话新生', code: 'forbidden_watch_role' });
    }
    let body;
    try { body = await readBody(req); } catch (err) { if (err?.statusCode === 413 || err?.code === 'payload_too_large') return json(413, { error: err.message || '请求体超过大小限制', code: 'payload_too_large' }); return json(400, { error: '非法 JSON 请求体' }); }
    const dir = expandHome(String(body?.dir || '').trim());
    if (!dir) return json(400, { error: '缺少 dir' });
    const guard = forBrowse(dir);
    if (!guard.ok) return json(403, { error: guard.reason });
    const role = String(body?.role || '').trim();
    const mode = String(body?.mode || '').trim().toLowerCase();
    if (!['auto', 'force', 'cancel'].includes(mode)) {
      return json(400, { error: `非法 mode: ${mode}（仅 auto / force / cancel）`, code: 'invalid_mode' });
    }
    let proj;
    try {
      proj = readProject(guard.resolved);
    } catch {
      return json(400, { error: '目标项目 roster.md 解析失败' });
    }
    if (!proj.initialized) return json(400, { error: '目标未初始化（无 ledger/roster.md）', code: 'not_initialized' });
    const member = (proj.members || []).find((m) => m.role === role);
    if (!member || member.role === 'human') {
      return json(400, { error: `角色 ${role || '（空）'} 不在目标项目 roster 成员表中`, code: 'invalid_role' });
    }
    if (!member.hcTerm || member.hcTerm === '—') {
      return json(400, { error: `角色 ${role} 未锁定 hc 终端，无法触发会话新生`, code: 'role_no_term' });
    }
    // 换 Agent 重生（阶段 042 · I-029）：可选 target* 严格白名单校验，非空才透传 --engine/--model/--effort
    // （S3 rotate.mjs 通用 --k v 解析，顺序无关；非法入参一律 400，绝不落到子进程）
    const engineV = sanitizeRotateTargetArg(body?.targetEngine, { isEngine: true });
    if (!engineV.ok) return json(400, { error: `targetEngine ${engineV.reason}`, code: 'invalid_target_engine' });
    const modelV = sanitizeRotateTargetArg(body?.targetModel);
    if (!modelV.ok) return json(400, { error: `targetModel ${modelV.reason}`, code: 'invalid_target_model' });
    const effortV = sanitizeRotateTargetArg(body?.targetEffort);
    if (!effortV.ok) return json(400, { error: `targetEffort ${effortV.reason}`, code: 'invalid_target_effort' });
    if (effortV.value) {
      const effectiveEngine = engineV.value || member.engine || '';
      if (effectiveEngine && !validateEngineEffort(effectiveEngine, effortV.value)) {
        return json(400, {
          error: `targetEffort 不被引擎 ${effectiveEngine} 支持: ${effortV.value}`,
          code: 'invalid_target_effort',
        });
      }
    }
    const rotateScript = resolveRotateScriptPath(guard.resolved, proj.mode);
    const childArgs = [rotateScript, role, '--project-root', guard.resolved];
    if (engineV.value) childArgs.push('--engine', engineV.value);
    if (modelV.value) childArgs.push('--model', modelV.value);
    if (effortV.value) childArgs.push('--effort', effortV.value);
    const childEnv = buildRotateChildEnv();

    if (mode === 'force') {
      // force：--force 会阻塞等待写作限时（默认 3 分钟）之后再做手术，门户是单线程服务，
      // 绝不能同步等——必须 detached 拉起（spawn + unref）立即返回已启动与 pid。
      // I-079：skipWait === true（严格布尔白名单，绝不透传任意用户输入）→ 注入固定 1s 写作限时
      // （ROTATE_FORCE_WAIT_MS 常量），原会话故障/卡死场景跳过写作等待立即硬切。
      const skipWait = body?.skipWait === true;
      if (skipWait) childEnv.ROTATE_FORCE_WAIT_MS = '1000';
      const procKey = `${guard.resolved}::${role}`;
      if (activeRotateProcs.has(procKey)) {
        return json(409, { error: `${role} 已有强制重生进程在执行（pid=${activeRotateProcs.get(procKey)}）`, code: 'rotate_in_progress' });
      }
      let stderrFd = null;
      try {
        const logDir = join(guard.resolved, 'work', 'handoffs', role);
        mkdirSync(logDir, { recursive: true });
        stderrFd = openSync(join(logDir, 'rotate.log'), 'a', 0o600);
        const child = spawn(process.execPath, [...childArgs, '--force'], {
          cwd: guard.resolved,
          env: childEnv,
          detached: true,
          stdio: ['ignore', 'ignore', stderrFd],
        });
        try { closeSync(stderrFd); stderrFd = null; } catch { /* ignore */ }
        child.unref();
        activeRotateProcs.set(procKey, child.pid);
        // 兜底杀手：force 子进程自身有分级超时（写作限时 + 手术各阶段超时），20 分钟仍不退则 SIGTERM
        // 防僵尸条目永占在册表（中途误杀留 switching 锁交 watchdog 死锁检测接管）。
        const killer = setTimeout(() => {
          try { child.kill('SIGTERM'); } catch { /* ignore */ }
        }, 20 * 60_000);
        killer.unref?.();
        const cleanup = () => {
          clearTimeout(killer);
          if (activeRotateProcs.get(procKey) === child.pid) activeRotateProcs.delete(procKey);
        };
        child.on('close', cleanup);
        child.on('error', cleanup);
        return json(200, {
          ok: true,
          started: true,
          mode,
          role,
          hcTerm: member.hcTerm,
          pid: child.pid,
          skipWait,
          message: `强制重生已启动（后台手术进程 pid=${child.pid}，${skipWait ? '已跳过写作等待，立即硬切新会话' : '写作限时取全局 prepareTimeoutMin'}）`,
        });
      } catch (e) {
        if (stderrFd !== null) { try { closeSync(stderrFd); } catch { /* ignore */ } }
        return json(502, { error: `强制重生进程拉起失败：${e.message}`, code: 'rotate_spawn_failed' });
      }
    }

    // auto / cancel：--prepare 与 --cancel 是秒级动作，但门户是单线程服务且代理终端 WebSocket，
    // 严禁同步外部命令阻塞事件循环（cancel 冲刷 .inbox 每封信都可能等 hc send）——一律异步拉起并
    // 收集输出，30s 超时 SIGTERM（5s 宽限后 SIGKILL）返回 502，返回真实退出码与输出。
    const actionFlag = mode === 'auto' ? '--prepare' : '--cancel';
    const r = await runRotateChild([...childArgs, actionFlag], guard.resolved, childEnv, 30_000);
    if (r.spawnError) {
      return json(502, { error: `rotate.mjs ${actionFlag} 执行失败：${r.spawnError.message}`, code: 'rotate_spawn_failed' });
    }
    if (r.timedOut) {
      return json(502, {
        error: `rotate.mjs ${actionFlag} 超过 30s 未退出，已 SIGTERM/SIGKILL 终止`,
        code: 'rotate_spawn_failed',
        timeout: true,
      });
    }
    const output = `${r.stdout}${r.stderr}`.trim() || '（无输出）';
    if (r.exitCode !== 0) {
      return json(200, { ok: false, mode, role, hcTerm: member.hcTerm, exitCode: r.exitCode, output });
    }
    const result = { ok: true, mode, role, hcTerm: member.hcTerm, exitCode: 0, output };
    if (mode === 'auto') {
      // auto = --prepare + 大字喊话写作触发（D-014）；喊话经 sendAutoRotateShout 交给投递员暂存/清行
      // （D1：未发草稿落邮局 .stash，重生期暂缓贴回，解锁后自动无回车还回）。喊话失败不影响 prepare
      // 已成功的事实（ok 仍 true），watchdog 重试链路会兜底重发写作提示。draftStashed 告知门户是否暂存。
      const shout = await sendAutoRotateShout(member.hcTerm, role, { projectRoot: guard.resolved, engine: member.engine, gate: mailGate });
      result.shoutSent = shout.ok;
      if (!result.shoutSent) result.shoutError = shout.error;
      result.draftStashed = shout.draftStashed;
    }
    return json(200, result);
  }

  if (req.method === 'POST' && subPath === '/api/pair/start') {
    if (isStrictWebBrowserRequest(req)) {
      return json(403, { error: '该上游接口已在 CodingHub 浏览器模式下禁用', code: 'disabled_in_codinghub' });
    }
    if (auth.role === 'watch') {
      return json(403, { error: '只读观察设备无权签发新设备配对码' });
    }
    const pr = await ovis.startDevicePairing(req);
    if (!pr.ok) return json(pr.status || 502, { error: pr.error || '生成配对码失败' });
    return json(200, { ok: true, ...pr.data });
  }

  if (req.method === 'GET' && subPath === '/api/sessions') {
    const r = await hcLsAsync();
    return json(200, { terminals: r.terminals, errors: r.error ? [r.error] : [], ...buildSubcliCapabilitiesPayload() });
  }

  if (req.method === 'GET' && subPath === '/api/browse') {
    const q = parsedUrl.searchParams;
    const asked = expandHome(q.get('path') || '~');
    const guard = forBrowse(asked);
    if (!guard.ok) return json(403, { error: guard.reason });
    const base = guard.resolved;
    if (!existsSync(base)) return json(400, { error: `路径不存在: ${base}` });
    let entries;
    try {
      entries = readdirSync(base, { withFileTypes: true });
    } catch (e) {
      return json(400, { error: `不可读: ${e.message}` });
    }
    const dirs = entries.filter((e) => e.isDirectory() && !e.name.startsWith('.')).map((e) => e.name).sort();
    const rawParent = dirname(base);
    const homeRoot = resolve(homedir());
    let homeReal = homeRoot;
    try { homeReal = realpathSync(homeRoot); } catch { /* 家目录不存在时沿用词法路径 */ }
    let baseReal = base;
    try { baseReal = realpathSync(base); } catch { /* base 不可达时沿用词法路径 */ }
    const parent = (base === homeRoot || base === homeReal || baseReal === homeRoot || baseReal === homeReal || rawParent === base || !forBrowse(rawParent).ok) ? null : rawParent;
    return json(200, { path: base, parent, dirs: dirs.slice(0, 300) });
  }

  if (req.method === 'GET' && subPath === '/api/project') {
    const dir = expandHome(parsedUrl.searchParams.get('dir') || '~');
    const guard = forBrowse(dir);
    if (!guard.ok) return json(403, { error: guard.reason });
    if (!existsSync(guard.resolved)) return json(400, { error: `目录不存在: ${guard.resolved}` });
    const p = readProject(guard.resolved);
    return json(200, { ...p, rosterHash: computeRosterHash(guard.resolved), ...buildSubcliCapabilitiesPayload(), mode: p.mode || 'M', legacyModeS: p.mode === 'S' });
  }

  if (req.method === 'GET' && subPath === '/api/schedules') {
    const resolvedGuard = resolveScheduleProjectGuard(parsedUrl.searchParams.get('dir') || '');
    if (!resolvedGuard.ok) return json(resolvedGuard.status, { error: resolvedGuard.error });
    const recipients = projectScheduleRecipients(resolvedGuard.resolved);
    const { tasks } = listSchedules(resolvedGuard.resolved);
    return json(200, { ok: true, projectRoot: resolvedGuard.resolved, recipients, tasks });
  }

  if (req.method === 'POST' && subPath === '/api/schedules') {
    let body;
    try { body = await readBody(req); } catch (err) { if (err?.statusCode === 413 || err?.code === 'payload_too_large') return json(413, { error: err.message || '请求体超过大小限制', code: 'payload_too_large' }); return json(400, { error: '非法 JSON 请求体' }); }
    const resolvedGuard = resolveScheduleProjectGuard(body?.dir);
    if (!resolvedGuard.ok) return json(resolvedGuard.status, { error: resolvedGuard.error });
    try {
      const recipients = projectScheduleRecipients(resolvedGuard.resolved);
      const { task, tasks } = upsertSchedule(resolvedGuard.resolved, body?.task, { allowedRecipients: recipients });
      return json(200, { ok: true, task, tasks });
    } catch (e) {
      const mapped = scheduleHttpError(e);
      return json(mapped.status, { error: mapped.error, code: mapped.code });
    }
  }

  if (req.method === 'POST' && subPath === '/api/schedules/toggle') {
    let body;
    try { body = await readBody(req); } catch (err) { if (err?.statusCode === 413 || err?.code === 'payload_too_large') return json(413, { error: err.message || '请求体超过大小限制', code: 'payload_too_large' }); return json(400, { error: '非法 JSON 请求体' }); }
    const resolvedGuard = resolveScheduleProjectGuard(body?.dir);
    if (!resolvedGuard.ok) return json(resolvedGuard.status, { error: resolvedGuard.error });
    try {
      const { task, tasks } = toggleSchedule(resolvedGuard.resolved, body?.id, body?.enabled, { allowedRecipients: projectScheduleRecipients(resolvedGuard.resolved) });
      return json(200, { ok: true, task, tasks });
    } catch (e) {
      const mapped = scheduleHttpError(e);
      return json(mapped.status, { error: mapped.error, code: mapped.code });
    }
  }

  if (req.method === 'POST' && subPath === '/api/schedules/delete') {
    let body;
    try { body = await readBody(req); } catch (err) { if (err?.statusCode === 413 || err?.code === 'payload_too_large') return json(413, { error: err.message || '请求体超过大小限制', code: 'payload_too_large' }); return json(400, { error: '非法 JSON 请求体' }); }
    const resolvedGuard = resolveScheduleProjectGuard(body?.dir);
    if (!resolvedGuard.ok) return json(resolvedGuard.status, { error: resolvedGuard.error });
    try {
      const { deleted, id, tasks } = deleteSchedule(resolvedGuard.resolved, body?.id);
      return json(200, { ok: true, deleted, id, tasks });
    } catch (e) {
      const mapped = scheduleHttpError(e);
      return json(mapped.status, { error: mapped.error, code: mapped.code });
    }
  }

  if (req.method === 'POST' && subPath === '/api/schedules/run-now') {
    let body;
    try { body = await readBody(req); } catch (err) { if (err?.statusCode === 413 || err?.code === 'payload_too_large') return json(413, { error: err.message || '请求体超过大小限制', code: 'payload_too_large' }); return json(400, { error: '非法 JSON 请求体' }); }
    const resolvedGuard = resolveScheduleProjectGuard(body?.dir);
    if (!resolvedGuard.ok) return json(resolvedGuard.status, { error: resolvedGuard.error });
    try {
      const res = await runScheduleNow(resolvedGuard.resolved, body?.id, {
        deliverFn: async ({ projectRoot, task, signed }) => deliverScheduleMail(projectRoot, task, signed),
      });
      return json(200, { ok: res.ok, task: res.task, mailId: res.mailId, error: res.error });
    } catch (e) {
      const mapped = scheduleHttpError(e);
      return json(mapped.status, { error: mapped.error, code: mapped.code });
    }
  }

  // 阶段 117（D-056 · #4）：Subcli 任务与 Worktree 状态巡检及一键安全 GC
  if (req.method === 'GET' && subPath === '/api/subcli/worktrees') {
    const resolvedGuard = resolveScheduleProjectGuard(parsedUrl.searchParams.get('dir') || '');
    if (!resolvedGuard.ok) return json(resolvedGuard.status, { error: resolvedGuard.error });
    const snapshot = await inspectSubcliWorktrees(resolvedGuard.resolved);
    return json(200, snapshot);
  }

  if (req.method === 'POST' && subPath === '/api/subcli/gc') {
    if (auth?.role === 'watch') {
      return json(403, { ok: false, code: 'forbidden', error: '只读观察模式不允许执行 GC 清理' });
    }
    let body;
    try { body = await readBody(req); } catch (err) { if (err?.statusCode === 413 || err?.code === 'payload_too_large') return json(413, { error: err.message || '请求体超过大小限制', code: 'payload_too_large' }); return json(400, { error: '非法 JSON 请求体' }); }
    const resolvedGuard = resolveScheduleProjectGuard(body?.dir);
    if (!resolvedGuard.ok) return json(resolvedGuard.status, { error: resolvedGuard.error });
    let days;
    if (body?.days === undefined || body?.days === null || body?.days === '') {
      let projGcDays = 7;
      try {
        const proj = readProject(resolvedGuard.resolved);
        const cfgDays = Number(proj?.subcliConfig?.gcDays);
        if (Number.isInteger(cfgDays) && cfgDays >= 0) projGcDays = cfgDays;
      } catch { /* fallback 7 */ }
      days = projGcDays;
    } else {
      const rawDays = body.days;
      const parsedDays = typeof rawDays === 'number'
        ? rawDays
        : (typeof rawDays === 'string' && /^\d+$/.test(rawDays.trim()) ? Number(rawDays.trim()) : NaN);
      if (!Number.isInteger(parsedDays) || parsedDays < 0) {
        return json(400, { ok: false, error: 'days 必须为非负整数' });
      }
      days = parsedDays;
    }
    try {
      // 硬锁不传 --force：面板一键安全 GC 绝不删除未合并写任务
      const opRes = await runGlobalScriptOp({
        op: 'subcli',
        args: ['gc', '--days', String(days)],
        projectRoot: resolvedGuard.resolved,
        env: process.env,
        timeoutMs: 60_000,
      });
      const snapshot = await inspectSubcliWorktrees(resolvedGuard.resolved);
      return json(200, {
        ok: opRes.exitCode === 0,
        exitCode: opRes.exitCode,
        stdout: opRes.stdout,
        stderr: opRes.stderr,
        days,
        snapshot,
      });
    } catch (e) {
      return json(500, { ok: false, error: e?.message ?? String(e ?? '安全 GC 执行失败') });
    }
  }

  if (req.method === 'POST' && (subPath === '/api/preview' || subPath === '/api/scaffold')) {
    let body;
    try { body = await readBody(req); } catch (err) { if (err?.statusCode === 413 || err?.code === 'payload_too_large') return json(413, { error: err.message || '请求体超过大小限制', code: 'payload_too_large' }); return json(400, { error: '非法 JSON 请求体' }); }
    if (!body.dir) return json(400, { error: '缺少 dir' });
    if (body.members !== undefined && !Array.isArray(body.members)) {
      return json(400, { error: 'members 必须为数组' });
    }
    const targetDir = expandHome(body.dir);
    const guard = forTarget(targetDir);
    if (!guard.ok) return json(403, { error: guard.reason });
    const mode = body.mode ? String(body.mode).toUpperCase() : 'M';
    if (!['S', 'M'].includes(mode)) return json(400, { error: `非法 mode: ${mode}` });
    const opts = { targetDir: guard.resolved, mode, fullAccess: body.fullAccess !== false };
    if (Array.isArray(body.members)) opts.members = body.members;
    for (const k of ['agent', 'leader', 'supervisor', 'supervisor2', 'supervisor3', 'verifier']) {
      if (body[k]) opts[k] = body[k];
      if (body[`${k}Engine`]) opts[`${k}Engine`] = body[`${k}Engine`];
    }
    let plan;
    try {
      plan = await buildPlan(opts);
    } catch (e) {
      return json(400, { error: e.message });
    }
    if (plan.unsafe) {
      return json(409, { error: plan.reason, alreadyInitialized: true, project: readProject(guard.resolved) });
    }
    if (subPath === '/api/preview') return json(200, plan);
    const made = applyPlan(plan, opts.targetDir);
    const v = validateTree(opts.targetDir, plan.mode);
    let watchdogRegistered = null;
    if (v.ok) {
      const regRes = registerWatchdogProject(opts.targetDir, { mode: plan.mode });
      triggerProjectWatchdogTick(regRes.entry.dir);
      watchdogRegistered = regRes.entry;
    }
    return json(v.ok ? 200 : 500, { made: made.length, validate: v, watchdogRegistered });
  }

  if (req.method === 'POST' && subPath === '/api/save') {
    let body;
    try { body = await readBody(req); } catch (err) { if (err?.statusCode === 413 || err?.code === 'payload_too_large') return json(413, { error: err.message || '请求体超过大小限制', code: 'payload_too_large' }); return json(400, { error: '非法 JSON 请求体' }); }
    if (!body.dir) return json(400, { error: '缺少 dir' });
    const dir = expandHome(body.dir);
    const guard = forBrowse(dir);
    if (!guard.ok) return json(403, { error: guard.reason });
    return await withProjectSaveLock(guard.resolved, async () => {
    const proj = readProject(guard.resolved);
    if (!proj.initialized) return json(409, { error: '目标未初始化（无 ledger/roster.md）——先铺设' });
    // 阶段 131 S1b：携带 ifMatch 时写入前比对 rosterHash，不一致直接 409 绝不落盘；未携带则基线行为不变。
    if (body.ifMatch !== undefined && body.ifMatch !== null) {
      const currentHash = computeRosterHash(guard.resolved);
      if (body.ifMatch !== currentHash) {
        return json(409, { error: '团队配置已变更，请重新加载后再保存', code: 'roster_changed', currentHash });
      }
    }
    const mode = body.mode ? String(body.mode).toUpperCase() : 'M';
    if (!['S', 'M'].includes(mode)) return json(400, { error: `非法 mode: ${mode}` });
    const upgradedFromLegacyS = proj.mode === 'S' && mode === 'M';
    const fullAccess = body.fullAccess !== undefined ? Boolean(body.fullAccess) : (proj.fullAccess ?? true);
    const bad = validateMembers(mode, body.members);
    if (bad) return json(400, { error: bad });
    const newlineHookField = findNewlineInWorktreeHooks(body);
    if (newlineHookField) return json(400, { error: `${newlineHookField} 包含非法换行符`, code: 'invalid_worktree_hook' });
    const seedErr = validateWorktreeSeedPayload(body);
    if (seedErr) return json(400, { error: seedErr, code: 'invalid_worktree_seed' });
    let resolvedMembers;
    try {
      resolvedMembers = await resolveMembersFromList(
        mode,
        body.members.map((m) => ({
          key: m.name || m.role,
          name: m.name || m.role,
          position: m.position || m.role,
          id: m.hcTerm.trim(),
          status: m.status,
        })),
        proj.members ?? []
      );
    } catch (e) {
      return json(400, { error: e.message });
    }
    const rosterPath = join(guard.resolved, 'ledger', 'roster.md');
    const escape = forSaveFile(rosterPath);
    if (!escape.ok) return json(403, { error: escape.reason });
    const memberByName = new Map(resolvedMembers.map((m) => [m.name || m.role, m]));
    const subcliConfig = (body.subcliConfig && typeof body.subcliConfig === 'object' && !Array.isArray(body.subcliConfig))
      ? { ...(proj.subcliConfig ?? {}), ...body.subcliConfig }
      : proj.subcliConfig;
    const hasSubclisField = Object.prototype.hasOwnProperty.call(body, 'subclis') && body.subclis !== undefined;
    let nextSubclis;
    /** I-194 保存侧（088 S18 / D6 + C159）：本次被停用的 subcli 行说明；无则空数组。 */
    const subcliWarnings = [];
    if (hasSubclisField) {
      const normalized = normalizeSubclisForSave(body.subclis, resolvedMembers);
      if (!Array.isArray(normalized)) {
        return json(400, { error: 'subcli 列表必须为数组', errors: ['subcli 列表必须为数组'] });
      }
      const capabilities = normalized.length > 0 ? await collectRotateCapabilities() : null;
      const v = validateSubcliRows(resolvedMembers, normalized, { capabilities });
      let acceptRows = normalized;
      if (!v.ok) {
        // 逐行裁定：能靠「停用」消除的问题（父级引擎不支持 / CLI 不能做 subcli / 模型或档位非法等）
        // ⇒ 写 status='⏸' 并告警；不能靠停用消除的（名字非法或重复、行不是对象、表格分隔符）⇒ 整表 400。
        const disabled = disableInvalidSubcliRows(normalized, v.rows);
        if (disabled.blocked.length > 0) {
          return json(400, { error: disabled.blocked[0], errors: disabled.blocked });
        }
        acceptRows = disabled.rows;
        for (const w of disabled.warnings) subcliWarnings.push(w);
      }
      nextSubclis = acceptRows.map((s) => ({
        name: String(s.name).trim(),
        parentName: String(s.parentName).trim(),
        parentTerm: String(s.parentTerm).trim() || '—',
        cli: String(s.cli).trim(),
        model: String(s.model).trim(),
        effort: String(s.effort).trim(),
        status: String(s.status).trim() || '🟢',
        note: String(s.note).trim(),
      }));
    } else {
      nextSubclis = (proj.subclis ?? []).map((s) => {
        const parent = memberByName.get(s.parentName);
        return parent ? { ...s, parentTerm: parent.hcTerm || s.parentTerm } : s;
      });
    }
    const nextRosterContent = rosterMd(mode, resolvedMembers, proj.roleDefs ?? [], {
      fullAccess,
      subcliConfig,
      subclis: nextSubclis,
      // 阶段 098（T449）：保留既有 `## 席位环境` 未改席位与死壳记录，离职成员由 render 自动清行。
      seatEnvs: proj.seatEnvs,
    });
    // 写入前再次校验 ifMatch（临界区内与当前磁盘 rosterHash 比对）：并发首写者已落盘时后到者在此 409，绝不覆盖。
    if (body.ifMatch !== undefined && body.ifMatch !== null) {
      const currentHash = computeRosterHash(guard.resolved);
      if (body.ifMatch !== currentHash) {
        return json(409, { error: '团队配置已变更，请重新加载后再保存', code: 'roster_changed', currentHash });
      }
    }
    let backedUpTo = null;
    if (existsSync(rosterPath)) backedUpTo = backupRosterFile(guard.resolved, rosterPath);
    writeFileAtomic(rosterPath, nextRosterContent);
    // 阶段 098（T449）：roster 落盘后尽力刷新本次绑定/更新的活终端席位环境；测试态 / 无 hc 安全降级。
    if (!isTestMode() && !process.env.HC_BIN) {
      try { void syncProjectSeatEnvAsync(guard.resolved).catch(() => { /* 探测/回写失败不阻断保存 */ }); } catch { /* 探测/回写失败不阻断保存 */ }
    }
    // 088 S18（D6 / C159）：roster 落盘后补齐各成员运行目录（交接区 / 状态文件首行），幂等不覆盖。
    const runtimeDirsCreated = mode === 'M'
      ? ensureMemberRuntimeDirs(guard.resolved, resolvedMembers)
      : [];

    let watchdogStopped = null;
    let watchdogRegistered = null;
    let modeSynced = null;
    const realTarget = existsSync(guard.resolved) ? realpathSync(guard.resolved) : guard.resolved;
    if (mode === 'S') {
      if (proj.mode === 'M') {
        // M→S 切换：清理 M 模式旧账本状态，并将总台登记更新为 S 模式继续轻巡检
        const mLedger = join(realTarget, 'work', 'status', 'watchdog.md');
        if (existsSync(mLedger)) {
          try {
            let txt = readFileSync(mLedger, 'utf8');
            if (/^state:\s*\w+/m.test(txt)) txt = txt.replace(/^state:\s*\w+/m, 'state: stopped');
            writeFileAtomic(mLedger, txt);
          } catch { /* ignore */ }
        }
        watchdogStopped = '已切回 S 模式（M 协作看门狗已停用，总台保持 S 模式轻量看门狗巡检）';
      }
      const regRes = registerWatchdogProject(realTarget, { mode: 'S' });
      watchdogRegistered = regRes.entry;
      triggerProjectWatchdogTick(realTarget);
    } else if (mode === 'M') {
      // 存量旧 S 项目升级：旧 work/runtime/watchdog.md 标 stopped，避免旧看门狗继续巡检统一账本。
      if (upgradedFromLegacyS) {
        const legacyWd = join(realTarget, 'work', 'runtime', 'watchdog.md');
        if (existsSync(legacyWd)) {
          try {
            let txt = readFileSync(legacyWd, 'utf8');
            txt = /^state:\s*\w+/m.test(txt)
              ? txt.replace(/^state:\s*\w+/m, 'state: stopped')
              : `state: stopped\n${txt}`;
            writeFileAtomic(legacyWd, txt);
          } catch { /* ignore */ }
        }
        watchdogStopped = '已从旧版 S 升级为统一架构（旧 work/runtime/watchdog.md 已标记 stopped）';
      }
      const hasUnifiedMarker = existsSync(join(realTarget, '.agents', 'skills', 'codinghub-leader', 'SKILL.md')) || existsSync(join(realTarget, 'scripts', 'send.mjs'));
      if (proj.mode !== 'M' || !hasUnifiedMarker) {
        const sp = buildSyncPlan(realTarget);
        if (!sp.missing) {
          modeSynced = applySyncPlan(sp, realTarget);
        }
      }
      const regRes = registerWatchdogProject(realTarget, { mode: 'M' });
      watchdogRegistered = regRes.entry;
      triggerProjectWatchdogTick(realTarget);
    }
    const after = readProject(guard.resolved);
    try { triggerProjectWatchdogTick(guard.resolved); } catch { /* 保存成功在前，看门狗提速触发失败不回滚响应 */ }
    return json(200, {
      saved: true,
      rosterHash: computeRosterHash(guard.resolved),
      backedUpTo,
      watchdogStopped,
      watchdogRegistered,
      modeSynced,
      subcliWarnings,
      runtimeDirsCreated,
      project: after,
      ...(upgradedFromLegacyS ? { upgradedFromLegacyS: true } : {}),
    });
    });
  }

  if (req.method === 'POST' && subPath === '/api/sync') {
    let body;
    try { body = await readBody(req); } catch (err) { if (err?.statusCode === 413 || err?.code === 'payload_too_large') return json(413, { error: err.message || '请求体超过大小限制', code: 'payload_too_large' }); return json(400, { error: '非法 JSON 请求体' }); }
    if (!body.dir) return json(400, { error: '缺少 dir' });
    const guard = forBrowse(expandHome(body.dir));
    if (!guard.ok) return json(403, { error: guard.reason });
    const sp = buildSyncPlan(guard.resolved, { pruneScripts: Boolean(body.pruneScripts) });
    if (sp.missing) return json(409, { error: sp.reason });
    const updated = applySyncPlan(sp, guard.resolved);
    return json(200, { synced: true, mode: sp.mode, updated, ...(sp.pruned ? { pruned: sp.pruned } : {}) });
  }

  return json(404, { error: 'not found' });
}

// ---------- 084 S2（D2 / I-158）：主线程卡顿自检（只记录，不告警席位） ----------
// 轻量登记「当前正在处理的 HTTP 请求」（纯内存 Map，零 I/O）；无请求时摘要为 none。
const inFlightRequests = new Map();
function currentRequestSummary() {
  let last = null;
  for (const v of inFlightRequests.values()) last = v;
  return last ? `${last.method} ${last.path}` : 'none';
}

/**
 * 事件循环卡顿自检器（可注入小阈值单测）：递归 setTimeout + unref 做定时漂移测量，精确捕获
 * 单次阻塞 > thresholdMs，且不使用 setInterval（server.mjs 内 setInterval 位置受 047 静态断言保护）。
 * 单次卡顿 ⇒ 累计计数 +1；同一 rateLimitMs 窗口最多写一行日志（绝不向席位发信 / 写账本）。
 */
export function createEventLoopStallMonitor({
  sampleMs = 250,
  thresholdMs = 2_000,
  rateLimitMs = 60_000,
  onStall = null,
  getContext = () => ({ req: 'none', courierTick: false }),
  log = (line) => console.warn(line),
  now = Date.now,
} = {}) {
  const sample = Math.max(1, Number(sampleMs) || 250);
  const threshold = Math.max(0, Number(thresholdMs) || 2_000);
  const rateLimit = Math.max(0, Number(rateLimitMs) || 60_000);
  let stalls = 0;
  let lastLoggedAt = -Infinity;
  let timer = null;
  let running = false;
  let expectedAt = 0;

  function takeSample() {
    timer = null;
    if (!running) return;
    const at = now();
    const delayMs = Math.max(0, at - expectedAt);
    expectedAt = at + sample;
    if (delayMs > threshold) {
      stalls += 1;
      const ctx = getContext() || {};
      const req = ctx.req || 'none';
      const courierTick = ctx.courierTick === true;
      const logged = at - lastLoggedAt >= rateLimit;
      if (logged) {
        lastLoggedAt = at;
        log(`[event-loop] 卡顿 ${new Date(at).toISOString()} delay=${Math.round(delayMs)}ms req=${req} courierTick=${courierTick}`);
      }
      try { onStall?.({ delayMs, req, courierTick, at, logged }); } catch { /* 自检绝不影响服务 */ }
    }
    timer = setTimeout(takeSample, sample);
    timer.unref?.();
  }

  function start() {
    if (running) return;
    running = true;
    expectedAt = now() + sample;
    timer = setTimeout(takeSample, sample);
    timer.unref?.();
  }

  function stop() {
    running = false;
    if (timer) clearTimeout(timer);
    timer = null;
  }

  return { start, stop, getStallCount: () => stalls, isRunning: () => running };
}

/**
 * 阶段 142（I-337 / T606）：卡顿自动抓栈器（进程内 V8 采样剖析器，不开任何端口，零敏感信息落盘）。
 * - 默认开启（CODINGHUB_STALL_PROFILE=0 关闭；测试态未显式设 1 时默认关闭）；
 * - 50ms 采样间隔（底层 V8 SIGPROF/OS 采样，即使主线程卡死在同步循环或正则中仍能采到精确调用栈）；
 * - 每 60s 无卡顿则滚动重置缓冲防内存堆积；捕获到 delayMs >= stallThresholdMs 时立即落盘 Top 15 热点栈
 *   （仅含函数名、文件路径、1-based 行号、命中次数、估算耗时 ms 与内存摘要，绝不记请求正文/查询串/令牌）；
 * - 全程仅用递归 setTimeout + unref，不新增周期定时器（满足 047 静态断言）。
 */
export function resolveStallProfileEnabled(env = process.env) {
  const raw = String(env?.CODINGHUB_STALL_PROFILE ?? '').trim();
  if (raw === '0') return false;
  if (raw === '1') return true;
  if (isTestMode(env)) return false;
  return true;
}

export function defaultStallProfileLogPath(env = process.env) {
  const custom = String(env?.CODINGHUB_STALL_PROFILE_LOG ?? '').trim();
  if (custom) return custom;
  return join(dirname(fileURLToPath(import.meta.url)), '..', 'logs', 'stall-stacks.log');
}

function summarizeCpuProfile(profile, samplingIntervalUs, topN) {
  const nodeMap = new Map();
  for (const node of Array.isArray(profile?.nodes) ? profile.nodes : []) {
    if (node && typeof node.id === 'number') nodeMap.set(node.id, node);
  }
  const agg = new Map();
  const samples = Array.isArray(profile?.samples) ? profile.samples : [];
  const deltas = Array.isArray(profile?.timeDeltas) ? profile.timeDeltas : [];
  let totalUs = 0;

  const addSample = (node, us) => {
    const cf = node?.callFrame;
    if (!cf) return;
    const fn = String(cf.functionName || '(anonymous)');
    if (fn === '(idle)') return;
    const rawUrl = String(cf.url || '');
    const file = rawUrl ? rawUrl.split('?')[0].split('#')[0] : '(native)';
    const line = Number.isInteger(cf.lineNumber) && cf.lineNumber >= 0 ? cf.lineNumber + 1 : 0;
    const key = `${fn}\0${file}\0${line}`;
    let rec = agg.get(key);
    if (!rec) {
      rec = { fn, file, line, hits: 0, estUs: 0 };
      agg.set(key, rec);
    }
    rec.hits += 1;
    rec.estUs += us;
    totalUs += us;
  };

  if (samples.length > 0) {
    for (let i = 0; i < samples.length; i++) {
      const node = nodeMap.get(samples[i]);
      const deltaUs = Number.isFinite(deltas[i]) && deltas[i] > 0 ? deltas[i] : samplingIntervalUs;
      addSample(node, deltaUs);
    }
  } else {
    for (const node of nodeMap.values()) {
      const hits = Number(node?.hitCount) || 0;
      if (hits > 0) addSample(node, hits * samplingIntervalUs);
    }
  }

  const topFrames = Array.from(agg.values())
    .sort((a, b) => (b.estUs - a.estUs) || (b.hits - a.hits))
    .slice(0, Math.max(1, Number(topN) || 15))
    .map((f) => ({
      fn: f.fn,
      file: f.file,
      line: f.line,
      hits: f.hits,
      ms: Math.round(f.estUs / 1000),
    }));

  return { totalSampledMs: Math.round(totalUs / 1000), topFrames };
}

export function createStallStackProfiler({
  enabled = resolveStallProfileEnabled(process.env),
  samplingIntervalUs = 50_000,
  windowMs = 60_000,
  stallThresholdMs = 3_000,
  rateLimitMs = 60_000,
  topN = 15,
  logPath = defaultStallProfileLogPath(process.env),
  now = Date.now,
} = {}) {
  const intervalUs = Math.max(1_000, Math.floor(Number(samplingIntervalUs) || 50_000));
  const rollMs = Math.max(1_000, Math.floor(Number(windowMs) || 60_000));
  const thresholdMs = Math.max(0, Number(stallThresholdMs) || 3_000);
  const limitMs = Math.max(0, Number(rateLimitMs) || 60_000);
  let session = null;
  let running = false;
  let rollTimer = null;
  let lastCaptureAt = -Infinity;
  let captures = 0;

  function scheduleRoll() {
    if (rollTimer) clearTimeout(rollTimer);
    rollTimer = null;
    if (!running) return;
    rollTimer = setTimeout(() => {
      rollTimer = null;
      if (!running || !session) return;
      try {
        session.post('Profiler.stop', () => {
          if (running && session) {
            try { session.post('Profiler.start'); } catch { /* ignore */ }
          }
        });
      } catch { /* ignore */ }
      scheduleRoll();
    }, rollMs);
    rollTimer.unref?.();
  }

  function start() {
    if (!enabled || running) return false;
    try {
      const s = new inspector.Session();
      s.connect();
      s.post('Profiler.enable');
      s.post('Profiler.setSamplingInterval', { interval: intervalUs });
      s.post('Profiler.start');
      session = s;
      running = true;
      scheduleRoll();
      return true;
    } catch {
      session = null;
      running = false;
      return false;
    }
  }

  function stop() {
    running = false;
    if (rollTimer) {
      clearTimeout(rollTimer);
      rollTimer = null;
    }
    const s = session;
    session = null;
    if (s) {
      try { s.post('Profiler.stop'); } catch { /* ignore */ }
      try { s.post('Profiler.disable'); } catch { /* ignore */ }
      try { s.disconnect(); } catch { /* ignore */ }
    }
  }

  function handleStall(ev = {}) {
    if (!running || !session) return null;
    const delayMs = Number(ev.delayMs) || 0;
    if (delayMs < thresholdMs) return null;
    const at = Number.isFinite(ev.at) ? ev.at : now();
    if (at - lastCaptureAt < limitMs) return null;
    lastCaptureAt = at;

    let capturedRecord = null;
    try {
      session.post('Profiler.stop', (err, params) => {
        if (!err && params?.profile) {
          const summary = summarizeCpuProfile(params.profile, intervalUs, topN);
          const mem = process.memoryUsage();
          capturedRecord = {
            ts: new Date(at).toISOString(),
            delayMs: Math.round(delayMs),
            courierTick: ev.courierTick === true,
            rssMB: Math.round(mem.rss / 1048576),
            heapUsedMB: Math.round(mem.heapUsed / 1048576),
            totalSampledMs: summary.totalSampledMs,
            topFrames: summary.topFrames,
          };
          try {
            mkdirSync(dirname(logPath), { recursive: true });
            appendFileSync(logPath, `${JSON.stringify(capturedRecord)}\n`, { encoding: 'utf8', mode: 0o600 });
            captures += 1;
          } catch { /* 写盘失败绝不影响主服务 */ }
        }
        if (running && session) {
          try { session.post('Profiler.start'); } catch { /* ignore */ }
        }
      });
      scheduleRoll();
    } catch { /* 采样异常绝不影响主服务 */ }
    return capturedRecord;
  }

  return {
    start,
    stop,
    handleStall,
    isRunning: () => running,
    getCaptureCount: () => captures,
    getLogPath: () => logPath,
  };
}

/** 079 S6：进程内常驻邮局投递员句柄（listen 成功后 startMailCourier() 赋值；shutdown 时 stop）。 */
let mailCourierLoop = null;
/** 阶段 103 S3：核心 UDS RPC 服务端与 herdr 长连接句柄（listen 成功后挂载；shutdown 时优雅停止）。 */
let coreRpcServer = null;
let coreHerdrClient = null;
/** 阶段 108 S3（T482）：邮局快照桥 / 事件秒推桥句柄（herdr 客户端就绪后创建；shutdown 时解绑）。 */
let courierSnapshotBridge = null;
let courierEventBridge = null;
/** 阶段 131 S1b（I-270）：看门狗事件提速桥句柄（herdr 客户端就绪后创建；shutdown 时解绑）。 */
let watchdogEventBridge = null;

function toMetricCount(value) {
  const number = Number(value);
  return Number.isFinite(number) && number >= 0 ? number : 0;
}

function toMetricNullable(value) {
  return value === undefined || value === null ? null : value;
}

/**
 * 阶段 108 S3（T482）：core.health.bridgeMetrics 读取器。
 * 8 字段形状恒定：事件秒推 4 项 + 邮局快照桥 2 项 + sessions 快照 2 项；
 * 桥未创建（如隔离测试无 HC_SOCKET）时全 0/null，绝不抛错。
 */
function getBridgeMetrics() {
  let eventMetrics = {};
  let courierMetrics = {};
  let sessionsMetrics = {};
  try { eventMetrics = courierEventBridge?.getMetrics?.() ?? {}; } catch { eventMetrics = {}; }
  try { courierMetrics = courierSnapshotBridge?.getMetrics?.() ?? {}; } catch { courierMetrics = {}; }
  try { sessionsMetrics = getSessionsHcMetrics() ?? {}; } catch { sessionsMetrics = {}; }
  return {
    eventTriggeredTicks: toMetricCount(eventMetrics.eventTriggeredTicks),
    debouncedEvents: toMetricCount(eventMetrics.debouncedEvents),
    lastEventAt: toMetricNullable(eventMetrics.lastEventAt),
    lastEventKind: toMetricNullable(eventMetrics.lastEventKind),
    courierSnapshotHits: toMetricCount(courierMetrics.snapshotHits),
    courierFallbackCalls: toMetricCount(courierMetrics.fallbackCalls),
    sessionsSnapshotHits: toMetricCount(sessionsMetrics.snapshotHits),
    sessionsFallbackCalls: toMetricCount(sessionsMetrics.fallbackCalls),
  };
}

/** 阶段 108 S3（T482）：停止事件秒推桥、丢弃快照桥并解除 sessions 快照提供者（幂等）。 */
function teardownHerdrBridges() {
  try { courierEventBridge?.stop?.(); } catch { /* ignore */ }
  try { watchdogEventBridge?.stop?.(); } catch { /* ignore */ }
  watchdogEventBridge = null;
  courierEventBridge = null;
  courierSnapshotBridge = null;
  try { registerHerdrSnapshotProvider(null); } catch { /* ignore */ }
}

/** 测试态 herdr socket：未显式 HC_SOCKET 时只允许隔离 XDG_RUNTIME_DIR 下的假 socket。 */
function resolveCoreHerdrSocketForServer(env = process.env) {
  const explicit = String(env?.HC_SOCKET ?? '').trim();
  if (explicit) return explicit;
  if (isTestMode(env)) {
    const runtimeDir = String(env?.XDG_RUNTIME_DIR ?? '').trim();
    if (!runtimeDir || runtimeDir === '/run/user' || runtimeDir.startsWith('/run/user/')) return null;
    return join(runtimeDir, 'herdr-core', 'default.sock');
  }
  return resolveHerdrSocketPath(env);
}

/** 限时等待（超时后继续后台连接，不阻塞 HTTP 监听回调）。 */
function waitWithTimeout(promise, timeoutMs) {
  return new Promise((resolve) => {
    let settled = false;
    const timer = setTimeout(() => {
      if (settled) return;
      settled = true;
      resolve();
    }, Math.max(0, Number(timeoutMs) || 0));
    timer.unref?.();
    const finish = () => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      resolve();
    };
    Promise.resolve(promise).then(finish, finish);
  });
}

/**
 * 阶段 103 S3：在端口绑定成功后挂载 L3 核心 UDS RPC（与邮局投递员同级）。
 * CODINGHUB_CORE_RPC=0 关闭；测试态未显式给 CODINGHUB_CORE_SOCK 时温和跳过（C329）。
 * 任何失败只记日志，绝不冒泡影响主 HTTP 服务。
 */
async function startCoreRpcService() {
  if (String(process.env.CODINGHUB_CORE_RPC ?? '').trim() === '0') return;
  if (isTestMode(process.env) && !String(process.env.CODINGHUB_CORE_SOCK ?? '').trim()) return;

  let coreSockPath;
  try {
    coreSockPath = resolveCoreSocketPath(process.env);
  } catch (error) {
    console.error(`[core-rpc] 核心 socket 路径解析失败，跳过挂载：${error?.message ?? error}`);
    return;
  }

  const herdrSockPath = resolveCoreHerdrSocketForServer(process.env);
  if (herdrSockPath) {
    try {
      const client = createHerdrClient({ socketPath: herdrSockPath });
      coreHerdrClient = client;
      const started = client.start().catch((error) => {
        console.error(`[core-rpc] herdr 客户端启动失败（后台重试）：${error?.message ?? error}`);
      });
      await waitWithTimeout(started, 2000);
    } catch (error) {
      console.error(`[core-rpc] herdr 客户端构造失败：${error?.message ?? error}`);
      coreHerdrClient = null;
    }
  }

  // 阶段 108 S3（T482）：sessions 零 hc 子进程直读 + 邮局快照桥 + herdr 事件秒推桥；
  // herdr 未连接（如隔离测试未设 HC_SOCKET）时不注册 provider、不建桥，但指标读取器始终透传。
  if (coreHerdrClient) {
    try {
      registerHerdrSnapshotProvider(coreHerdrClient);
    } catch (error) {
      console.error(`[core-rpc] sessions 快照提供者注册失败：${error?.message ?? error}`);
    }
    try {
      courierSnapshotBridge = createSnapshotHcAsync({
        herdrClient: coreHerdrClient,
        fallbackHcAsync: hcAsyncDefault,
      });
    } catch (error) {
      console.error(`[core-rpc] 邮局快照桥创建失败：${error?.message ?? error}`);
      courierSnapshotBridge = null;
    }
    try {
      courierEventBridge = createEventDrivenCourierBridge({
        herdrClient: coreHerdrClient,
        // 惰性读取 mailCourierLoop：无论投递员与 RPC 谁先启动，触发都指向当前循环。
        scheduleTick: () => mailCourierLoop?.scheduleTick?.('herdr_event'),
      });
    } catch (error) {
      console.error(`[core-rpc] 邮局事件秒推桥创建失败：${error?.message ?? error}`);
      courierEventBridge = null;
    }
    try {
      watchdogEventBridge = createEventDrivenWatchdogBridge({
        herdrClient: coreHerdrClient,
        triggerTick: triggerProjectWatchdogTick,
        findSeatByTerminal: findActiveSeatByTerminalAsync,
        getTerminalsSnapshot: () => getLiveTerminalsSnapshot(),
      });
    } catch (error) {
      console.error(`[core-rpc] 看门狗事件提速桥创建失败：${error?.message ?? error}`);
      watchdogEventBridge = null;
    }
  }

  try {
    coreRpcServer = createCoreRpcServer({
      socketPath: coreSockPath,
      herdrClient: coreHerdrClient,
      kickMail,
      env: process.env,
      getBridgeMetrics,
    });
    await coreRpcServer.start();
    console.log(`[core-rpc] 核心 RPC 已挂载：${coreRpcServer.getSocketPath()}`);
  } catch (error) {
    console.error(`[core-rpc] 启动失败（不影响主 HTTP 服务）：${error?.message ?? error}`);
    try { await coreRpcServer?.stop(); } catch { /* ignore */ }
    coreRpcServer = null;
    teardownHerdrBridges();
    const client = coreHerdrClient;
    coreHerdrClient = null;
    try { await client?.stop(); } catch { /* ignore */ }
  }
}

function courierTickRunning() {
  try { return Boolean(mailCourierLoop?.isTickRunning?.()); } catch { return false; }
}

const stallStackProfiler = createStallStackProfiler();
const eventLoopStallMonitor = createEventLoopStallMonitor({
  getContext: () => ({ req: currentRequestSummary(), courierTick: courierTickRunning() }),
  onStall: (ev) => stallStackProfiler.handleStall(ev),
});

const server = http.createServer(async (req, res) => {
  const json = (code, obj) => {
    res.writeHead(code, { 'Content-Type': 'application/json; charset=utf-8', 'Cache-Control': 'no-store' });
    res.end(JSON.stringify(obj));
    return true; // 供 `if (guard) return guard` 真值判定：写完拒绝响应必须中止后续副作用
  };
  try {
    const url = new URL(req.url || '/', 'http://x');
    const pathname = url.pathname;
    inFlightRequests.set(req, { method: req.method || 'GET', path: pathname });
    res.on('close', () => { inFlightRequests.delete(req); });

    // 阶段 138（T585 / I-268 + C620）：Ovis 更新接口屏蔽——置于一切来源判定（浏览器/手机 App）之前，
    // 7320、7318、浏览器、手机 App 经本端口的非 GET/HEAD 更新写请求一律 403；GET/HEAD 照旧透传。
    if (isOvisUpdatePathBlocked(req.method, pathname)) {
      return json(403, { error: 'Ovis 更新功能已在 CodingHub 中禁用', code: 'disabled_in_codinghub' });
    }

    if (req.method === 'GET' && pathname === '/_portal/health') {
      const auth = await verifyPortalAuth(req);
      return json(200, {
        ok: true,
        brand: 'CodingHub',
        v: PKG_VERSION,
        port: PORT,
        ovis: ovis.ovisOrigin,
        panel: agentPanel.panelOrigin,
        auth: { required: auth.required, authenticated: auth.authenticated, via: auth.via ?? null },
        webOnly: WEB_ONLY,
        webDistActive: Boolean(WEB_DIST_ROOT),
        eventLoopStalls: eventLoopStallMonitor.getStallCount(),
        ...(auth.authenticated ? { homeDir: homedir(), allowedRoots: allowedRoots() } : {}),
      });
    }

    // 全局中英双语引擎（阶段 069 · S1）：portal 壳页共用同一份 web/i18n.js（与 agent-icons.js 同型静态路由）
    if (req.method === 'GET' && pathname === '/_portal/i18n.js') {
      if (!existsSync(I18N_JS)) return json(404, { error: 'i18n.js 缺失' });
      res.writeHead(200, { 'Content-Type': 'application/javascript; charset=utf-8', 'Cache-Control': 'no-cache' });
      return res.end(readFileSync(I18N_JS));
    }

    if (pathname.startsWith('/_portal/api/auth/')) {
      const subPath = pathname.slice('/_portal/api/auth'.length) || '/';
      return await handlePortalAuthApi(subPath, req, res, json);
    }

    if (pathname === '/_portal/api/pane/keys') {
      return await handlePortalPaneKeys(req, res, json);
    }

    if (pathname === '/_portal/api/rotate/active') {
      return await handlePortalRotateActive(req, res, json);
    }

    // 079 S6（AT8）：邮局接口——POST 同源 JSON + watch 403（与 pane/keys 同鉴权链）；卡片全文只非 watch
    if (pathname === '/_portal/api/mail/state') {
      return await handlePortalMailState(req, res, json);
    }
    if (pathname === '/_portal/api/mail/manual-send') {
      return await handlePortalMailManualSend(req, res, json);
    }
    if (pathname === '/_portal/api/mail/copied') {
      return await handlePortalMailCopied(req, res, json);
    }
    if (pathname === '/_portal/api/mail/recall') {
      return await handlePortalMailRecall(req, res, json);
    }

    // 阶段 131 S1b：工作区登记簿与席位复活 / 取消新生接口（必须在 Ovis 透传前接管）
    if (
      pathname === '/_portal/api/workspaces'
      || pathname.startsWith('/_portal/api/workspaces/')
      || pathname === '/_portal/api/seat/revive'
      || pathname === '/_portal/api/rotate/cancel'
    ) {
      return await handlePortalWorkspacesApi(req, res, json, pathname);
    }

    // 阶段 133 · S2a：历史会话只读预览接口（必须在 Ovis 透传前接管）
    if (pathname === '/_portal/api/sessions/preview') {
      return await handlePortalSessionPreviewApi(req, res, json, url);
    }

    // 阶段 134 · S6b（T564 / I-277）：会话存储占用量只读接口（必须在 Ovis 透传前接管）
    if (pathname === '/_portal/api/sessions/storage') {
      return await handlePortalSessionStorageApi(req, res, json, url);
    }

    // 阶段 135 · S3a：全局启动默认配置接口（必须在 Ovis 透传前接管）
    if (pathname === '/_portal/api/launch-defaults') {
      return await handlePortalLaunchDefaultsApi(req, res, json);
    }

    if (req.method === 'POST' && pathname === '/_portal/api/pair/start' && isStrictWebBrowserRequest(req)) {
      return json(403, { error: '该上游接口已在 CodingHub 浏览器模式下禁用', code: 'disabled_in_codinghub' });
    }

    // 080 S1：本机脚本同步投递接口（必须在 Ovis 透传前接管；loopback + 本机 Host 才放行）
    if (pathname === '/_internal/mail/system-now') {
      return await handleInternalMailSystemNow(req, res, json);
    }

    // 契约 3 双路径别名：/api/rotate/capabilities 与 /_init/api/rotate/capabilities 同一处理函数与同一鉴权链
    if (req.method === 'GET' && pathname === '/api/rotate/capabilities') {
      return await handleInitializer('/api/rotate/capabilities', req, res, json);
    }

    // 094 S8a · I-214 双路径别名：/api/subcli/omp-models 与 /_init/api/subcli/omp-models 同一处理函数与同一鉴权链
    if (req.method === 'GET' && pathname === '/api/subcli/omp-models') {
      return await handleInitializer('/api/subcli/omp-models', req, res, json);
    }

    // 阶段 117（D-056 · #4）双路径别名：/api/subcli/worktrees 与 /api/subcli/gc
    if (req.method === 'GET' && pathname === '/api/subcli/worktrees') {
      return await handleInitializer('/api/subcli/worktrees' + url.search, req, res, json);
    }
    if (req.method === 'POST' && pathname === '/api/subcli/gc') {
      return await handleInitializer('/api/subcli/gc', req, res, json);
    }

    // 顶层访问 `/`（非 iframe 且非 Ovis 原生手机 App）或 `/portal` → 单端口三板块壳页
    const isIframe = url.searchParams.get('embed') === '1' || req.headers['sec-fetch-dest'] === 'iframe';
    const isNativeApp = isNativeOvisAppRequest(req);
    if (WEB_DIST_ROOT && !isNativeApp) {
      if (tryServeWebDistStatic(WEB_DIST_ROOT, req, res, pathname)) return;
      if (req.method === 'GET' && (pathname === '/portal' || pathname === '/_init' || pathname === '/_init/' || pathname === '/_init/index.html')) {
        res.writeHead(302, { Location: '/' });
        return res.end();
      }
    }
    if (req.method === 'GET' && (pathname === '/portal' || (pathname === '/' && !isIframe && !isNativeApp))) {
      res.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8', 'Cache-Control': 'no-cache' });
      return res.end(readFileSync(PORTAL_HTML));
    }

    if (pathname === '/sw.js') {
      res.writeHead(404, { 'Content-Type': 'text/plain; charset=utf-8' });
      return res.end('sw disabled behind portal');
    }

    if (pathname === '/_init') {
      res.writeHead(302, { Location: '/_init/' });
      return res.end();
    }
    if (pathname.startsWith('/_init/')) {
      const subUrl = (pathname.slice('/_init'.length) || '/') + url.search;
      return await handleInitializer(subUrl, req, res, json);
    }

    if (pathname === '/_panel') {
      res.writeHead(302, { Location: '/_panel/' });
      return res.end();
    }
    if (pathname.startsWith('/_panel/')) {
      const auth = await verifyPortalAuth(req);
      if (!auth.authenticated) {
        if (pathname.startsWith('/_panel/api/')) {
          return json(401, { error: '未鉴权：请先完成门户设备白名单认证', code: 'unauthorized' });
        }
        res.writeHead(401, { 'Content-Type': 'text/html; charset=utf-8' });
        return res.end('<!doctype html><meta charset="utf-8"><body style="background:#16181d;color:#dce1ea;font:14px monospace;padding:28px">🔒 请先在门户顶层完成设备白名单登录认证。</body>');
      }
      if (auth.role === 'watch') {
        return json(403, { error: '只读角色无权访问管理面板', code: 'forbidden_watch' });
      }
      // 阶段 131 S1b（接口 10）：关闭 / 删除在职席位终端必须拒止，绝不转发给 agentPanel.proxyHttp。
      const panelKillMatch = /^\/_panel\/api\/v1\/instances\/([^/]+)\/kill$/.exec(pathname);
      const panelInstanceDeleteMatch = /^\/_panel\/api\/v1\/instances\/([^/]+)$/.exec(pathname);
      const panelSeatBlockMatch = (req.method === 'POST' ? panelKillMatch : null)
        || (req.method === 'DELETE' ? panelInstanceDeleteMatch : null);
      if (panelSeatBlockMatch) {
        let target = panelSeatBlockMatch[1];
        try { target = decodeURIComponent(panelSeatBlockMatch[1]); } catch { /* 畸形编码按原样比对 */ }
        try {
          const terminalsSnapshot = await getLiveTerminalsSnapshot();
          const hit = await findActiveSeatByTerminalAsync(target, { terminalsSnapshot });
          if (hit) {
            return json(409, {
              error: '该终端为项目在职席位，请先在团队配置中撤席',
              code: 'seat_active',
              projectDir: hit.projectDir,
              workspaceId: hit.workspaceId,
              member: hit.member,
            });
          }
        } catch { /* 快照 / 查找异常不阻断未命中时的面板转发 */ }
      }
      // 阶段 098（T449）：面板实例操作（resume / restart / switch-profile）成功后短延迟合并刷新席位环境。
      // 必须在 proxyHttp 之前挂 finish 监听；任何非 2xx（含 4xx/5xx/网络失败）零触发，且绝不等待刷新完成。
      if (isPanelSeatEnvTriggerPath(req.method, pathname)) {
        res.once('finish', () => {
          if (res.statusCode >= 200 && res.statusCode < 300) scheduleSeatEnvSyncAfterPanelAction();
        });
      }
      return agentPanel.proxyHttp(req, res, pathname + url.search, auth);
    }

    if (
      isStrictWebBrowserRequest(req)
      && pathname.startsWith('/api/')
      && pathname !== '/api/health'
    ) {
      const auth = await verifyPortalAuth(req);
      if (!auth.authenticated) {
        return json(401, { error: '未鉴权：请先完成门户设备白名单认证', code: 'unauthorized' });
      }
    }

    // D-013 方案 A+：已鉴权请求命中 agy 只读聊天接口时由纯 JSONL 反代接管（Fail-safe：未鉴权/非 agy/空白/异常一律回退原版 Ovis）
    if (
      req.method === 'GET' &&
      (pathname === '/api/pane/conversation' ||
        pathname === '/api/pane/conversation/tool-output' ||
        pathname === '/api/pane/conversation/search' ||
        pathname === '/api/pane/summary' ||
        pathname === '/api/pane/conversation/summaries')
    ) {
      const handled = await tryHandleAgyConversation(req, res, url);
      if (handled) return;
    }

    // 浏览器直出模式（WEB_DIST_ROOT && !isNativeApp）：/api/health 统一以 CodingHub 门户鉴权为准，
    // 防止未登录浏览器绕过 CodingHubGate，并保证已登录浏览器 via='device' 可见注销入口。
    if ((WEB_DIST_ROOT || isWebAuthScope()) && !isNativeApp && req.method === 'GET' && pathname === '/api/health') {
      const auth = await verifyPortalAuth(req);
      if (!auth.authenticated) {
        return json(200, {
          ok: true,
          bridge_protocol: 1,
          auth: {
            required: true,
            authenticated: false,
            via: 'none',
            role: 'drive',
            reason: 'pairing_required',
          },
        });
      }
      const upstream = await ovis.fetchUpstreamJson(req, pathname + (url.search || ''), 3000);
      const base = upstream && upstream.json && typeof upstream.json === 'object'
        ? { ...upstream.json }
        : { ok: true, bridge_protocol: 1 };
      const prevAuth = base.auth && typeof base.auth === 'object' ? base.auth : {};
      base.auth = {
        ...prevAuth,
        required: true,
        authenticated: true,
        via: 'device',
        bearer: false,
        role: auth.role === 'watch' ? 'watch' : 'drive',
      };
      const status = upstream?.status && upstream.status >= 200 && upstream.status < 600 ? upstream.status : 200;
      return json(status, base);
    }

    // 浏览器拒绝名单：CodingHub 浏览器模式下禁用上游写/管理接口（原生手机 App 请求完全不拦截、原样透传）。
    // 严格浏览器（scope=web）扩大为整个 /api/devices 前缀；未设 scope 时保持原 /api/devices/pair 前缀逐字不变。
    if (
      !isNativeOvisAppRequest(req)
      && req.method !== 'GET'
      && req.method !== 'HEAD'
    ) {
      const browserBlockPrefixes = isStrictWebBrowserRequest(req)
        ? ['/api/relay', '/api/account', '/api/portal', '/api/devices', '/api/machines']
        : ['/api/relay', '/api/account', '/api/portal', '/api/devices/pair', '/api/machines'];
      if (browserBlockPrefixes.some(
        (prefix) => pathname === prefix || pathname.startsWith(`${prefix}/`),
      )) {
        return json(403, { error: '该上游接口已在 CodingHub 浏览器模式下禁用', code: 'disabled_in_codinghub' });
      }
    }

    // 其余路径一律透传 Ovis（剥除内部标记 ?embed=1，交由 Ovis 原生鉴权处理）
    url.searchParams.delete('embed');
    const qs = url.searchParams.toString();
    return ovis.proxyHttp(req, res, pathname + (qs ? `?${qs}` : ''));
  } catch (e) {
    if (!res.headersSent) json(500, { error: e.message });
  }
});

server.on('upgrade', async (req, clientSocket, head) => {
  const rawUrl = String(req.url || '/');
  if (rawUrl.startsWith('/_panel/')) {
    const auth = await verifyPortalAuth(req);
    if (!auth.authenticated) {
      clientSocket.write('HTTP/1.1 401 Unauthorized\r\nConnection: close\r\n\r\n');
      clientSocket.destroy();
      return;
    }
    if (auth.role === 'watch') {
      clientSocket.write('HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n');
      clientSocket.destroy();
      return;
    }
    return agentPanel.proxyUpgrade(req, clientSocket, head, auth);
  }
  if (isStrictWebBrowserRequest(req)) {
    const auth = await verifyPortalAuth(req);
    if (!auth.authenticated) {
      clientSocket.write('HTTP/1.1 401 Unauthorized\r\nConnection: close\r\n\r\n');
      clientSocket.destroy();
      return;
    }
  }
  return ovis.attachUpgrade(req, clientSocket, head);
});

// ---------- 总台看门狗调度器（开机自启即扫 + 文件监听即时重扫 + 每 5 分钟按表拉起） ----------
let knownRegisteredDirs = new Set(readWatchdogRegistry().map((p) => p.dir));
function setupWatchdogScheduler() {
  const regFile = getWatchdogRegistryFile();
  mkdirSync(dirname(regFile), { recursive: true });
  // 0) 日志容量守卫（I-063）：启动 + 每 5 分钟各巡检一轮；容错不抛绝不影响看门狗，测试态（NO_LISTEN=1）零触碰真实日志
  const runLogGuardSafe = () => {
    if ((process.env.CODINGHUB_NO_LISTEN ?? process.env.MULTI_CLI_NO_LISTEN) === '1') return;
    try { runLogGuard({ serverLogPath: SERVER_LOG_PATH }); } catch { /* ignore */ }
  };
  runLogGuardSafe();
  // 1) 服务启动时立即对表内在册项目跑一轮巡检（调度热路径只要项目壳信息，enrich:false 免每成员 hc get）
  scanWatchdogRegistry({ runTicks: true, enrich: false }).catch(() => { /* ignore */ });
  // 2) 监听记录表文件变化：新项目写入立即首检，完结项目删表立即重扫销账
  try {
    watch(dirname(regFile), (_eventType, filename) => {
      if (filename && !filename.startsWith(basename(regFile))) return;
      scanWatchdogRegistry({ runTicks: false, enrich: false })
        .then((current) => {
          const nextSet = new Set(current.map((p) => p.dir));
          for (const dir of nextSet) {
            if (!knownRegisteredDirs.has(dir)) {
              triggerProjectWatchdogTick(dir);
            }
          }
          for (const dir of knownRegisteredDirs) {
            if (!nextSet.has(dir)) {
              cancelProjectWatchdogTick(dir);
            }
          }
          knownRegisteredDirs = nextSet;
        })
        .catch(() => { /* ignore */ });
    }).unref?.();
  } catch { /* ignore */ }
  // 3) 每 5 分钟按表定时拉起各项目看门狗
  const timer = setInterval(() => {
    runLogGuardSafe();
    scanWatchdogRegistry({ runTicks: true, enrich: false })
      .then((current) => {
        knownRegisteredDirs = new Set(current.map((p) => p.dir));
      })
      .catch(() => { /* ignore */ });
  }, WATCHDOG_INTERVAL_MS);
  timer.unref?.();
}

// ---------- 计划任务调度：投递辅助 / 收件人 / 项目守卫 / 自动 Ticker ----------

let scheduleTickerTimer = null;
let scheduleTickerRunning = false;

/** 将一条到期计划任务作为系统信入邮局并唤醒投递员，返回信件 id。 */
export function deliverScheduleMail(projectRoot, task, signed) {
  const recipients = projectScheduleRecipients(projectRoot);
  if (!recipients.includes(task.to)) {
    const err = new Error(`收件人已不在席位表（roster.md）中：${task.to}`);
    err.code = 'RECIPIENT_NOT_IN_ROSTER';
    err.disableSchedule = true;
    throw err;
  }
  const res = enqueueMail(projectRoot, {
    from: 'scheduler',
    to: task.to,
    type: 'schedule_trigger',
    system: true,
    signed,
  });
  kickMail(projectRoot, task.to);
  return { mailId: res.id };
}

/** 项目非 human 成员名字（去重保序），供计划任务收件人校验与前端下拉消费。 */
export function projectScheduleRecipients(projectRoot) {
  let members = [];
  try {
    members = parseRoster(projectRoot)?.members ?? [];
  } catch {
    members = [];
  }
  if (!Array.isArray(members) || members.length === 0) {
    try {
      members = readProject(projectRoot)?.members ?? [];
    } catch {
      members = [];
    }
  }
  const out = [];
  const seen = new Set();
  for (const member of Array.isArray(members) ? members : []) {
    if (!member) continue;
    if (member.role === 'human' || member.name === 'human' || member.position === 'human') continue;
    const name = String(member.name ?? member.role ?? '').trim();
    if (!name || name === 'human' || seen.has(name)) continue;
    seen.add(name);
    out.push(name);
  }
  return out;
}

/** 计划任务接口的项目守卫：缺失/不存在 400、越界 403、未初始化 409。 */
function resolveScheduleProjectGuard(dirRaw) {
  const rawDir = typeof dirRaw === 'string' ? dirRaw.trim() : (dirRaw === undefined || dirRaw === null ? '' : String(dirRaw).trim());
  if (!rawDir) return { ok: false, status: 400, error: '缺少 dir' };
  const guard = forBrowse(expandHome(rawDir));
  if (!guard.ok) return { ok: false, status: 403, error: guard.reason };
  if (!existsSync(guard.resolved)) return { ok: false, status: 400, error: `目录不存在: ${guard.resolved}` };
  let proj;
  try {
    proj = readProject(guard.resolved);
  } catch {
    return { ok: false, status: 400, error: '目标项目 roster.md 解析失败' };
  }
  if (!proj.initialized) return { ok: false, status: 409, error: '目标未初始化（无 ledger/roster.md）' };
  return { ok: true, resolved: guard.resolved };
}

function scheduleHttpError(err) {
  if (err?.code === 'INVALID_PARAMS') return { status: 400, error: err.message, code: err.code };
  if (err?.code === 'NOT_FOUND') return { status: 404, error: err.message, code: err.code };
  return { status: 500, error: err?.message ?? String(err ?? '计划任务操作失败'), code: err?.code ?? 'INTERNAL_ERROR' };
}

async function runScheduleTickerTick() {
  if (scheduleTickerRunning) return;
  scheduleTickerRunning = true;
  try {
    let rows = [];
    try {
      rows = readWatchdogRegistry();
    } catch {
      rows = [];
    }
    for (const entry of Array.isArray(rows) ? rows : []) {
      const dir = entry?.dir;
      if (!dir) continue;
      try {
        if (!existsSync(schedulesFilePath(dir))) continue;
        await tickProjectSchedules(dir, {
          deliverFn: async ({ projectRoot, task, signed }) => deliverScheduleMail(projectRoot, task, signed),
        });
      } catch (e) {
        console.error(`[schedule-ticker] 项目 tick 失败（${dir}）：${e?.message ?? e}`);
      }
    }
  } finally {
    scheduleTickerRunning = false;
  }
}

/**
 * 计划任务自动 Ticker：仅在 `server.listen` 回调内挂载，周期由
 * `CODINGHUB_SCHEDULE_TICK_MS` 控制；`0` 关闭，测试态缺省跳过，定时器 `.unref?.()`。
 */
export function setupScheduleTicker(options = {}) {
  const env = options?.env
    ?? (options && typeof options === 'object'
      && ('CODINGHUB_SCHEDULE_TICK_MS' in options || 'CODINGHUB_TEST' in options || 'CODINGHUB_NO_LISTEN' in options || 'MULTI_CLI_NO_LISTEN' in options)
      ? options
      : process.env);
  if (noListenRequested(env)) return null;
  const raw = env?.CODINGHUB_SCHEDULE_TICK_MS;
  if (String(raw ?? '').trim() === '0') return null;
  if (isTestMode(env) && (raw === undefined || String(raw).trim() === '')) return null;
  const intervalMs = raw !== undefined && String(raw).trim() !== ''
    ? Math.max(1000, Number(raw) || 15_000)
    : 15_000;
  if (scheduleTickerTimer && scheduleTickerTimer._destroyed !== true) return scheduleTickerTimer;
  scheduleTickerTimer = null;
  scheduleTickerTimer = setInterval(() => {
    void runScheduleTickerTick().catch((e) => {
      console.error(`[schedule-ticker] tick 失败：${e?.message ?? e}`);
    });
  }, intervalMs);
  scheduleTickerTimer.unref?.();
  return scheduleTickerTimer;
}

/** shutdown 清理计划任务 Ticker（幂等）。 */
export function stopScheduleTicker() {
  if (scheduleTickerTimer) {
    clearInterval(scheduleTickerTimer);
    scheduleTickerTimer = null;
  }
  scheduleTickerRunning = false;
}

// 仅当以 `node src/server.mjs` 直接运行时才启动监听；被 `import()` 作为模块加载时零副作用
// （验收/测试常只 import 导出面，绝不能因 7320 被现网实例占用而 EADDRINUSE 崩溃）。
const IS_SERVER_MAIN = (() => {
  try {
    return Boolean(process.argv[1]) && realpathSync(process.argv[1]) === fileURLToPath(import.meta.url);
  } catch { return false; }
})();

if ((process.env.CODINGHUB_NO_LISTEN ?? process.env.MULTI_CLI_NO_LISTEN) !== '1' && IS_SERVER_MAIN) {
  if (!WEB_ONLY && process.env.CODINGHUB_LEGACY_PORTAL !== '1' && !WEB_DIST_ROOT) {
    const expectedDir = String(process.env.CODINGHUB_WEB_DIST_DIR || '').trim() || join(resolve(HERE, '..', '..'), 'web', 'dist');
    console.error(`✗ CodingHub 启动中止：缺少三合一前端 web/dist/index.html（查找路径：${expectedDir}），拒绝回落旧门户。`);
    process.exit(1);
  }
  ensureAuthState();

  const shutdown = () => {
    try { stallStackProfiler.stop(); } catch { /* ignore */ }
    try { eventLoopStallMonitor.stop(); } catch { /* ignore */ }
    stopScheduleTicker();
    stopSeatEnvSchedulers();
    agentPanel.stopManaged();
    try { mailCourierLoop?.stop(); } catch { /* ignore */ }
    try { watchdogEventBridge?.stop?.(); } catch { /* ignore */ }
    teardownHerdrBridges();
    try { coreRpcServer?.stop()?.catch?.(() => {}); } catch { /* ignore */ }
    try { coreHerdrClient?.stop()?.catch?.(() => {}); } catch { /* ignore */ }
    try { server.close(); } catch { /* ignore */ }
    process.exit(0);
  };
  process.on('SIGTERM', shutdown);
  process.on('SIGINT', shutdown);
  process.on('exit', () => agentPanel.stopManaged());

  server.listen(PORT, HOST, () => {
    reconcileWorkspacesWithProjectsAsync().catch((e) => {
      console.error(`[workspaces] 启动对账失败（不影响主 HTTP 服务）：${e?.message ?? e}`);
    });
    if (WEB_ONLY) {
      stallStackProfiler.start();
      eventLoopStallMonitor.start();
      console.log(
        `[web-only] CodingHub v${PKG_VERSION}: http://${HOST}:${PORT}（/_init/ + /_panel/ [${agentPanel.panelOrigin}] + Ovis ${ovis.ovisOrigin} [auth=codinghub+ovis-independent]，总台看门狗表: ${getWatchdogRegistryFile()}，白名单根: ${allowedRoots().join(':')}）`
      );
      return;
    }
    // I-082（C039）：startManaged 会先 unlinkSync 既有 agent-panel .sock（panel-proxy.mjs），必须等端口
    // 绑定成功后再执行——置于回调首部，任何重复实例撞 EADDRINUSE 时物理不可能触碰现网 socket；
    // 看门狗调度器同理（重复实例零触碰真实账本）。
    agentPanel.startManaged();
    setupWatchdogScheduler();
    // 阶段 098（T449）：独立 10 分钟席位环境巡查——与看门狗调度器同级，端口绑定成功后才挂载
    // （NO_LISTEN=1 / EADDRINUSE 重复实例物理不可能启动）；shutdown 时统一清理。
    setupSeatEnvAuditScheduler();
    // 阶段 138（T585 / I-297）：独立 10 分钟席位运行时轮询——WEB_ONLY 进程已在此前 early-return，
    // 且调度器自身对 WEB_ONLY 同样 fail-closed；shutdown 经 stopSeatEnvSchedulers 统一清理。
    setupSeatRuntimeScheduler();
    setupScheduleTicker();
    // 079 S6（AT8）：进程内常驻投递员（启动 recover + 无主 mail: 锁清理；每 3s/.kick 触发 tick；
    // CODINGHUB_MAIL_COURIER=0 关闭）——必须在端口绑定成功后启动，重复实例零触碰真实邮局。
    mailCourierLoop = startMailCourier();
    // 阶段 103 S3：核心 UDS RPC 挂载（CODINGHUB_CORE_RPC=0 关闭；测试态未显式给 socket 时
    // 在 startCoreRpcService 内温和跳过，绝不触碰宿主机真实 socket，也不崩既有服务端测试）。
    startCoreRpcService().catch((error) => {
      console.error(`[core-rpc] 挂载异常（不影响主 HTTP 服务）：${error?.message ?? error}`);
    });
    // 084 S2（D2）+ 142（I-337）：主线程卡顿自检与进程内 V8 采样抓栈（NO_LISTEN=1 时不启动）
    stallStackProfiler.start();
    eventLoopStallMonitor.start();
    console.log(
      `CodingHub v${PKG_VERSION}: http://${HOST}:${PORT}（/_init/ + /_panel/ [${agentPanel.panelOrigin}] + Ovis ${ovis.ovisOrigin} [auth=codinghub+ovis-independent]，总台看门狗表: ${getWatchdogRegistryFile()}，白名单根: ${allowedRoots().join(':')}）`
    );
  });
}
