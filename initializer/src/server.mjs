// initializer + 统一门户单进程 HTTP/WS 服务
// 默认端口：INITIALIZER_PORT || PORTAL_PORT || 7320（绑 0.0.0.0 供本机与局域网）
//   - `/`（顶层） / `/portal` → 顶部导航壳页（Ovis 工作台 ↔ Initializer 配置 + 配对码生成 + 看门狗告警横幅）
//   - `/_init/*`              → 进程内直跑 Initializer 页面与 API（复用 Ovis 原生 Token / 设备 Cookie 鉴权 + 同源 CSRF 守卫）
//   - 其余路径与 `/ws`        → 透传至 Ovis（127.0.0.1:7317，由 Ovis 原生鉴权与持久设备信任把关）

import http from 'node:http';
import { spawn, spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import {
  readdirSync,
  readFileSync,
  writeFileSync,
  existsSync,
  copyFileSync,
  mkdirSync,
  realpathSync,
  renameSync,
  statSync,
  unlinkSync,
  watch,
} from 'node:fs';
import { join, dirname, basename } from 'node:path';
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
} from './scaffold.mjs';
import { hcLsAsync, hcRunAsync } from './sessions.mjs';
import { engineFromHcAgent, matchCustomShellEngine, extractIdFromArgv, measureSessionStorage } from '../../scripts/engines.mjs';
import { isRoleRotating } from '../../scripts/rotate.mjs';
import {
  DEFAULT_ROTATE_SETTINGS,
  getRotateSettingsPath,
  readRotateSettings,
  resetRotateSettings,
  writeRotateSettings,
} from '../../scripts/rotate-config.mjs';
import { PTY_SEND_TIMEOUT_MS, STASHED_DRAFT_FILENAME, captureAndClearTerminalDraftAsync } from '../../scripts/pty-lock.mjs';
import { forBrowse, forTarget, forSaveFile, allowedRoots } from './allowlist.mjs';
import { readProject } from './project.mjs';
import { rosterMd } from './render.mjs';
import { createOvisProxy, checkSameOrigin, parseCookies } from './portal.mjs';
import { createAgyProxy } from './agy-proxy.mjs';
import { createAgentPanelProxy } from './panel-proxy.mjs';
import {
  DEVICE_COOKIE_NAME,
  PW_STEP_COOKIE_NAME,
  addWhitelistedDevice,
  buildDeviceCookies,
  buildPasswordStepCookie,
  changePassword,
  clearPasswordStepCookie,
  closePairingToken,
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
  syncWhitelistsBidirectional,
  verifyCredentials,
  verifyPasswordStepToken,
} from './auth.mjs';
import { runLogGuard } from './log-guard.mjs';

const PORT = Number(process.env.INITIALIZER_PORT || process.env.PORTAL_PORT || 7320);
const HERE = dirname(fileURLToPath(import.meta.url));
const SERVER_LOG_PATH = join(HERE, '..', 'logs', 'server.log');
const PKG_VERSION = JSON.parse(readFileSync(join(HERE, '..', 'package.json'), 'utf8')).version || '3.9.0';
const INDEX_HTML = join(HERE, '..', 'web', 'index.html');
const AGENT_ICONS_JS = join(HERE, '..', 'web', 'agent-icons.js');
const I18N_JS = join(HERE, '..', 'web', 'i18n.js');
const PORTAL_HTML = join(HERE, '..', 'web', 'portal.html');
const WATCHDOG_STOP = join(HERE, '..', '..', 'scripts', 'watchdog-stop.mjs');
const TOOLBOX_WATCHDOG = join(HERE, '..', '..', 'scripts', 'watchdog.mjs');
const TOOLBOX_ROTATE = join(HERE, '..', '..', 'scripts', 'rotate.mjs');
const WATCHDOG_INTERVAL_MS = Number(process.env.CODINGHUB_WATCHDOG_INTERVAL_MS || process.env.MULTI_CLI_WATCHDOG_INTERVAL_MS || 5 * 60 * 1000);
const expandHome = (p) => (p === '~' || p.startsWith('~/') ? join(homedir(), p.slice(1)) : p);

async function readBody(req) {
  let data = '';
  for await (const chunk of req) data += chunk;
  return data ? JSON.parse(data) : {};
}

