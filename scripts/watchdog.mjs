#!/usr/bin/env node
// watchdog v3.7 —— hc 时代薄检测器 + 通用引擎兜底 + 假闲置交叉校验 + 会话新生联动（T020 / T029 / I-005 / 阶段 021 D-014）
//
// 用法：node scripts/watchdog.mjs --tick [--project-root <dir>]
// 复活核心已抽离至 ./revive.mjs；引擎策略见 ./engines.json。
// 账本：work/status/watchdog.md（程序独占写）。测试：WATCHDOG_NO_SEND=1 只打印不投递。
//
// 新生联动（阶段 021 / D-014，全部在崩溃自愈之前判定防误抢拉）：
//   · rotating 席跳过常规 tryHeal，改走新生接管：preparing 超时 → force 直接拉起
//     rotate.mjs <role> --exec --hard-fallback（detached 不等待）；auto 在 retryCount<maxPrepareRetries
//     时递增 retryCount/重置 phaseStartedAt 并经 healMember(allowRotatingRetry) 同壳拉活重发写作提示，
//     重试耗尽则切 rotating_blocked（标签 + 锁 blocked:true + 账本事件含 blocked + 分级知会 leader/human）；
//   · switching/awaiting_new 死锁（isRoleRotating 合成 blocked）与标签 rotating_blocked 席完全停手；
//   · 恢复正常态自动解除 rotateBlocked（记「会话新生阻塞告警解除」）并补发遗留 .inbox/ 队列；
//   · 全局体积警示（rotate-settings.json warnEnabled）：分引擎阈值 agyDbMb/agyJsonlMb/jsonlMb/zcodeRssMb，
//     超标且过 warnCooldownMin 冷却才发 rotate_warn（S 模式直写账本与 PTY 提醒，M 模式 sendTyped 发目标席）。
// 测试注入：WATCHDOG_NOW_MS（tick 时钟）/ WATCHDOG_NO_SEND / WATCHDOG_PROC_ROOT（存储探测 /proc 根，
// 仅影响只读探测，体积警示与死锁判定的单测隔离用）。