/** 校验 save 的成员表：S=恰一个 agent；M=leader+supervisor（verifier 可选）；禁止同终端多角色。 */
function validateMembers(mode, members) {
  if (!Array.isArray(members) || members.length === 0) return 'members 不能为空';
  const allowed = mode === 'S' ? ['agent'] : ['leader', 'supervisor', 'verifier'];
  const roles = members.map((m) => m.role);
  for (const r of roles) if (!allowed.includes(r)) return `${mode} 模式不支持角色 ${r}`;
  if (new Set(roles).size !== roles.length) return '角色名不能重复';
  const want = mode === 'S' ? ['agent'] : ['leader', 'supervisor'];
  for (const w of want) if (!roles.includes(w)) return `${mode} 模式必须包含角色 ${w}`;
  const seenTerms = new Map();
  for (const m of members) {
    if (!m.hcTerm || m.hcTerm === '—') return `角色 ${m.role} 缺 hc 终端名`;
    if (seenTerms.has(m.hcTerm)) return `角色 ${seenTerms.get(m.hcTerm)} 与 ${m.role} 不能绑定同一 hc 终端 "${m.hcTerm}"`;
    seenTerms.set(m.hcTerm, m.role);
  }
  return null;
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

/**
 * 立即对单个已入表的 S/M 项目拉起一次 watchdog.mjs --tick（非阻塞后台子进程，0 秒延迟）。
 * S 模式直调工具箱本体 watchdog.mjs（不向 S 项目复制 scripts/）。
 */
const activeWatchdogProcs = new Map();
export function triggerProjectWatchdogTick(projectDir) {
  if (!projectDir || !existsSync(projectDir)) return false;
  if (activeWatchdogProcs.has(projectDir)) return false;
  const rosterPath = join(projectDir, 'ledger', 'roster.md');
  if (!existsSync(rosterPath)) return false;
  let mode = null;
  try {
    const rText = readFileSync(rosterPath, 'utf8');
    mode = /^mode:\s*([SM])\s*$/m.exec(rText)?.[1] ?? null;
    if (!mode) return false;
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
    activeWatchdogProcs.set(projectDir, child.pid);
    const killer = setTimeout(() => {
      try { child.kill('SIGTERM'); } catch { /* ignore */ }
    }, 60_000);
    killer.unref?.();
    child.on('close', () => {
      clearTimeout(killer);
      activeWatchdogProcs.delete(projectDir);
    });
    child.on('error', () => {
      clearTimeout(killer);
      activeWatchdogProcs.delete(projectDir);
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
 * auto 模式 --prepare 成功后向目标终端发送的固定大字喊话（D-014 第 3 条：文案由代码固定生成，
 * 首行大字喊话 + .pending-handoff.md 写作说明 + 写完 --exec 指令；经 server.mjs 既有 hc 封装直发，
 * 不走类型化 send.mjs）。
 */
function buildRotateShout(role) {
  return [
    '# 🔄 正在进行会话新生，请稍候约 1 分钟',
    '',
    `[会话新生] 你已进入全自动重生流程。请立即把交接写进 work/handoffs/${role}/.pending-handoff.md` +
      `（核心段：目标与精确断点／口头偏好／已改文件与验证现状／死胡同与被否方案／未决问题与硬护栏），` +
      `写完执行 rotate.mjs ${role} --exec。`,
  ].join('\n');
}

/**
 * auto 模式大字喊话发送（阶段 058 · I-097；059 增抓屏暂存）：先经 `hc read` 抓取活 TUI 提示符后的真实
 * 未发文字原子暂存到 work/handoffs/<role>/.stashed-draft.txt（0o600，解锁后自动无回车还回），再发
 * ctrl+u 清掉桌面端直接敲进 xterm 的未发草稿（仅 ctrl+u 清当前输入行，严禁 ctrl+c），最后以
 * PTY_SEND_TIMEOUT_MS（75s ≥ herdr-core draft_wait=60s）异步发喊话——旧 30s 超时 < draft_wait 会撞
 * 超时失败、席位卡死 preparing 锁屏态。keys/read 失败/异常一律静默容错（cleared=false、不暂存）绝不
 * 阻断后续 send；projectRoot 为空则不暂存（stashPath=null，仅清行）；全程异步（严禁 spawnSync 阻塞
 * 事件循环）。{ runHc, timeoutMs, projectRoot, engine } 供单测注入（collectActivePtyLocks 同款先例）。
 */
export async function sendAutoRotateShout(term, role, { runHc = hcRunAsync, timeoutMs = PTY_SEND_TIMEOUT_MS, projectRoot = null, engine = '' } = {}) {
  const stashPath = projectRoot ? join(projectRoot, 'work', 'handoffs', role, STASHED_DRAFT_FILENAME) : null;
  const cap = await captureAndClearTerminalDraftAsync(term, { runHc, stashPath, engine });
  const sent = await runHc(['send', term, buildRotateShout(role)], Number(timeoutMs) || PTY_SEND_TIMEOUT_MS);
  const ok = !sent?.error && sent?.status === 0;
  return { ok, error: ok ? null : (sent?.error || `hc send 退出码 ${sent?.status ?? '?'}`), cleared: cap.cleared, draftStashed: Boolean(cap.stashed) };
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
const ROTATE_TARGET_ENGINES = ['claude', 'codex', 'agy', 'pi', 'kimi'];

/**
 * 可选 target* 入参校验：空/未提供 → { ok, value: null }（不透传）；非法 → { ok: false, reason }（调用方 400）。
 * engine 另须 ∈ 固定五引擎集合（claude/codex/agy/pi/kimi）；model/effort 仅字符白名单。
 */
function sanitizeRotateTargetArg(raw, { isEngine = false } = {}) {
  const s = String(raw ?? '').trim();
  if (!s) return { ok: true, value: null };
  if (!ROTATE_TARGET_VALUE_RE.test(s)) {
    return { ok: false, reason: '仅允许字符 [A-Za-z0-9._:/@-] 且长度 ≤ 128' };
  }
  if (isEngine && !ROTATE_TARGET_ENGINES.includes(s)) {
    return { ok: false, reason: `仅支持 ${ROTATE_TARGET_ENGINES.join(' / ')}` };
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

/**
 * 扫描总台在管项目的会话新生活跃项（阶段 042 · I-031：:7320 门户顶栏常驻新生标数据源）。
 * - 先查 work/handoffs/<role>/.rotate.lock：无锁项目零 hc 调用；命中锁的角色才单次 hc get 取标签；
 * - lifecycle 经 isRoleRotating（hc 标签 + 锁死锁检测）判定，仅保留 rotating / rotating_blocked 两态活跃项；
 * - 探测失败一律跳过该项，绝不抛错打断整表扫描。opts: { now, runHc } 供单测注入。
 */
async function collectActiveRotates({ now = null, runHc = hcRunAsync } = {}) {
  const active = [];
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
      active.push({
        project: basename(dir),
        dir,
        role,
        hcTerm,
        address: typeof lock.hcTerm === 'string' && lock.hcTerm ? lock.hcTerm : hcTerm,
        engine: (typeof lock.engine === 'string' && lock.engine) ? lock.engine : (member?.engine || null),
        lifecycle,
        phase: typeof lock.phase === 'string' ? lock.phase : null,
        mode: typeof lock.mode === 'string' ? lock.mode : null,
        startedAt: lock.startedAt ?? null,
      });
    }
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
async function handlePortalRotateActive(req, res, json) {
  if (req.method !== 'GET') return json(405, { error: '仅支持 GET' });
  const auth = await verifyPortalAuth(req);
  if (!auth.authenticated) {
    return json(401, { error: '未鉴权：请先完成门户设备白名单认证', code: 'unauthorized' });
  }
  return json(200, { ok: true, active: await collectActiveRotates(), locks: await collectActivePtyLocks() });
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
 * 严禁 spawnSync 阻塞事件循环（cancel 冲刷 .inbox 每封信都可能等 hc send，很容易撞满时限）。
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

/** hc get 单终端细节（labels + 前台 pid/argv），供 lifecycle 判定与体积探测；失败返回 null。 */
async function fetchHcTermDetail(term, runHc = hcRunAsync) {
  try {
    const r = await runHc(['get', term], 5000);
    if (r.error || !r.out) return null;
    const j = JSON.parse(r.out);
    return {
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
  const termMap = new Map((liveTerminals || []).map((t) => [t.hcTerm, t]));
  const result = [];
  for (const item of entries) {
    const dir = item?.dir;
    if (!dir) continue;
    if (!existsSync(dir)) {
      result.push({ ...item, mode: item.mode || '?', health: 'missing', warning: '项目目录不存在', members: [] });
      continue;
    }
    const rosterPath = join(dir, 'ledger', 'roster.md');
    if (!existsSync(rosterPath)) {
      result.push({ ...item, mode: item.mode || '?', health: 'missing', warning: '缺少 ledger/roster.md', members: [] });
      continue;
    }
    let proj;
    try {
      proj = readProject(dir);
    } catch {
      result.push({ ...item, mode: item.mode || '?', health: 'error', warning: 'roster.md 解析失败', members: [] });
      continue;
    }
    const mode = proj.mode || item.mode || 'S';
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
      ...item,
      mode,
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
 * 判定 contract.md 的「## 验收结论」段是否已有非空定稿内容（I-091）：
 * 段内为空或仅剩模板占位行（如「（待阶段 NNN 交付后由 leader 填写）」）不算定稿。
 */
function hasFinalAcceptanceSection(contractPath) {
  let text = '';
  try { text = readFileSync(contractPath, 'utf8'); } catch { return false; }
  const m = /^##\s*验收结论.*$/m.exec(text);
  if (!m) return false;
  // I-095：先剥离 HTML 注释块，再逐行排除空行与纯待填占位行（（待）/(待)/待、（待填）/（待填写）/（待补）/（待补充）/
  //（待定）/（待验收）/（待结论）、（待…填写|补充|验收）、TODO/TBD/N/A、—/---/... 等，允许可选前导 -/*/ >
  // 与中英文括号），防止占位结论被误判定稿而误消警；真实定稿行（如「- **终验结果**：✅ 通过」）不受影响。
  const PENDING_ACCEPTANCE_LINE_RE = /^(?:[-*>]\s*)?[（(]?\s*(?:待(?:填|填写|补|补充|定|验收|结论|完成)?|待[^\n。]*?(?:填写|补充|验收)|todo|tbd|n\/a|—+|-+|\.{3,})\s*[）)]?$/i;
  const body = (text.slice(m.index + m[0].length).split(/\n##\s/)[0] || '').replace(/<!--[\s\S]*?-->/g, '');
  const lines = body.split('\n').map((l) => l.trim()).filter((l) => l && !PENDING_ACCEPTANCE_LINE_RE.test(l));
  return lines.length > 0;
}

/**
 * I-091：判断一条「对账提醒」看门狗行是否仍未闭环（collectWatchdogAlerts 的 isRowStillActive 专用，
 * 并 export 供 test-stage056.mjs 直接单测）。非对账提醒行原样返回 true 不影响既有判定链；
 * 对账提醒行按磁盘真实闭环状态核验：
 * 1) 命中 <slug>/submission.md：目录已不存在 / 已有更大序号阶段目录 / contract.md mtime >= submission.md mtime
 *    / contract.md 已含非空「## 验收结论」定稿段 ⇒ 已闭环 false；
 * 2) 命中 <slug>/contract.md：目录已不存在 / 更大序号阶段 / execution.md 存在且大于模板或 mtime >= contract.md mtime ⇒ false；
 * 3) 命中 C###-request.md：work/coordination/C###-reply.md 存在且 mtime >= request.md mtime ⇒ false；
 * 4) 其余未命中已知结构的行保守 true。
 */
export function isReconcileAlertStillActive(dir, row) {
  const text = String(row ?? '');
  if (!/对账提醒/.test(text)) return true;
  const stagesDir = join(dir, 'work', 'stages');
  const mSub = /([0-9]{3}-[^/\s|]+)\/submission\.md/.exec(text);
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
    if (mSub) {
      const subStat = statMtimeSafe(join(stageDir, 'submission.md'));
      if (conStat && subStat && conStat.mtimeMs >= subStat.mtimeMs) return false;
      if (hasFinalAcceptanceSection(conPath)) return false;
    } else {
      const exeStat = statMtimeSafe(join(stageDir, 'execution.md'));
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
      const machineMatch = /<!--\s*machine\s*([\s\S]*?)-->/m.exec(wText);
      if (machineMatch) {
        try {
          const machine = JSON.parse(machineMatch[1].trim());
          if (machine && typeof machine === 'object') {
            machineObj = machine;
            if (machine?.members && typeof machine.members === 'object') {
              membersArr = Object.values(machine.members);
            }
          }
        } catch { /* ignore malformed machine json */ }
      }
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
        // 会话新生阻塞行须先于通用 blocked 判定：看 rotateBlocked 而非 bl（watchdog 恢复后置 false 即自动解除）
        if (/会话新生阻塞|rotating_blocked/.test(row)) return membersArr.some((m) => m?.rotateBlocked === true);
        if (/blocked/i.test(row)) return membersArr.some((m) => m?.bl === true);
        if (/内存占用偏高/.test(row)) return membersArr.some((m) => m?.rssWarned === true);
        if (/疑似假闲置/.test(row)) return membersArr.some((m) => m?.falseIdleMtimeMs != null);
        if (/判定卡死/.test(row)) return membersArr.some((m) => m?.st === 'stuck');
        return true;
      };
      const rows = wText.split('\n').filter((l) => l.startsWith('| 2')).slice(0, 8);
      if (state !== 'paused' && rows.length > 0 && RESOLVED_RE.test(rows[0]) && !WARN_RE.test(rows[0])) {
        continue;
      }
      const topWarn = rows.find((r) => WARN_RE.test(r) && isRowStillActive(r));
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

const ovis = createOvisProxy();
const agyProxy = createAgyProxy({ fetchUpstreamJson: ovis.fetchUpstreamJson });
const agentPanel = createAgentPanelProxy();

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

async function handlePortalPaneKeys(req, res, json, { runHc = hcRunAsync } = {}) {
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
  try { body = await readBody(req); } catch { return json(400, { error: '非法 JSON 请求体' }); }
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

/** 统一门户鉴权：优先核验 CodingHub 独立白名单（自动双向同步 Ovis），并向下兼容 Ovis 原生 Token/设备鉴权。 */
async function verifyPortalAuth(req) {
  const cookies = parseCookies(req.headers?.cookie || '');
  const authHdr = String(req.headers?.authorization || '').trim();
  const deviceHdr = /^device\s+(.+)$/i.exec(authHdr)?.[1]?.trim() ?? null;
  const bearerHdr = /^bearer\s+(.+)$/i.exec(authHdr)?.[1]?.trim() ?? null;
  const candidates = [
    cookies.get(DEVICE_COOKIE_NAME),
    cookies.get('ch_ovis_device'),
    cookies.get('mc_device'),
    cookies.get('mc_ovis_device'),
    cookies.get('ovis_device'),
    cookies.get('ch_herdr_web_device'),
    cookies.get('mc_herdr_web_device'),
    cookies.get('herdr_web_device'),
    deviceHdr,
    bearerHdr,
  ].filter(Boolean);

  const mcHit = matchWhitelistedToken(candidates);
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

  if (req.method === 'GET' && subPath === '/status') {
    const auth = await verifyPortalAuth(req);
    const state = ensureAuthState();
    const tokStatus = getPairingTokenStatus();
    const cookies = parseCookies(req.headers?.cookie || '');
    const pwStepPassed = verifyPasswordStepToken(cookies.get(PW_STEP_COOKIE_NAME));
    if (!auth.authenticated) {
      return json(200, {
        ok: true,
        authenticated: false,
        passwordStepPassed: pwStepPassed,
        firstBootstrapAvailable: isFirstDeviceBootstrapAvailable(),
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
    try { body = await readBody(req); } catch { return json(400, { error: '非法 JSON 请求体' }); }
    const v = verifyCredentials(body.username, body.password, getClientIp(req));
    if (!v.ok) return json(v.status || 401, { error: v.error });
    // Docker 友好首设备免 SSH 直通（D-020 / 阶段 067）：全新安装态密码校验通过后免一次性 Token 直接入白名单。
    // 任何 await 之前先同步抢占 markFirstDeviceClaimed() 锁死引导，杜绝双请求并发绕过。
    if (isFirstDeviceBootstrapAvailable()) {
      markFirstDeviceClaimed();
      const label = String(body.label || defaultDeviceLabel(req)).trim().slice(0, 48);
      // 尽力同步向运行中 Ovis 正式注册该设备，避免 Ovis 内存缓存覆盖；Ovis 未运行或异常时独立生成 Token 照常工作
      let ovisEnrolled = { ok: false };
      try {
        ovisEnrolled = await ovis.enrollDeviceInOvis(label);
      } catch {
        ovisEnrolled = { ok: false };
      }
      const added = addWhitelistedDevice({
        rawToken: ovisEnrolled.ok ? ovisEnrolled.rawToken : undefined,
        id: ovisEnrolled.ok ? ovisEnrolled.id : undefined,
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
        ovisSyncedLive: Boolean(ovisEnrolled.ok),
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
    if (!verifyPasswordStepToken(cookies.get(PW_STEP_COOKIE_NAME))) {
      return json(401, { error: '请先完成第一步账号密码验证', code: 'password_step_required' });
    }
    let body;
    try { body = await readBody(req); } catch { return json(400, { error: '非法 JSON 请求体' }); }
    const consumed = consumePairingToken(body.token);
    if (!consumed.ok) {
      return json(403, { error: consumed.error, code: consumed.code });
    }
    const label = String(body.label || defaultDeviceLabel(req)).trim().slice(0, 48);
    // 优先同步向运行中 Ovis 正式注册该设备，避免 Ovis 内存缓存覆盖；Ovis 未运行或异常时独立生成 Token 照常工作
    let ovisEnrolled = { ok: false };
    try {
      ovisEnrolled = await ovis.enrollDeviceInOvis(label);
    } catch {
      ovisEnrolled = { ok: false };
    }
    const added = addWhitelistedDevice({
      rawToken: ovisEnrolled.ok ? ovisEnrolled.rawToken : undefined,
      id: ovisEnrolled.ok ? ovisEnrolled.id : undefined,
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
      ovisSyncedLive: Boolean(ovisEnrolled.ok),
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
    try { body = await readBody(req); } catch { return json(400, { error: '非法 JSON 请求体' }); }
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
    try { body = await readBody(req); } catch { return json(400, { error: '非法 JSON 请求体' }); }
    if (!body.id) return json(400, { error: '缺少设备 id' });
    const r = revokeWhitelistedDevice(String(body.id));
    if (!r.ok) return json(404, { error: r.error });
    await ovis.revokeDeviceInOvis(String(body.id));
    return json(200, { ok: true, removed: r.removed, devices: listSafeDevices() });
  }

  if (req.method === 'POST' && subPath === '/sync') {
    const r = syncWhitelistsBidirectional();
    return json(200, { ok: true, ...r, devices: listSafeDevices() });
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

  // 统一门户鉴权（独立 CodingHub 白名单 + 双向同步 Ovis 白名单）
  const auth = await verifyPortalAuth(req);
  if (!auth.authenticated) {
    return json(401, {
      error: '未鉴权：请先完成门户登录认证（账号密码 + 一次性 Token），认证通过后本设备永久入白名单',
      code: 'unauthorized',
      reason: auth.reason || 'codinghub_auth_required',
      authRequired: true,
    });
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

  if (req.method === 'GET' && subPath === '/api/watchdogs') {
    const ls = await hcLsAsync();
    return json(200, { ok: true, projects: await scanWatchdogRegistry({ runTicks: false, liveTerminals: ls.terminals }) });
  }

  if (req.method === 'POST' && subPath === '/api/watchdogs/remove') {
    let body;
    try { body = await readBody(req); } catch { return json(400, { error: '非法 JSON 请求体' }); }
    if (!body.dir) return json(400, { error: '缺少 dir' });
    const dir = expandHome(body.dir);
    const guard = forBrowse(dir);
    if (!guard.ok) return json(403, { error: guard.reason });
    const realTarget = existsSync(guard.resolved) ? realpathSync(guard.resolved) : guard.resolved;
    spawnSync(process.execPath, [WATCHDOG_STOP, '--project-root', realTarget], { encoding: 'utf8' });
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
    try { body = await readBody(req); } catch { return json(400, { error: '非法 JSON 请求体' }); }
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
  if (req.method === 'GET' && subPath === '/api/rotate/capabilities') {
    return json(200, await collectRotateCapabilities());
  }

  if (req.method === 'POST' && subPath === '/api/rotate/trigger') {
    if (auth.role === 'watch') {
      return json(403, { error: '只读观察设备无权触发会话新生', code: 'forbidden_watch_role' });
    }
    let body;
    try { body = await readBody(req); } catch { return json(400, { error: '非法 JSON 请求体' }); }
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
      try {
        const child = spawn(process.execPath, [...childArgs, '--force'], {
          cwd: guard.resolved,
          env: childEnv,
          detached: true,
          stdio: 'ignore',
        });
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
        return json(502, { error: `强制重生进程拉起失败：${e.message}`, code: 'rotate_spawn_failed' });
      }
    }

    // auto / cancel：--prepare 与 --cancel 是秒级动作，但门户是单线程服务且代理终端 WebSocket，
    // 严禁 spawnSync 阻塞事件循环（cancel 冲刷 .inbox 每封信都可能等 hc send）——一律异步拉起并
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
      // auto = --prepare + 大字喊话写作触发（D-014）；喊话经 sendAutoRotateShout 先抓屏暂存活 TUI 未发
      // 草稿（059）再 ctrl+u 清行、75s 超时（I-097）。喊话失败不影响 prepare 已成功的事实（ok 仍 true），
      // watchdog 重试链路会兜底重发写作提示。draftStashed 告知门户是否已暂存（解锁后自动无回车还回）。
      const shout = await sendAutoRotateShout(member.hcTerm, role, { projectRoot: guard.resolved, engine: member.engine || '' });
      result.shoutSent = shout.ok;
      if (!result.shoutSent) result.shoutError = shout.error;
      result.draftStashed = shout.draftStashed;
    }
    return json(200, result);
  }

  if (req.method === 'POST' && subPath === '/api/pair/start') {
    if (auth.role === 'watch') {
      return json(403, { error: '只读观察设备无权签发新设备配对码' });
    }
    const pr = await ovis.startDevicePairing(req);
    if (!pr.ok) return json(pr.status || 502, { error: pr.error || '生成配对码失败' });
    return json(200, { ok: true, ...pr.data });
  }

  if (req.method === 'GET' && subPath === '/api/sessions') {
    const r = await hcLsAsync();
    return json(200, { terminals: r.terminals, errors: r.error ? [r.error] : [] });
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
    return json(200, { path: base, parent: dirname(base), dirs: dirs.slice(0, 300) });
  }

  if (req.method === 'GET' && subPath === '/api/project') {
    const dir = expandHome(parsedUrl.searchParams.get('dir') || '~');
    const guard = forBrowse(dir);
    if (!guard.ok) return json(403, { error: guard.reason });
    if (!existsSync(guard.resolved)) return json(400, { error: `目录不存在: ${guard.resolved}` });
    return json(200, readProject(guard.resolved));
  }

  if (req.method === 'POST' && (subPath === '/api/preview' || subPath === '/api/scaffold')) {
    let body;
    try { body = await readBody(req); } catch { return json(400, { error: '非法 JSON 请求体' }); }
    if (!body.dir) return json(400, { error: '缺少 dir' });
    const targetDir = expandHome(body.dir);
    const guard = forTarget(targetDir);
    if (!guard.ok) return json(403, { error: guard.reason });
    const opts = { targetDir: guard.resolved, mode: (body.mode ?? 'S').toUpperCase(), fullAccess: body.fullAccess !== false };
    for (const k of ['agent', 'leader', 'supervisor', 'verifier']) {
      if (body[k]) opts[k] = body[k];
      if (body[`${k}Engine`]) opts[`${k}Engine`] = body[`${k}Engine`];
    }
    let plan;
    try {
      plan = buildPlan(opts);
    } catch (e) {
      return json(400, { error: e.message });
    }
    if (plan.unsafe) {
      return json(409, { error: plan.reason, alreadyInitialized: true, project: readProject(guard.resolved) });
    }
    if (subPath === '/api/preview') return json(200, plan);
    const made = applyPlan(plan, opts.targetDir);
    const v = validateTree(opts.targetDir, opts.mode);
    let watchdogRegistered = null;
    if (v.ok) {
      const regRes = registerWatchdogProject(opts.targetDir, { mode: opts.mode });
      triggerProjectWatchdogTick(regRes.entry.dir);
      watchdogRegistered = regRes.entry;
    }
    return json(v.ok ? 200 : 500, { made: made.length, validate: v, watchdogRegistered });
  }

  if (req.method === 'POST' && subPath === '/api/save') {
    let body;
    try { body = await readBody(req); } catch { return json(400, { error: '非法 JSON 请求体' }); }
    if (!body.dir) return json(400, { error: '缺少 dir' });
    const dir = expandHome(body.dir);
    const guard = forBrowse(dir);
    if (!guard.ok) return json(403, { error: guard.reason });
    const proj = readProject(guard.resolved);
    if (!proj.initialized) return json(409, { error: '目标未初始化（无 ledger/roster.md）——先铺设' });
    const mode = (body.mode ?? proj.mode ?? 'S').toUpperCase();
    if (!['S', 'M'].includes(mode)) return json(400, { error: `非法 mode: ${mode}` });
    const fullAccess = body.fullAccess !== undefined ? Boolean(body.fullAccess) : (proj.fullAccess ?? true);
    const bad = validateMembers(mode, body.members);
    if (bad) return json(400, { error: bad });
    let resolvedMembers;
    try {
      resolvedMembers = resolveMembersFromList(
        mode,
        body.members.map((m) => ({ key: m.role, id: m.hcTerm.trim(), status: m.status })),
        proj.members ?? []
      );
    } catch (e) {
      return json(400, { error: e.message });
    }
    const rosterPath = join(guard.resolved, 'ledger', 'roster.md');
    const escape = forSaveFile(rosterPath);
    if (!escape.ok) return json(403, { error: escape.reason });
    let backedUpTo = null;
    if (existsSync(rosterPath)) backedUpTo = backupRosterFile(guard.resolved, rosterPath);
    writeFileAtomic(rosterPath, rosterMd(mode, resolvedMembers, proj.roleDefs ?? [], { fullAccess }));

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
      if (proj.mode !== 'M' || !existsSync(join(realTarget, 'scripts', 'send.mjs'))) {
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
    return json(200, { saved: true, backedUpTo, watchdogStopped, watchdogRegistered, modeSynced, project: after });
  }

  if (req.method === 'POST' && subPath === '/api/sync') {
    let body;
    try { body = await readBody(req); } catch { return json(400, { error: '非法 JSON 请求体' }); }
    if (!body.dir) return json(400, { error: '缺少 dir' });
    const guard = forBrowse(expandHome(body.dir));
    if (!guard.ok) return json(403, { error: guard.reason });
    const sp = buildSyncPlan(guard.resolved);
    if (sp.missing) return json(409, { error: sp.reason });
    const updated = applySyncPlan(sp, guard.resolved);
    return json(200, { synced: true, mode: sp.mode, updated });
  }

  return json(404, { error: 'not found' });
}

const server = http.createServer(async (req, res) => {
  const json = (code, obj) => {
    res.writeHead(code, { 'Content-Type': 'application/json; charset=utf-8', 'Cache-Control': 'no-store' });
    res.end(JSON.stringify(obj));
  };
  try {
    const url = new URL(req.url || '/', 'http://x');
    const pathname = url.pathname;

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

    // 契约 3 双路径别名：/api/rotate/capabilities 与 /_init/api/rotate/capabilities 同一处理函数与同一鉴权链
    if (req.method === 'GET' && pathname === '/api/rotate/capabilities') {
      return await handleInitializer('/api/rotate/capabilities', req, res, json);
    }

    // 顶层访问 `/`（非 iframe 且非 Ovis 原生手机 App）或 `/portal` → 单端口三板块壳页
    const isIframe = url.searchParams.get('embed') === '1' || req.headers['sec-fetch-dest'] === 'iframe';
    const isNativeApp = isNativeOvisAppRequest(req);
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
      return agentPanel.proxyHttp(req, res, pathname + url.search);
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
      const auth = await verifyPortalAuth(req);
      if (auth.authenticated) {
        const handled = await agyProxy.tryHandle(req, res, url);
        if (handled) return;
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
    return agentPanel.proxyUpgrade(req, clientSocket, head);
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

if ((process.env.CODINGHUB_NO_LISTEN ?? process.env.MULTI_CLI_NO_LISTEN) !== '1') {
  ensureAuthState();
  syncWhitelistsBidirectional();
  const authSyncTimer = setInterval(() => {
    try { syncWhitelistsBidirectional(); } catch { /* ignore */ }
  }, 60_000);
  authSyncTimer.unref?.();

  const shutdown = () => {
    agentPanel.stopManaged();
    try { server.close(); } catch { /* ignore */ }
    process.exit(0);
  };
  process.on('SIGTERM', shutdown);
  process.on('SIGINT', shutdown);
  process.on('exit', () => agentPanel.stopManaged());

  server.listen(PORT, '0.0.0.0', () => {
    // I-082（C039）：startManaged 会先 unlinkSync 既有 agent-panel .sock（panel-proxy.mjs），必须等端口
    // 绑定成功后再执行——置于回调首部，任何重复实例撞 EADDRINUSE 时物理不可能触碰现网 socket；
    // 看门狗调度器同理（重复实例零触碰真实账本）。
    agentPanel.startManaged();
    setupWatchdogScheduler();
    console.log(
      `CodingHub v${PKG_VERSION}: http://0.0.0.0:${PORT}（/_init/ + /_panel/ [${agentPanel.panelOrigin}] + Ovis ${ovis.ovisOrigin} [auth=codinghub+ovis-dual]，总台看门狗表: ${getWatchdogRegistryFile()}，白名单根: ${allowedRoots().join(':')}）`
    );
  });
}