import { createHash } from 'node:crypto';
import { existsSync, readFileSync, writeFileSync, mkdirSync, statSync, readdirSync } from 'node:fs';
import { join, dirname, basename } from 'node:path';
import { spawn, spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { findProjectRoot, parseRoster } from './roster.mjs';
import { hc, hcCoreReachable, hcGet, stripAnsi } from './hc.mjs';
import { isMemberPaused, needsHeal, healMember, waitForEngineReady } from './revive.mjs';
import { getEngineSpec, readPidRssMb, measureSessionStorage, extractIdFromArgv } from './engines.mjs';
import { readRotateSettings } from './rotate-config.mjs';
import { buildProtocolMessage } from './protocol.mjs';
import { isRoleRotating, readRotateLock, writeRotateLock, flushInboxQueue, setHcLifecycle, LIFECYCLE_LABEL } from './rotate.mjs';

const argv = process.argv;
const root = argv.includes('--project-root')
  ? argv[argv.indexOf('--project-root') + 1]
  : findProjectRoot(dirname(fileURLToPath(import.meta.url)));
if (!root || !existsSync(join(root, 'ledger', 'roster.md'))) {
  console.error('未找到项目根（ledger/roster.md）');
  process.exit(3);
}
const roster = parseRoster(root);
if (roster.mode !== 'M' && roster.mode !== 'S') process.exit(0);
const IS_S_MODE = roster.mode === 'S';

const LEDGER = IS_S_MODE
  ? join(root, 'work', 'runtime', 'watchdog.md')
  : join(root, 'work', 'status', 'watchdog.md');
const DEF = { suspiciousMin: 30, inquiryWindowMin: 10, workingTimeoutMin: 120, rssWarnMb: 2500 };
const NOW = Number(process.env.WATCHDOG_NOW_MS) || Date.now();
const USED_CORPSES = new Set(); // tick 内壳消费登记（防多席抢同一壳）
const MIN = 60000;
// 存储体积探测 /proc 根（默认真实 /proc；单测注入 WATCHDOG_PROC_ROOT 指向伪造目录树，零碰宿主会话数据）
const PROC_ROOT = process.env.WATCHDOG_PROC_ROOT || '/proc';

// ---------- 账本读写（继承 D-003 结构） ----------
function loadLedger() {
  let text = '';
  try { text = readFileSync(LEDGER, 'utf8'); } catch { /* 首次生成 */ }
  const params = { ...DEF };
  const pm = /suspiciousMin=(\d+)\s+inquiryWindowMin=(\d+)(?:\s+workingTimeoutMin=(\d+))?(?:\s+rssWarnMb=(\d+))?/.exec(text);
  if (pm) {
    params.suspiciousMin = +pm[1]; params.inquiryWindowMin = +pm[2];
    if (pm[3] !== undefined) params.workingTimeoutMin = +pm[3];
    if (pm[4] !== undefined) params.rssWarnMb = +pm[4];
  }
  const state = /^state:\s*(\w+)\s*$/m.exec(text)?.[1] ?? 'normal';
  let machine = {};
  try { machine = JSON.parse(/<!-- machine\n([\s\S]*?)\n-->/.exec(text)?.[1] ?? '{}'); } catch { /* 重置 */ }
  const events = text.split('\n').filter((l) => l.startsWith('| 2')).slice(0, 49); // 新在上(unshift)，保留最新 49 条
  return { params, state, machine, events };
}

function saveLedger(L) {
  const members = Object.entries(L.machine.members ?? {}).map(([k, v]) => `    "${k}": ${JSON.stringify(v)}`).join(',\n');
  // I-078：hcCoreDown 是机器级（非成员级）标记，须随账本持久化——供恢复首 tick 判定与 server.mjs::collectWatchdogAlerts 消警
  const machineJson = typeof L.machine.hcCoreDown === 'boolean'
    ? `{"hcCoreDown": ${L.machine.hcCoreDown}, "members":{\n${members}\n}}`
    : `{"members":{\n${members}\n}}`;
  const body = [
    '# watchdog 账本（程序独占写——agent 勿手编；human 可读）',
    '',
    '> v3.6（T020/T029/T034）：hc 状态机 + screenRules 兜底 + 假闲置交叉比对 + RSS 过载告警 + 对账自愈。参数（改本行即改本项目）：',
    `> params: suspiciousMin=${L.params.suspiciousMin} inquiryWindowMin=${L.params.inquiryWindowMin} workingTimeoutMin=${L.params.workingTimeoutMin} rssWarnMb=${L.params.rssWarnMb}`,
    '',
    `state: ${L.state}`,
    '',
    '<!-- machine',
    machineJson,
    '-->',
    '',
    '## 事件（新在上）',
    '| 时间 | 事件 | 明细 |',
    '|---|---|---|',
    ...L.events,
    '',
  ].join('\n');
  mkdirSync(dirname(LEDGER), { recursive: true });
  writeFileSync(LEDGER, body);
}

const sanitizeCell = (s) => String(s ?? '').replace(/[\r\n]+/g, ' ').replace(/\|/g, '｜').trim();
const ev = (L, event, detail) => {
  L.events.unshift(`| ${new Date(NOW).toLocaleString('sv').slice(0, 16)} | ${sanitizeCell(event)} | ${sanitizeCell(detail)} |`);
};

// ---------- 投递（结构化 --from watchdog --type ...；--bypass-rotate-queue 系统通道穿透新生信箱） ----------

/** S 模式专用：把 rotate_warn / rotate_retry 同款提示正文直投目标代理 PTY（终验返工修 2，契约 S3 第 4 条：
 * 「S 模式直写账本与 PTY 提醒，M 模式经 sendTyped 发目标席」）。正文一律取 protocol.mjs
 * buildProtocolMessage 的 signed（不另写文案）；投递失败仅记 stderr 不崩溃；账本事件仍由调用点 ev() 负责。 */
function deliverAgentPty(toRole, typeArgs) {
  const getVal = (flag) => { const i = typeArgs.indexOf(flag); return i >= 0 ? typeArgs[i + 1] : null; };
  const proto = buildProtocolMessage({
    root, fromRole: 'watchdog', toRole, type: 'watchdog_alert',
    code: getVal('--code'), role: toRole, metric: getVal('--metric'),
  });
  if (!proto.ok) {
    console.error(`S 模式 PTY 提醒构建失败（${toRole}）：${proto.error || '未知错误'}`);
    return;
  }
  let term = null;
  try {
    // 重新读盘解析 roster：新生同壳拉活可能已原子回写「hc终端」列（提醒须投到拉活后的终端）
    const member = parseRoster(root).members.find((m) => m.role === toRole);
    term = member?.hcTerm && member.hcTerm !== '—' ? member.hcTerm : null;
  } catch { term = null; }
  if (!term) return;
  const r = hc(['send', term, proto.signed], 15_000);
  if (r.status !== 0) console.error(`S 模式 PTY 提醒投递失败（${toRole} → ${term}）：${String(r.err || r.out).slice(0, 120)}`);
}

function sendTyped(toRole, typeArgs) {
  if (process.env.WATCHDOG_NO_SEND) return console.log(`[NO_SEND] → ${toRole}: ${typeArgs.join(' ')}`);
  if (IS_S_MODE || toRole === 'human') {
    console.log(`[报 human→账本] ${typeArgs.join(' ')}`);
    // S 模式下 rotate_warn / rotate_retry 的收件方是目标代理自身：账本之外加投代理 PTY（rotate_blocked
    // 等其余告警仍仅写账本，供门户通知 human）。M 模式与 human 收件的既有路径零改动。
    if (IS_S_MODE && toRole !== 'human') {
      const i = typeArgs.indexOf('--code');
      const code = i >= 0 ? typeArgs[i + 1] : null;
      if (code === 'rotate_warn' || code === 'rotate_retry') deliverAgentPty(toRole, typeArgs);
    }
    return;
  }
  const cleanEnv = { ...process.env };
  delete cleanEnv.HC_TERMINAL_ID;
  const hereSend = join(dirname(fileURLToPath(import.meta.url)), 'send.mjs');
  const sendScript = existsSync(join(root, 'scripts', 'send.mjs')) ? join(root, 'scripts', 'send.mjs') : hereSend;
  const r = spawnSync(process.execPath, [sendScript, toRole, '--from', 'watchdog', '--bypass-rotate-queue', '--project-root', root, ...typeArgs], {
    encoding: 'utf8', cwd: root, env: cleanEnv,
  });
  if (r.status !== 0) console.error(`告警投递失败（${toRole}）：${(r.stderr || '').trim()}`);
}

// ---------- 会话新生联动（阶段 021 / D-014：接管判定一律置于崩溃自愈之前，防 watchdog 误抢拉） ----------

/** force 模式 preparing 超时：宿主身份拉起同目录 rotate.mjs --exec --hard-fallback（detached 不等待）。
 * 子进程剥离 HC_TERMINAL_ID（宿主身份，rotate --hard-fallback 仅放行宿主调用方）与 ROTATE_NOW_MS
 * （子进程轮询循环需真实时钟推进，tick 的测试时钟注入只对本次判定生效）。 */
function spawnRotateHardFallback(role) {
  const cleanEnv = { ...process.env };
  delete cleanEnv.HC_TERMINAL_ID;
  delete cleanEnv.ROTATE_NOW_MS;
  const rotateScript = join(dirname(fileURLToPath(import.meta.url)), 'rotate.mjs');
  const child = spawn(process.execPath, [rotateScript, role, '--exec', '--hard-fallback', '--project-root', root], {
    detached: true,
    stdio: 'ignore',
    env: cleanEnv,
  });
  child.unref();
  return child.pid;
}

/** 切 rotating_blocked：标签 + 锁 blocked:true + 账本 rotateBlocked/事件（事件含 blocked 供门户顶栏识别）
 * + 分级知会（blocked 席为 leader → human；supervisor/verifier → leader；S 模式 sendTyped 走账本与 PTY）。
 * 首次事件与知会只发一次；标签写失败时下轮 tick 经合成 blocked 分支重试收敛。 */
function transitionToRotatingBlocked(o, st, L2, reason) {
  const first = st.rotateBlocked !== true;
  setHcLifecycle(o.hcTerm, 'rotating_blocked');
  writeRotateLock(root, o.role, { blocked: true });
  st.rotateBlocked = true;
  if (first) {
    ev(L2, `${o.role} 会话新生阻塞（rotating_blocked）`, `blocked｜${reason}`);
    sendTyped(o.role === 'leader' ? 'human' : 'leader', [
      '--type', 'watchdog_alert', '--code', 'rotate_blocked', '--role', o.role, '--metric', String(reason).slice(0, 48),
    ]);
  }
}

/** rotating 席新生接管：仅处理 preparing 超时三分支（force 硬切 / auto 同壳重试 / 重试耗尽切阻塞）。
 * 无锁或未超时一律不动作（等 rotate 进程自身推进或下轮 tick）。switching/awaiting_new 死锁不在此判
 * ——isRoleRotating 已将其合成为 rotating_blocked，由调用方切阻塞告警。 */
function takeoverRotating(o, st, L2, settings) {
  const lock = readRotateLock(root, o.role);
  if (!lock || lock.phase !== 'preparing') return;
  if (NOW - Number(lock.phaseStartedAt ?? lock.startedAt ?? 0) < settings.prepareTimeoutMin * MIN) return;
  if (lock.mode === 'force') {
    ev(L2, `${o.role} 新生写作超时（force）`, `preparing 超 ${settings.prepareTimeoutMin}min → 宿主拉起 rotate --exec --hard-fallback 硬切（不进 rotating_blocked）`);
    spawnRotateHardFallback(o.role);
    return;
  }
  const retryCount = Number(lock.retryCount || 0);
  if (retryCount < settings.maxPrepareRetries) {
    // auto 同壳重试：递增 retryCount + 重置 phaseStartedAt，保持 codinghub.lifecycle=rotating 不变
    writeRotateLock(root, o.role, { retryCount: retryCount + 1, phaseStartedAt: NOW });
    ev(L2, `${o.role} 新生写作超时→同壳重试`, `第 ${retryCount + 1}/${settings.maxPrepareRetries} 次（保持 rotating，重计 ${settings.prepareTimeoutMin}min）`);
    healMember(o, {
      root,
      members,
      fullAccess: roster.fullAccess,
      usedCorpses: USED_CORPSES,
      allowRotatingRetry: true,
      onLog: (n, d) => ev(L2, n, d),
    });
    // 无论拉活成败都重发写作提示（survivor 保护下的活会话同样需要被提醒赶工）
    sendTyped(o.role, ['--type', 'watchdog_alert', '--code', 'rotate_retry', '--role', o.role, '--metric', `${retryCount + 1}/${settings.maxPrepareRetries}`]);
    return;
  }
  transitionToRotatingBlocked(o, st, L2, `preparing 超时且重试耗尽（${retryCount}/${settings.maxPrepareRetries}），不再自动第 ${retryCount + 1} 次重试`);
}

/** 合成 blocked（标签仍 rotating 但 isRoleRotating 已判阻塞）的切换原因（供事件与知会明细）。 */
function rotateBlockedReason(projectRoot, role, settings) {
  const lock = readRotateLock(projectRoot, role);
  if (lock?.blocked === true) return '锁已标 blocked（新生阻塞确认）';
  return `phase=${lock?.phase ?? '?'} 死锁超 ${settings.switchDeadlockMin}min 且持锁进程已死`;
}

/** 分引擎体积阈值判定（D-014）：agy 比 dbBytes(含-wal)/agyDbMb 与 jsonlBytes/agyJsonlMb；
 * claude/codex/pi/kimi 比 jsonlBytes/jsonlMb；zcode 比 rssMb/zcodeRssMb。超标返回度量标签，否则 null。 */
function storageOverThreshold(engine, s, settings) {
  if (!s) return null;
  if (engine === 'agy') {
    if (s.dbBytes != null && s.dbBytes >= settings.agyDbMb * 1024 * 1024) return s.displayLabel;
    if (s.jsonlBytes != null && s.jsonlBytes >= settings.agyJsonlMb * 1024 * 1024) return s.displayLabel;
    return null;
  }
  if (engine === 'claude' || engine === 'codex' || engine === 'pi' || engine === 'kimi') {
    return s.jsonlBytes != null && s.jsonlBytes >= settings.jsonlMb * 1024 * 1024 ? s.displayLabel : null;
  }
  if (engine === 'zcode') {
    return s.rssMb != null && s.rssMb >= settings.zcodeRssMb ? s.displayLabel : null;
  }
  return null;
}

// ---------- 状态探测（OSC 7501 优先，customShell 走 engines.json screenRules 兜底） ----------

function probeMemberStatus(o, g, st, spec) {
  if (g.status) {
    st.screenHash = null;
    st.screenChangedAt = null;
    return { state: g.status.state ?? null, msg: String(g.status.msg ?? ''), statusMs: g.statusMs ?? null, source: 'hc' };
  }
  const rules = spec?.screenRules;
  if (!rules) return { state: null, msg: '', statusMs: null, source: 'none' };

  const rd = hc(['read', '--json', o.hcTerm], 10_000);
  if (rd.status !== 0) return { state: null, msg: '', statusMs: null, source: 'screen_err' };
  let rawScreen = rd.out;
  try {
    const parsed = JSON.parse(rd.out);
    if (parsed && typeof parsed.text === 'string') rawScreen = parsed.text;
  } catch { /* 兼容非 --json 纯文本输出 */ }
  const clean = stripAnsi(rawScreen).trimEnd();
  const lines = clean.split('\n').map((l) => l.trimEnd()).filter((l) => l.length > 0).slice(-(rules.tailLines || 35));
  const blockedLines = lines.slice(-14);
  const tailBlocked = blockedLines.join('\n');
  const tailWorking = lines.slice(-10).join('\n');
  const tailIdle = lines.slice(-6).join('\n');
  const hash = createHash('sha1').update(lines.slice(-15).join('\n')).digest('hex').slice(0, 16);
  const prevHash = st.screenHash ?? null;
  st.screenHash = hash;

  for (const re of rules.blocked) {
    const m = re.exec(tailBlocked);
    if (m) {
      st.screenChangedAt = null;
      const line = blockedLines.find((l) => re.test(l)) || m[0];
      return { state: 'blocked', msg: line.trim().slice(0, 80), statusMs: null, source: 'screen' };
    }
  }
  for (const re of rules.working) {
    if (re.test(tailWorking)) {
      if (hash !== prevHash || !st.screenChangedAt) st.screenChangedAt = NOW;
      return { state: 'working', msg: '', statusMs: st.screenChangedAt, source: 'screen' };
    }
  }
  for (const re of rules.idle) {
    if (re.test(tailIdle)) {
      st.screenChangedAt = null;
      return { state: 'idle', msg: '', statusMs: null, source: 'screen' };
    }
  }
  st.screenChangedAt = null;
  return { state: null, msg: '', statusMs: null, source: 'screen' };
}

function parseWaitingUntilMs(text, anchorMs) {
  const m = /^\s*(?:-\s*)?\*{0,2}(?:waiting_until|eta)\*{0,2}\s*[:：]\s*(.+?)\s*$/im.exec(text || '');
  if (!m) return null;
  const raw = m[1].trim().replace(/^[`"'~约\s]+|[`"'\s]+$/g, '');
  if (!raw) return null;

  const rel = /^\+(\d+(?:\.\d+)?)\s*(s|sec|secs|m|min|mins|minute|minutes|h|hr|hrs|hour|hours)$/i.exec(raw);
  if (rel) {
    const n = Number(rel[1]);
    const u = rel[2].toLowerCase();
    const mult = u.startsWith('s') ? 1000 : u.startsWith('h') ? 3600_000 : MIN;
    return Number.isFinite(n) && n > 0 ? Math.trunc(anchorMs + n * mult) : null;
  }

  const dt = /^(\d{4})-(\d{2})-(\d{2})(?:[T\s](\d{2}):(\d{2})(?::(\d{2}))?)?(?:\s*([Zz]|[+-]\d{2}:?\d{2}))?$/.exec(raw);
  if (dt && dt[4] != null) {
    if (dt[7]) {
      const tz = /^[+-]\d{4}$/.test(dt[7]) ? `${dt[7].slice(0, 3)}:${dt[7].slice(3)}` : dt[7];
      const parsed = Date.parse(`${dt[1]}-${dt[2]}-${dt[3]}T${dt[4]}:${dt[5]}:${dt[6] || '00'}${tz}`);
      return Number.isFinite(parsed) ? parsed : null;
    }
    const t = new Date(Number(dt[1]), Number(dt[2]) - 1, Number(dt[3]), Number(dt[4]), Number(dt[5]), Number(dt[6] || 0), 0).getTime();
    return Number.isFinite(t) ? t : null;
  }

  const hm = /^(\d{1,2}):(\d{2})$/.exec(raw);
  if (hm) {
    const hh = Number(hm[1]);
    const mm = Number(hm[2]);
    if (hh > 23 || mm > 59) return null;
    const base = new Date(anchorMs || NOW);
    let t = new Date(base.getFullYear(), base.getMonth(), base.getDate(), hh, mm, 0, 0).getTime();
    if (t < (anchorMs || NOW) - MIN) t += 86_400_000;
    return t;
  }

  if (/^\d{4}-\d{2}-\d{2}/.test(raw)) {
    const parsed = Date.parse(raw);
    return Number.isFinite(parsed) ? parsed : null;
  }
  return null;
}

function readRoleStatusFile(projectRoot, role) {
  const fp = join(projectRoot, 'work', 'status', `${role}.md`);
  if (!existsSync(fp)) {
    return { exists: false, mtimeMs: 0, busy: false, waiting: false, waitingUntilMs: null, firstLine: '', label: '' };
  }
  try {
    const mtimeMs = Math.trunc(statSync(fp).mtimeMs);
    const raw = readFileSync(fp, 'utf8');
    const lines = raw.split('\n').map((l) => l.trim()).filter(Boolean);
    const firstLine = lines[0] ?? '';
    let stateText = firstLine;
    if (!/^[🟡⏳🟢]/.test(firstLine)) {
      const sm = /^(?:-\s*)?\*{0,2}state\*{0,2}\s*[:：]\s*(.+)$/im.exec(raw);
      if (sm) stateText = sm[1].trim();
      else {
        const symLine = lines.find((l) => !l.startsWith('#') && /^[🟡⏳🟢]/.test(l));
        if (symLine) stateText = symLine;
      }
    }
    const explicitIdle = /^🟢/.test(stateText) || /^(?:idle|done|standby|paused|completed|awaiting[_-]?human)/i.test(stateText);
    const waiting = !explicitIdle && (/^⏳/.test(stateText) || /^waiting/i.test(stateText));
    const busy = !explicitIdle && !waiting && (/^🟡/.test(stateText) || /^(?:busy|working|running|in[_-]?progress|verifying)/i.test(stateText));
    const waitingUntilMs = parseWaitingUntilMs(raw, mtimeMs);
    return { exists: true, mtimeMs, busy, waiting, waitingUntilMs, firstLine, label: stateText };
  } catch {
    return { exists: false, mtimeMs: 0, busy: false, waiting: false, waitingUntilMs: null, firstLine: '', label: '' };
  }
}

function latestMtimeMs(p, depthLeft = 2) {
  if (!existsSync(p)) return 0;
  try {
    const st = statSync(p);
    if (!st.isDirectory()) return Math.trunc(st.mtimeMs);
    if (depthLeft <= 0) return 0;
    let max = 0;
    for (const ent of readdirSync(p, { withFileTypes: true })) {
      const m = latestMtimeMs(join(p, ent.name), depthLeft - 1);
      if (m > max) max = m;
    }
    return max;
  } catch {
    return 0;
  }
}

function resolveActiveStageDir(projectRoot) {
  const tasksPath = join(projectRoot, 'ledger', 'tasks.md');
  if (existsSync(tasksPath)) {
    try {
      const head = readFileSync(tasksPath, 'utf8').split('\n').slice(0, 20).join('\n');
      const ptrLine = head.split('\n').find((l) => l.includes('当前指针')) ?? head;
      const m = /work\/stages\/(\d{3}-[^\s)`/]+)/.exec(ptrLine);
      if (m) {
        const d = join(projectRoot, 'work', 'stages', m[1]);
        if (existsSync(d)) return d;
      }
    } catch { /* 回退扫描目录 */ }
  }
  const stagesRoot = join(projectRoot, 'work', 'stages');
  if (!existsSync(stagesRoot)) return null;
  try {
    const dirs = readdirSync(stagesRoot, { withFileTypes: true })
      .filter((e) => e.isDirectory() && /^\d{3}-/.test(e.name))
      .map((e) => e.name)
      .sort()
      .reverse();
    return dirs[0] ? join(stagesRoot, dirs[0]) : null;
  } catch {
    return null;
  }
}

function readRoleActivityMs(projectRoot, role) {
  let max = 0;
  const bump = (m) => { if (m > max) max = m; };
  const coordDir = join(projectRoot, 'work', 'coordination');
  if (existsSync(coordDir)) {
    const pat = role === 'leader' ? /-(?:reply|query)\.md$/ : /-(?:request|response|notify)\.md$/;
    try {
      for (const ent of readdirSync(coordDir, { withFileTypes: true })) {
        if (ent.isFile() && pat.test(ent.name)) bump(latestMtimeMs(join(coordDir, ent.name), 0));
      }
    } catch { /* 忽略 */ }
  }
  const stageDir = resolveActiveStageDir(projectRoot);
  if (role === 'supervisor' && stageDir) {
    bump(latestMtimeMs(join(stageDir, 'execution.md'), 0));
    bump(latestMtimeMs(join(stageDir, 'submission.md'), 0));
    bump(latestMtimeMs(join(stageDir, 'evidence'), 2));
  } else if (role === 'verifier') {
    bump(latestMtimeMs(join(projectRoot, 'work', 'verification'), 1));
  } else if (role === 'leader') {
    if (stageDir) bump(latestMtimeMs(join(stageDir, 'contract.md'), 0));
    for (const f of ['tasks.md', 'log.md', 'issues.md', 'decisions.md', 'gotchas.md', 'params.md']) {
      bump(latestMtimeMs(join(projectRoot, 'ledger', f), 0));
    }
  }
  return max;
}

// ---------- 轻量盘面对账（防消息丢失后双方静默死锁） ----------
function isEditedStageDoc(fp) {
  if (!existsSync(fp)) return false;
  try {
    const t = readFileSync(fp, 'utf8').trim();
    return Boolean(t && !/^#\s*(?:T###|NNN)-<slug>/.test(t));
  } catch {
    return false;
  }
}

function reconcileIdleMailbox(projectRoot, o, st, L2, lastActivityMs) {
  const graceMs = Math.min(5, Math.max(1, L2.params.suspiciousMin)) * MIN;
  if (o.role === 'leader') {
    const coordDir = join(projectRoot, 'work', 'coordination');
    if (existsSync(coordDir)) {
      try {
        const files = readdirSync(coordDir);
        const reqs = files.filter((f) => /^C\d{3,4}-request\.md$/i.test(f)).sort();
        for (const reqFile of reqs) {
          const cid = reqFile.split('-')[0].toUpperCase();
          const repFile = `${cid}-reply.md`;
          if (files.includes(repFile) || existsSync(join(coordDir, repFile))) continue;
          const reqPath = join(coordDir, reqFile);
          if (!isEditedStageDoc(reqPath)) continue;
          const reqMtime = Math.trunc(statSync(reqPath).mtimeMs);
          if (NOW - reqMtime >= graceMs && lastActivityMs < reqMtime) {
            const key = `${cid}@${reqMtime}`;
            if (st.reconciledCoord !== key) {
              st.reconciledCoord = key;
              ev(L2, 'leader 待办请示对账提醒', `${reqFile} 已落盘超过 ${Math.round((NOW - reqMtime) / MIN)}min 但未见 ${repFile} 且 leader 空闲——自动补发提醒`);
              sendTyped('leader', ['--type', 'watchdog_alert', '--code', 'reconcile', '--role', 'leader', '--metric', `未答复请示 ${reqFile}`]);
              return;
            }
          }
        }
      } catch { /* ignore */ }
    }
    const stageDir = resolveActiveStageDir(projectRoot);
    if (stageDir) {
      const subPath = join(stageDir, 'submission.md');
      const conPath = join(stageDir, 'contract.md');
      if (isEditedStageDoc(subPath) && existsSync(conPath)) {
        const subMtime = Math.trunc(statSync(subPath).mtimeMs);
        const conMtime = Math.trunc(statSync(conPath).mtimeMs);
        if (subMtime > conMtime && NOW - subMtime >= graceMs && lastActivityMs < subMtime) {
          if (st.reconciledSub !== subMtime) {
            st.reconciledSub = subMtime;
            const slug = basename(stageDir);
            ev(L2, 'leader 待验收提交对账提醒', `${slug}/submission.md 新于 contract.md 且 leader 空闲——自动补发提醒`);
            sendTyped('leader', ['--type', 'watchdog_alert', '--code', 'reconcile', '--role', 'leader', '--metric', `${slug} submission.md 待验收`]);
          }
        }
      }
    }
  } else if (o.role === 'supervisor') {
    const stageDir = resolveActiveStageDir(projectRoot);
    if (stageDir) {
      const conPath = join(stageDir, 'contract.md');
      const exePath = join(stageDir, 'execution.md');
      if (isEditedStageDoc(conPath) && !isEditedStageDoc(exePath)) {
        const conMtime = Math.trunc(statSync(conPath).mtimeMs);
        if (NOW - conMtime >= graceMs && lastActivityMs < conMtime) {
          if (st.reconciledContract !== conMtime) {
            st.reconciledContract = conMtime;
            const slug = basename(stageDir);
            ev(L2, 'supervisor 待开工契约对账提醒', `${slug}/contract.md 已立项但 execution.md 仍未初始化且 supervisor 空闲——自动补发提醒`);
            sendTyped('supervisor', ['--type', 'watchdog_alert', '--code', 'reconcile', '--role', 'supervisor', '--metric', `${slug} contract.md 待接单`]);
          }
        }
      }
    }
  }
}

// ---------- 主逻辑 ----------
const L = loadLedger();
L.machine.members ??= {};
const allRosterMembers = roster.members.filter((m) => m.hcTerm && m.hcTerm !== '—');
const members = allRosterMembers.filter((m) => !isMemberPaused(root, m));
if (members.length === 0 && allRosterMembers.length > 0) {
  saveLedger(L);
  process.exit(0);
}
const obs = members.map((m) => ({ ...m, g: hcGet(m.hcTerm) }));
const allMemberHcErr = obs.length > 0 && obs.every((o) => o.g.error);
const allNotFoundOnly = allMemberHcErr && obs.every((o) => o.g.notFound === true);
// I-085：终端被删/不存在返回 not_found 不等于 herdr-core 宕机；
// 仅存在非 not_found 通信报错且实测 hc ls --json 不可达时才判 hcCoreDown=true。
const hcCoreDown = allMemberHcErr && !allNotFoundOnly && !hcCoreReachable();
if (hcCoreDown && process.env.WATCHDOG_FORCE_HEAL_ON_ALL_ERR !== '1') {
  L.machine.hcCoreDown = true; // I-078：先置机器级宕机标记再记事件保存，供恢复首 tick 与门户消警判定
  ev(L, 'hc core 不可达', '本次 tick 全员 hc 通信失败，短路跳过自愈与暂停判定；若持续失败查 herdr-core 安装');
  saveLedger(L);
  process.exit(0);
}
// I-078：健康 tick（!hcCoreDown）自动消警——机器级标记仍为 true，或旧账本无标记字段但首条历史事件
// 仍是「hc core 不可达」，即恢复首 tick：置 false 并落「hc core 恢复」事件（server 端 RESOLVED_RE 据此过滤陈年告警行）
if (!hcCoreDown && (L.machine.hcCoreDown === true || String(L.events[0] ?? '').includes('hc core 不可达'))) {
  L.machine.hcCoreDown = false;
  ev(L, 'hc core 恢复', 'herdr-core 通信恢复正常，告警自动解除');
}

const MAX_HEAL_FAILURES = 3;

// —— S3 新生联动：全局阈值 + 逐席 lifecycle 两态预判（接管/停手分支一律置于崩溃自愈之前） ——
const rotateSettings = readRotateSettings();
for (const o of obs) {
  o.labels = o.g.error ? {} : (o.g.labels ?? {});
  o.rotState = isRoleRotating(root, o.role, o.labels);
}
for (const o of obs) {
  const label = o.labels[LIFECYCLE_LABEL] ?? null;
  if (label !== 'rotating' && label !== 'rotating_blocked') continue; // 正常态交给常规自愈与状态机
  const st = (L.machine.members[o.role] ??= { st: 'normal', inquiryAt: null, inquiryStatusMs: null });
  if (label === 'rotating_blocked') {
    st.rotateBlocked = true; // 系统完全停手：跳过常规自愈与重试，维持告警等 human/leader 介入
    continue;
  }
  if (o.rotState === 'rotating_blocked') {
    // 标签尚在 rotating 但已判阻塞（锁 blocked / switching·awaiting_new 死锁）→ 切标签告警收敛
    transitionToRotatingBlocked(o, st, L, rotateBlockedReason(root, o.role, rotateSettings));
    continue;
  }
  takeoverRotating(o, st, L, rotateSettings);
}

function tryHeal(o, L2) {
  const st = (L2.machine.members[o.role] ??= { st: 'normal', inquiryAt: null, inquiryStatusMs: null });
  if ((st.healFailures || 0) >= MAX_HEAL_FAILURES && st.st === 'down') {
    return false;
  }
  const res = healMember(o, {
    root,
    members,
    fullAccess: roster.fullAccess,
    usedCorpses: USED_CORPSES,
    onLog: (evName, detail) => ev(L2, evName, detail),
  });
  if (res.ok) {
    if (res.term) o.hcTerm = res.term; // C041/I-085：复活换壳即同步内存终端名，allDeadUnhealed 与逐席状态机复探不再用旧名误判全员死
    st.st = 'normal'; st.inquiryAt = null; st.falseIdleMtimeMs = null; st.healFailures = 0;
    st.screenHash = null; st.screenChangedAt = null; st.rssWarned = false;
    // I-046：复活成功后、投递唤醒消息前，先等引擎 TUI 真正就绪（idle/done）再发，防唤醒打进未就绪界面被吞。
    // 等待失败（超时/引擎异常/blocked）只记一行事件明细便于排查，不中断流程——唤醒消息照发（宁重发不丢失）。
    // 用 res.term（healMember 实际拉活终端，可能已改名）而非旧 o.hcTerm，避免轮询已删旧终端误报 dead。
    if (process.env.WATCHDOG_NO_SEND !== '1') {
      const ready = waitForEngineReady(res.term || o.hcTerm, o.engine);
      if (!ready.ready) {
        ev(L2, `${o.role} 复活后就绪等待失败`, ready.timedOut
          ? `waitForEngineReady 超时（上限 ${Number(process.env.REVIVE_READY_MAX_MS ?? 15000)}ms）｜status=${ready.status ?? '?'}——仍投递唤醒消息`
          : `引擎未就绪（status=${ready.status ?? '?'}）——仍投递唤醒消息`);
      }
    }
    sendTyped(o.role, ['--type', 'watchdog_revived', '--role', o.role]);
    if (o.role !== 'leader') {
      sendTyped('leader', ['--type', 'watchdog_alert', '--code', 'revived', '--role', o.role]);
    }
    return true;
  }
  if (res.reason === 'paused' || res.reason === 'locked' || res.reason === 'rotating') {
    // rotating：新生席位硬拒止（healMember 防线，正常不应走到——接管分支已前置跳过）
    return false;
  }
  if (res.reason === 'broken') {
    if (st.st !== 'broken') {
      st.st = 'broken';
      ev(L2, `${o.role} 映射断裂`, res.detail);
      sendTyped(o.role === 'leader' ? 'human' : 'leader', ['--type', 'watchdog_alert', '--code', 'broken', '--role', o.role]);
    }
    return false;
  }
  if (res.reason === 'survivor') {
    if (st.st !== 'survivor') {
      st.st = 'survivor';
      ev(L2, `${o.role} 终端死但原生进程幸存`, res.detail);
      sendTyped(o.role === 'leader' ? 'human' : 'leader', ['--type', 'watchdog_alert', '--code', 'survivor', '--role', o.role]);
    }
    return false;
  }
  st.healFailures = (st.healFailures || 0) + 1;
  if (st.st !== 'down') {
    st.st = 'down';
    sendTyped(o.role === 'leader' ? 'human' : 'leader', ['--type', 'watchdog_alert', '--code', 'down', '--role', o.role]);
  }
  return false;
}

const needHeal = obs.filter((o) => !(o.labels ?? {})[LIFECYCLE_LABEL] && needsHeal(o, root));
let healed = 0;
for (const o of needHeal) if (tryHeal(o, L)) healed++;

// 新生两态席（rotating/rotating_blocked）不计入全员死暂停：其死活归 rotate 子系统接管/介入通道
// （D-014 停手铁律；否则新生期 terminal 被移除会误触「项目暂停」噪音告警）
const normalSeats = obs.filter((o) => !(o.labels ?? {})[LIFECYCLE_LABEL]);
const allDeadUnhealed = normalSeats.length > 0 && normalSeats.every((o) => {
  const g = hcGet(o.hcTerm);
  return g.error || g.state !== 'live';
});
if (allDeadUnhealed) {
  if (L.state !== 'paused') {
    L.state = 'paused';
    ev(L, '全员死且自愈全败→项目暂停', '停测停报，恰此一次。人工排查：hc 状态/映射表/磁盘。');
    sendTyped('human', ['--type', 'watchdog_alert', '--code', 'all_paused']);
  }
  saveLedger(L); process.exit(0);
} else if (L.state === 'paused' || L.state === 'stopped') {
  const prev = L.state;
  L.state = 'normal';
  if (prev === 'paused') ev(L, '成员复活→恢复监控', `自愈 ${healed} 席`);
}

// —— normal：逐成员状态机（blocked 告警 / working 超时问询 / 卡死定罪 / I-005 假闲置 / G-012 RSS 监测 / 021 体积警示） ——
for (const o of obs) {
  const g = hcGet(o.hcTerm);
  if (g.error || g.state !== 'live') continue;
  const st = (L.machine.members[o.role] ??= { st: 'normal', inquiryAt: null, inquiryStatusMs: null });
  if (st.st === 'down' || st.st === 'broken' || st.st === 'survivor') {
    st.st = 'normal'; st.healFailures = 0; ev(L, `${o.role} 回到在线`, '');
  }

  // —— S3 新生联动：rotating/rotating_blocked 席不进常规状态机（接管/停手分支已前置处理） ——
  const lifeLabel = (g.labels ?? {})[LIFECYCLE_LABEL] ?? null;
  if (lifeLabel === 'rotating' || lifeLabel === 'rotating_blocked') continue;

  // —— S3 恢复正常态：解除阻塞告警 + 遗留 .inbox/ 队列自动补发（D-014：watchdog 补发任何遗留队列） ——
  if (st.rotateBlocked === true) {
    st.rotateBlocked = false;
    ev(L, `${o.role} 会话新生阻塞告警解除`, 'lifecycle 标签已清，恢复正常监控');
  }
  {
    const f = flushInboxQueue(root, o.role, o.hcTerm, { onLog: () => {} });
    if (f.flushed > 0 || f.corrupt > 0 || f.failed > 0) {
      ev(L, `${o.role} .inbox 遗留队列补发`, `投递 ${f.flushed} 封${f.corrupt ? `，坏信让路 ${f.corrupt}` : ''}${f.failed ? `，失败停冲剩余 ${f.remaining}（下轮续冲）` : '，已清空'}`);
    }
  }

  // —— G-012：进程 RSS 过载告警（不强杀活跃回合） ——
  if (L.params.rssWarnMb > 0) {
    const trackPid = g.fgPid || g.pid;
    const rssMb = trackPid ? readPidRssMb(trackPid) : null;
    if (rssMb !== null && rssMb >= L.params.rssWarnMb) {
      if (st.rssWarned !== true) {
        st.rssWarned = true;
        ev(L, `${o.role} 内存占用偏高（${rssMb} MiB）`, `pid=${trackPid} 超过 rssWarnMb=${L.params.rssWarnMb} MiB 阈值，建议在闲态用 revive.mjs ${o.role} --recycle 重建释放`);
        sendTyped(o.role === 'leader' ? 'human' : 'leader', [
          '--type', 'watchdog_alert', '--code', 'rss_high', '--role', o.role, '--metric', `${rssMb}MiB/${L.params.rssWarnMb}MiB`,
        ]);
      }
    } else if (rssMb !== null && st.rssWarned === true && rssMb < Math.round(L.params.rssWarnMb * 0.85)) {
      st.rssWarned = false;
      ev(L, `${o.role} RSS 告警解除`, `当前 RSS=${rssMb} MiB`);
    }
  }

  // —— S3 全局体积警示（rotate-settings.json；分引擎阈值 + 冷却防刷屏，只警示不强杀不触发新生） ——
  if (rotateSettings.warnEnabled) {
    const nativeId = extractIdFromArgv(o.engine, g.fgArgv)
      ?? (g.labels?.['agent_panel.session_id'] || null)
      ?? (o.nativeId && o.nativeId !== '—' ? o.nativeId : null);
    const storage = measureSessionStorage(o.engine, {
      nativeId,
      cwd: g.cwd || o.home || root,
      fgPid: g.fgPid,
      procRoot: PROC_ROOT,
    });
    const over = storageOverThreshold(o.engine, storage, rotateSettings);
    if (over && (!st.rotateWarnAt || NOW - st.rotateWarnAt >= rotateSettings.warnCooldownMin * MIN)) {
      st.rotateWarnAt = NOW;
      ev(L, `${o.role} 会话体积超阈值`, `${over}（建议本轮告一段落后会话新生；冷却 ${rotateSettings.warnCooldownMin}min）`);
      sendTyped(o.role, ['--type', 'watchdog_alert', '--code', 'rotate_warn', '--role', o.role, '--metric', String(over).slice(0, 64)]);
    }
  }

  const spec = getEngineSpec(o.engine);
  const S = probeMemberStatus(o, g, st, spec);

  if (S.state === 'blocked') {
    const msg = S.msg;
    const isTrust = /trust|信任/i.test(msg) && !/allow|批准|允许/i.test(msg);
    if (isTrust && st.trustTried !== true) {
      st.trustTried = true;
      const seq = spec?.trustKeys ?? [];
      for (const k of seq) hc(['keys', o.hcTerm, k]);
      ev(L, `${o.role} 信任框自动应答`, `msg="${msg.slice(0, 50)}"（白名单只点信任；键序 ${seq.join('+') || '跳过'}）`);
      continue;
    }
    if (st.bl !== true) {
      st.bl = true;
      ev(L, `${o.role} blocked（权限框等人）`, msg);
      sendTyped(o.role === 'leader' ? 'human' : 'leader', [
        '--type', 'watchdog_alert', '--code', 'blocked', '--role', o.role, '--metric', msg.slice(0, 48) || 'blocked',
      ]);
    }
    continue;
  }
  if (S.state !== null && S.state !== 'blocked') {
    if (st.bl === true) ev(L, `${o.role} blocked 告警解除`, `当前状态=${S.state}`);
    st.bl = false;
    st.trustTried = false;
  }

  // S 模式：仅负责崩溃自愈、RSS 过载告警、blocked 权限/信任框处理（告警经账本直达门户横幅），跳过多角色催办与盘面对账
  if (IS_S_MODE) continue;

  const sf = readRoleStatusFile(root, o.role);
  const roleWorkMs = readRoleActivityMs(root, o.role);
  const lastActivityMs = Math.max(sf.mtimeMs || 0, roleWorkMs || 0);
  const inWaitWindow = sf.waitingUntilMs != null && NOW < sf.waitingUntilMs;

  const hcWorkingMs = S.state === 'working' && S.statusMs ? NOW - S.statusMs : null;
  const effectiveWorkingMs = hcWorkingMs === null ? null : Math.max(0, NOW - Math.max(S.statusMs || 0, lastActivityMs));
  const suspiciousWorking = effectiveWorkingMs !== null && effectiveWorkingMs > L.params.workingTimeoutMin * MIN && !inWaitWindow;

  if (S.state === 'working') {
    if (st.falseIdleMtimeMs != null) st.falseIdleMtimeMs = null;
    if (st.st === 'normal' && suspiciousWorking) {
      st.st = 'inquiry';
      st.inquiryAt = NOW;
      st.inquiryStatusMs = S.statusMs;
      st.inquiryActivityMs = lastActivityMs;
      ev(L, `${o.role} working 超时→问询`, `持续 ${Math.round(effectiveWorkingMs / MIN)}min（阈值 ${L.params.workingTimeoutMin}）——死循环/长任务二选一，质询见分晓`);
      sendTyped(o.role, ['--type', 'watchdog_inquiry', '--role', o.role]);
      continue;
    }
  }

  if (st.st === 'inquiry') {
    const activityAdvanced = lastActivityMs > (st.inquiryActivityMs ?? st.inquiryAt ?? 0);
    const responded = S.statusMs !== st.inquiryStatusMs || (S.state !== null && S.state !== 'working') || activityAdvanced;
    if (responded) {
      st.st = 'normal'; st.inquiryAt = null;
      ev(L, `${o.role} 问询后有活动`, activityAdvanced ? '心跳/交付文件已刷新' : '');
    } else {
      if (NOW - st.inquiryAt > L.params.inquiryWindowMin * MIN) {
        st.st = 'stuck';
        ev(L, `${o.role} 判定卡死/死循环`, `问询 ${L.params.inquiryWindowMin}min 窗口内零活动（质询排队消息未被消化）`);
        sendTyped(o.role === 'leader' ? 'human' : 'leader', ['--type', 'watchdog_alert', '--code', 'stuck', '--role', o.role]);
      }
      continue;
    }
  }
  if (st.st === 'stuck') {
    const activityAdvanced = lastActivityMs > (st.inquiryActivityMs ?? st.inquiryAt ?? 0);
    if (S.statusMs !== st.inquiryStatusMs || (S.state !== null && S.state !== 'working') || activityAdvanced) {
      st.st = 'normal'; st.inquiryAt = null; ev(L, `${o.role} 卡死后恢复活动`, '');
    } else {
      continue;
    }
  }

  if (S.state === 'working') continue;

  // —— I-005 / I-019：终端空闲/无任务态，交叉校验心跳文件状态、waiting_until 窗口与交付文件 mtime + 盘面对账 ——
  if (S.state === null || S.state === 'idle' || S.state === 'done') {
    const staleMs = sf.exists ? Math.max(0, NOW - lastActivityMs) : 0;
    const waitExpired = sf.waiting && (
      (sf.waitingUntilMs != null && NOW >= sf.waitingUntilMs && sf.mtimeMs < sf.waitingUntilMs) ||
      (sf.waitingUntilMs == null && staleMs > L.params.suspiciousMin * MIN)
    );
    const effectiveBusy = sf.busy || waitExpired;
    if (sf.exists && effectiveBusy && !inWaitWindow && staleMs > L.params.suspiciousMin * MIN) {
      if (st.falseIdleMtimeMs !== lastActivityMs) {
        st.falseIdleMtimeMs = lastActivityMs;
        const ageMin = Math.round(staleMs / MIN);
        const shown = (sf.label || sf.firstLine).slice(0, 40);
        ev(
          L,
          `${o.role} 疑似假闲置（撞限流/异常退回空闲）`,
          `终端=${S.state ?? 'null'}，但 work/status/${o.role}.md 仍为「${shown}」且已 ${ageMin}min 无活动（阈值 ${L.params.suspiciousMin}min${waitExpired ? (sf.waitingUntilMs != null ? '；已过 waiting_until' : '；等待态无 waiting_until 超期') : ''}）`
        );
        sendTyped(o.role === 'leader' ? 'human' : 'leader', [
          '--type', 'watchdog_alert', '--code', 'false_idle', '--role', o.role, '--metric', `${ageMin}min`,
        ]);
      }
    } else if (st.falseIdleMtimeMs != null) {
      st.falseIdleMtimeMs = null;
      ev(L, `${o.role} 假闲置告警解除`, `status=${sf.exists ? (sf.label || sf.firstLine).slice(0, 30) : '无'} / term=${S.state ?? 'null'}`);
    }
    if (!inWaitWindow) {
      reconcileIdleMailbox(root, o, st, L, lastActivityMs);
    }
  }
}
saveLedger(L);
