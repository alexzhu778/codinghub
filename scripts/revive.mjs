#!/usr/bin/env node
// 会话复活工具（T020 抽离共用模块 + 独立 CLI）——供 agent 或 human 按职位单独/批量复活死会话
//
// 用法：node scripts/revive.mjs <职位|all> [--recycle [--force]] [--project-root <dir>]
// 行为：
//   · 复核目标在 hc 层的存活状态（已正常在线则 no-op 返回 0）
//   · 若死或仅余假活壳：校验原生会话文件 + 防双进程分叉（claude/agy 幸存拒拉）
//   · 对齐 Ovis 官方模型复活：优先壳复用（inTurn 终检 + 标签保留），否则 keep-shell + 打入 resume 行
//   · 依据 roster.fullAccess（默认 true）自动附带全权限参数，并回写变更后的终端名到 roster.md
//   · 新生联动（阶段 021 / D-014）：目标 rotating 新生中一律硬拒止（CLI 退出码 4；仅 watchdog 同壳
//     重试通道可经内部参数 allowRotatingRetry 放行）；rotating_blocked 放行拉活但严禁清除/修改
//     codinghub.lifecycle=rotating_blocked 标签（复活成功后原样回贴）
// 退出码：0=已在线或复活成功 ｜ 2=用法错误 ｜ 3=无项目/无职位 ｜ 4=映射断裂/原生幸存/复活失败/新生中拒止

import { existsSync, mkdirSync, readFileSync, realpathSync, renameSync, rmSync, writeFileSync } from 'node:fs';
import { join, dirname, basename } from 'node:path';
import { homedir } from 'node:os';
import { spawnSync } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { fileURLToPath } from 'node:url';
import { findProjectRoot, isMemberPaused, parseRoster, updateRosterMember, upsertRosterSeatEnv } from './roster.mjs';
import { findPersistedSeatEnv, probeLiveSeatEnv } from './seat-env.mjs';
import { hc, hcGet, resolveFromProcAncestry, stripAnsi } from './hc.mjs';
import { assertNotInSubcli } from './identity.mjs';
import { assertWritableRoot, isTestMode } from './test-guard.mjs';
import {
  applyMailInjectToCommand,
  applyResumeRuntimeToTokens,
  assembleMailChannelInjectSync,
  buildAgyWatchRestartArgs,
  captureOmpConfigSnapshot,
  getEngineSpec,
  hasEnabledSubcliForMember,
  isEngineArgv,
  isPidAlive,
  materializeMailInjectFiles,
  nativeFileExists,
  nativeProcessAlive,
  nativeCwd,
  paneEnvPrefix,
  resolveResumeRuntimeConfig,
  resumeArgv,
  resumeArgvTokens,
  restoreOmpConfigSnapshot,
  wrapPaneLaunchCommand,
} from './engines.mjs';
import { applyHostAccountEnvironment, hasHostAgyFileToken, isRoleRotating, prefixClaudeNoSuggestionCommand, readAgyDefaultHome, rebuildAgyLaunchCommand, resetShellPty, setHcLifecycle, syncRunSessionDisableFlags, wrapClaudeNoSuggestionCommand, wrapShellResetCommand } from './rotate.mjs';
import { clearTerminalDraft } from './pty-lock.mjs';
import { resetSeatNotificationsOnSessionChange } from './mail.mjs';

export { nativeFileExists, nativeProcessAlive, nativeCwd, resumeArgv };

const isIdleShell = (fgArgv) => !isEngineArgv(fgArgv) && /\b(sh|bash|zsh|fish)\b/.test(fgArgv || '');

/**
 * I-233：壳复用候选严格归属判定（纯函数，零 I/O）——只回收本席自有空壳，绝不劫持他人/已撤编席位。
 * 候选：`t.cwd === cwd`、`t.state === 'live'`、不在 otherTerms、不在 usedCorpses、前台为 isIdleShell。
 * 硬拒绝（优先级高于一切匹配）：
 *  ① t.name 非空且既不等于 seat.hcTerm 也不等于 seat.role（例如已撤编 verifier 壳 t16p）；
 *  ② lb['ovis.tab'] 非空且既不等于 seat.role 也不等于 seat.hcTerm；
 *  ③ t.name 为空且 lb['ovis.tab'] / lb['codinghub.role'] 均未命中本席（例如仅带 ovis.workspace 的编外顾问壳 t19g）。
 * 优先顺序：优先级 1（精确原壳：name/address === hcTerm 或 name === role）＞优先级 2（明确标签归属）。
 * getTerminal(address) 返回 { fgArgv, labels }（或 { error }）；返回命中的终端对象（附加 labels），无命中返回 null。
 */
export function selectOwnedCorpseShell(terminals, seat, { cwd = null, otherTerms = new Set(), usedCorpses = new Set(), getTerminal = () => null } = {}) {
  const list = Array.isArray(terminals) ? terminals : [];
  const hcTerm = String(seat?.hcTerm ?? '').trim();
  const role = String(seat?.role ?? '').trim();
  if (!hcTerm && !role) return null;
  const norm = (v) => (typeof v === 'string' ? v.trim() : '');
  const other = otherTerms instanceof Set ? otherTerms : new Set(otherTerms ?? []);
  const used = usedCorpses instanceof Set ? usedCorpses : new Set(usedCorpses ?? []);
  const candidates = [];
  for (const t of list) {
    if (!t || typeof t !== 'object') continue;
    if (t.cwd !== cwd || t.state !== 'live') continue;
    const address = norm(t.address);
    const name = norm(t.name);
    if (other.has(name) || other.has(address)) continue;
    if (used.has(address)) continue;
    let gg;
    try { gg = getTerminal(address || name); } catch { gg = null; }
    // 容错：注入的取终端器未命中时回落到列表自带字段（生产 hcGet 始终返回对象）。
    if (!gg) gg = { fgArgv: t.fgArgv, labels: t.labels };
    if (!gg || gg.error) continue;
    if (!isIdleShell(gg.fgArgv)) continue;
    const labels = gg.labels && typeof gg.labels === 'object'
      ? gg.labels
      : (t.labels && typeof t.labels === 'object' ? t.labels : {});
    const ovisTab = norm(labels['ovis.tab']);
    const codinghubRole = norm(labels['codinghub.role']);
    // 硬拒绝 ①：非本席命名（含已撤编壳/他人角色壳）。
    if (name && name !== hcTerm && name !== role) continue;
    // 硬拒绝 ②：ovis.tab 明确指向其他席位。
    if (ovisTab && ovisTab !== role && ovisTab !== hcTerm) continue;
    // 硬拒绝 ③：匿名壳（且非本席精确 address）且 ovis.tab / codinghub.role 均未命中本席（编外 human 壳等）。
    if (!name && address !== hcTerm && ovisTab !== role && ovisTab !== hcTerm && codinghubRole !== role && codinghubRole !== hcTerm) continue;
    const priority1 = (name !== '' && (name === hcTerm || name === role)) || (address !== '' && address === hcTerm);
    const priority2 = (!name || name === role || name === hcTerm)
      && (ovisTab === role || ovisTab === hcTerm || codinghubRole === role);
    if (!priority1 && !priority2) continue;
    candidates.push({ terminal: t, labels, priority1 });
  }
  const picked = candidates.find((c) => c.priority1) ?? candidates[0];
  if (!picked) return null;
  return { ...picked.terminal, labels: picked.labels };
}

/** G-035：宿主机 agy 钥匙串冷却标记（文件存在即视为上一轮探测到钥匙串锁定）。 */
const AGY_KEYRING_CACHE_REL = join('.gemini', 'antigravity-cli', 'cache', 'antigravity-keyring-unavailable');

/** 默认锁态探测：busctl 查 login collection 的 Locked 属性；任何失败/超时静默返回 'unknown'。 */
function defaultProbeAgyKeyringLocked() {
  try {
    const uid = typeof process.getuid === 'function' ? process.getuid() : null;
    const xdg = String(process.env.XDG_RUNTIME_DIR || '').trim() || (uid != null ? `/run/user/${uid}` : '');
    const rawDbus = String(process.env.DBUS_SESSION_BUS_ADDRESS || '').trim();
    const dbus = rawDbus && rawDbus !== 'disabled:' ? rawDbus : (xdg ? `unix:path=${xdg}/bus` : '');
    const probeEnv = { ...process.env };
    if (xdg) probeEnv.XDG_RUNTIME_DIR = xdg;
    if (dbus) probeEnv.DBUS_SESSION_BUS_ADDRESS = dbus;
    const r = spawnSync('busctl', ['--user', 'get-property', 'org.freedesktop.secrets', '/org/freedesktop/secrets/collection/login', 'org.freedesktop.Secret.Collection', 'Locked'], {
      encoding: 'utf8',
      timeout: 2000,
      stdio: ['ignore', 'pipe', 'pipe'],
      env: probeEnv,
    });
    if (r.error || r.status !== 0) return 'unknown';
    const m = /(?:^|\s)(true|false)\s*$/.exec(String(r.stdout ?? '').trim());
    if (!m) return 'unknown';
    return m[1] === 'true';
  } catch {
    return 'unknown';
  }
}

/**
 * G-035：清理过期 agy 钥匙串冷却缓存（仅当标记存在且明确探测到钥匙串已解锁时删除）。
 * 非文件令牌模式 + cache 标记存在才探测；probeLocked 返回 true（仍锁定）或 'unknown' 时保留文件不误删。
 * 返回 { cleared, reason }（reason: 'no_marker' | 'file_token' | 'locked' | 'unknown' | 'cleared' | 'error'）。
 */
export function maybeClearStaleAgyKeyringCache(hostHome, { probeLocked = null, onLog = null } = {}) {
  const host = String(hostHome ?? '').trim();
  if (!host) return { cleared: false, reason: 'no_host' };
  try {
    if (hasHostAgyFileToken(host)) return { cleared: false, reason: 'file_token' };
    const cacheFile = join(host, AGY_KEYRING_CACHE_REL);
    if (!existsSync(cacheFile)) return { cleared: false, reason: 'no_marker' };
    const probe = typeof probeLocked === 'function' ? probeLocked : defaultProbeAgyKeyringLocked;
    let locked = 'unknown';
    try { locked = probe(); } catch { locked = 'unknown'; }
    if (locked === true) return { cleared: false, reason: 'locked' };
    if (locked !== false) return { cleared: false, reason: 'unknown' };
    rmSync(cacheFile, { force: true });
    try { if (typeof onLog === 'function') onLog('清理过期 agy 钥匙串冷却缓存', cacheFile); } catch { /* 日志失败不阻断复活 */ }
    return { cleared: true, reason: 'cleared' };
  } catch {
    return { cleared: false, reason: 'error' };
  }
}

/**
 * T420 / C258 裁决 2-1：席位换壳/重拉会话成功后重置邮局通知状态，让新拉起的进程能重新收到未读信提醒。
 * 复活沿用同一原生会话（非写交接指令场景），保留 sessionScoped 告警（cancelSessionScoped=false），
 * 仅清早于 beforeMs 的旧通知身份。只在有真实项目根与职位时静默调用；邮局不可用绝不阻断复活。
 */
function resetSeatNotificationsAfterRespawn(root, role, beforeMs = Date.now()) {
  if (!root || !role) return;
  try { resetSeatNotificationsOnSessionChange(root, role, { cancelSessionScoped: false, beforeMs }); } catch { /* 邮局不可用不阻断复活 */ }
}

/** A7（I-114）探测 /proc 根：与 watchdog.mjs 同名注入变量；默认真实 /proc（单测指向伪造目录树零碰宿主会话）。 */
const PROC_ROOT = process.env.WATCHDOG_PROC_ROOT || '/proc';

/** 目标席位当前新生两态（'rotating' | 'rotating_blocked' | null）。root/labels 缺失或判定异常一律 null（保守放行常规自愈）。 */
export function memberLifecycleState(root, role, labels) {
  if (!root || !role) return null;
  try {
    return isRoleRotating(root, role, labels ?? {});
  } catch {
    return null;
  }
}

export { isMemberPaused };

export function shellSingleQuote(s) {
  return `'${String(s ?? '').replace(/'/g, `'\\''`)}'`;
}

/** 阶段 092 R1-1：续接词符 → shell 命令（与 resumeArgv 的 disable 旗标安全引用规则一致）。 */
function formatResumeTokens(tokens) {
  return (Array.isArray(tokens) ? tokens : [])
    .map((t) => {
      const s = String(t ?? '');
      return /^[A-Za-z0-9_.,=:/@-]+$/.test(s) ? s : shellSingleQuote(s);
    })
    .join(' ');
}

/** 阶段 092 R1-1：只读当前终端屏幕文本（hc read --json；失败静默为空）。 */
function readTerminalScreenText(term) {
  if (!term) return '';
  try {
    const rd = hc(['read', '--json', term], 5_000);
    if (!rd || rd.status !== 0) return '';
    let screen = rd.out || '';
    try {
      const j = JSON.parse(screen);
      if (j && typeof j.text === 'string') screen = j.text;
    } catch { /* plain text */ }
    return typeof screen === 'string' ? screen : '';
  } catch {
    return '';
  }
}

/**
 * C601 #1：从 engines 注册表推导某引擎的会话恢复参数形态（sessionArg 优先，
 * 缺失时回退 resumeCmd 模板中 `{id}` 前一 token）——绝不手写硬编码旗标。
 * 返回 { markers, insertTokens(nativeId) }：markers 用于识别 exec 行是否已含
 * 本引擎会话参数（旗标含 `=` 形态、subcommand 词形），insertTokens 为待补词符。
 */
function resumeArgDescriptorForEngine(engine) {
  const spec = getEngineSpec(engine);
  if (!spec) return null;
  const shape = spec.sessionArg ?? null;
  if (shape && typeof shape === 'object') {
    if (shape.kind === 'subcommand') {
      const word = typeof shape.word === 'string' && shape.word.trim() ? shape.word.trim() : 'resume';
      return { markers: [word], insertTokens: (sid) => [word, sid] };
    }
    const flag = typeof shape.flag === 'string' && shape.flag.trim() ? shape.flag.trim() : null;
    if (flag) {
      const markers = [flag, ...(Array.isArray(shape.aliases) ? shape.aliases.filter((a) => typeof a === 'string' && a.trim()).map((a) => a.trim()) : [])];
      return { markers, insertTokens: (sid) => [flag, sid] };
    }
  }
  const tpl = spec.resumeCmd?.standard || spec.resumeCmd?.fullAccess || null;
  if (typeof tpl === 'string' && tpl.trim()) {
    const toks = tpl.trim().split(/\s+/).filter(Boolean);
    const idx = toks.findIndex((t) => t.includes('{id}'));
    if (idx >= 1) {
      const prev = toks[idx - 1];
      if (prev && prev !== '{binary}' && prev !== '{fullAccessFlags}' && !prev.includes('{id}')) {
        if (toks[idx] !== '{id}') {
          // `--flag={id}` 等嵌入形态：整 token 替换即为待补词符，marker 取 `=` 左侧
          const replaced = toks[idx].replace(/\{id\}/g, '{id}');
          const marker = replaced.includes('=') ? replaced.split('=')[0] : prev;
          return { markers: [marker], insertTokens: (sid) => [toks[idx].replace(/\{id\}/g, sid)] };
        }
        return { markers: [prev], insertTokens: (sid) => [prev, sid] };
      }
    }
  }
  return null;
}

/** 极小 shell 词切分（仅用于检测 exec 行既有会话参数；面向单引号风格脚本，与 rotate shellSplit 同口径）。 */
function splitExecLineTokens(line) {
  const out = [];
  let cur = '';
  let q = null;
  let esc = false;
  let has = false;
  for (const ch of String(line ?? '')) {
    if (esc) { cur += ch; esc = false; continue; }
    if (q === "'") { if (ch === "'") q = null; else cur += ch; continue; }
    if (q === '"') { if (ch === '"') q = null; else if (ch === '\\') esc = true; else cur += ch; continue; }
    if (ch === "'" || ch === '"') { q = ch; has = true; continue; }
    if (ch === '\\') { esc = true; has = true; continue; }
    if (/\s/.test(ch)) { if (cur || has) { out.push(cur); cur = ''; has = false; } continue; }
    cur += ch;
    has = true;
  }
  if (cur || has) out.push(cur);
  return out;
}

/** exec 行已含本引擎会话参数？旗标 token 精确或 `flag=value` 形态、subcommand 词出现即视为已含。 */
function execLineHasResumeArg(tokens, descriptor) {
  if (!descriptor?.markers?.length) return false;
  return tokens.some((tok) => descriptor.markers.some((m) => tok === m || tok.startsWith(`${m}=`)));
}

/** 待补词符按 exec 行既有引用风格渲染：单引号风格整行则单引号补入，否则安全词裸写、其余单引号。 */
function formatInsertedResumeTokens(execLine, tokens) {
  if (/^\s*exec\s+['"]/.test(execLine)) return tokens.map((t) => shellSingleQuote(t)).join(' ');
  return formatResumeTokens(tokens);
}

/**
 * C601 #1：确保隔离实例 `run-session.sh` 的 exec 行含本引擎会话恢复参数。
 * - 会话参数形态只来自 engines 注册表（见 resumeArgDescriptorForEngine），不硬编码；
 * - exec 行已含本引擎参数 → 不写盘，脚本字节零改动；
 * - 不含 → 仅在 exec 行末尾补入恢复参数，其余行（export/cd/模型/思考等）逐字不变，
 *   以 0600 临时文件原子 rename 落盘（保持 0600）；
 * - nativeId 为空 / 无 exec 行 / 无模板形态 → 零改动返回。
 * 返回 { ok, changed, reason }，供 resolveIsolatedReviveCommand 与独立单测共用。
 */
export function ensureIsolatedScriptHasResumeArg(scriptPath, engine, nativeId) {
  const targetPath = String(scriptPath ?? '').trim();
  const engineId = String(engine ?? '').trim();
  const sid = String(nativeId ?? '').trim();
  if (!targetPath) return { ok: false, changed: false, reason: 'no_script_path' };
  if (!engineId) return { ok: false, changed: false, reason: 'no_engine' };
  if (!sid) return { ok: true, changed: false, reason: 'no_native_id' };
  const descriptor = resumeArgDescriptorForEngine(engineId);
  if (!descriptor) return { ok: true, changed: false, reason: 'no_session_arg_template' };
  let text;
  try {
    text = readFileSync(targetPath, 'utf8');
  } catch (e) {
    return { ok: false, changed: false, reason: `read_failed:${e?.code || e?.message || 'error'}` };
  }
  const lines = text.split('\n');
  let idx = -1;
  for (let i = lines.length - 1; i >= 0; i--) {
    if (/^\s*exec\s+/.test(lines[i])) { idx = i; break; }
  }
  if (idx < 0) return { ok: true, changed: false, reason: 'no_exec_line' };
  const execLine = lines[idx];
  const tokens = splitExecLineTokens(execLine.replace(/^\s*exec\s+/, '')).filter(Boolean);
  if (execLineHasResumeArg(tokens, descriptor)) {
    return { ok: true, changed: false, reason: 'already_has_resume' };
  }
  const insertText = formatInsertedResumeTokens(execLine, descriptor.insertTokens(sid));
  if (!insertText) return { ok: true, changed: false, reason: 'no_session_arg_template' };
  const hadCR = execLine.endsWith('\r');
  const core = (hadCR ? execLine.slice(0, -1) : execLine).replace(/[ \t]+$/, '');
  lines[idx] = `${core} ${insertText}${hadCR ? '\r' : ''}`;
  const nextText = lines.join('\n');
  if (nextText === text) return { ok: true, changed: false, reason: 'already_has_resume' };
  const tmpPath = `${targetPath}.tmp-${process.pid}-${randomUUID()}`;
  try {
    writeFileSync(tmpPath, nextText, { encoding: 'utf8', mode: 0o600 });
    renameSync(tmpPath, targetPath);
  } catch (e) {
    try { rmSync(tmpPath, { force: true }); } catch { /* 清理失败不掩盖原错误 */ }
    return { ok: false, changed: false, reason: `write_failed:${e?.code || e?.message || 'error'}` };
  }
  return { ok: true, changed: true, reason: 'inserted_resume_arg' };
}

/** C601 #1：resolveIsolatedReviveCommand 命中隔离脚本后的补参钩子（obs 优先、seatEnv 回退；失败不阻断复活）。 */
function patchIsolatedScriptResumeArg(scriptPath, obs, seatEnv = null) {
  const nativeId = String(obs?.nativeId || seatEnv?.nativeId || '').trim();
  const engine = String(obs?.engine || seatEnv?.engine || '').trim();
  if (!nativeId || !engine) return;
  try {
    ensureIsolatedScriptHasResumeArg(scriptPath, engine, nativeId);
  } catch { /* 补参失败不阻断复活主流程（脚本原样仍可启动） */ }
}

/**
 * 识别 agent_panel 换号隔离实例脚本（run-session.sh）：
 * 1) 优先读终端标签 agent_panel.instance_dir -> <dir>/run-session.sh；
 * 2) 兜底从终端 argv / fgArgv 提取 run-session.sh 绝对路径；
 * 3) 阶段 098：以上均无命中且传入持久化 `seatEnv`（引擎与原生会话id 严格匹配）时，
 *    按 `## 席位环境` 记录的实例目录复活，并标 `fromPersistedSeatEnv: true`。
 * 命中时返回 { isolated: true, scriptPath, instanceDir, cmd }，避免崩溃复活串回宿主默认账号。
 */
export function resolveIsolatedReviveCommand(obs, fallbackCmd, seatEnv = null) {
  const labels = obs?.g?.labels ?? {};
  const instDir = typeof labels['agent_panel.instance_dir'] === 'string' ? labels['agent_panel.instance_dir'].trim() : '';
  if (instDir) {
    const scriptPath = join(instDir, 'run-session.sh');
    if (existsSync(scriptPath)) {
      patchIsolatedScriptResumeArg(scriptPath, obs, seatEnv);
      return { isolated: true, scriptPath, instanceDir: instDir, cmd: `bash ${shellSingleQuote(scriptPath)}`, fromPersistedSeatEnv: false };
    }
  }
  const argvHaystack = `${obs?.g?.argv || ''} ${obs?.g?.fgArgv || ''}`;
  const m = /(\/[^\s'"]+run-session\.sh)\b/.exec(argvHaystack);
  if (m && existsSync(m[1])) {
    patchIsolatedScriptResumeArg(m[1], obs, seatEnv);
    return { isolated: true, scriptPath: m[1], instanceDir: dirname(m[1]), cmd: `bash ${shellSingleQuote(m[1])}`, fromPersistedSeatEnv: false };
  }
  if (seatEnv && typeof seatEnv === 'object'
    && seatEnv.engine === obs?.engine && seatEnv.nativeId === obs?.nativeId
    && typeof seatEnv.instanceDir === 'string' && seatEnv.instanceDir.trim()) {
    const dir = seatEnv.instanceDir.trim();
    const scriptPath = join(dir, 'run-session.sh');
    if (existsSync(scriptPath)) {
      patchIsolatedScriptResumeArg(scriptPath, obs, seatEnv);
      return { isolated: true, scriptPath, instanceDir: dir, cmd: `bash ${shellSingleQuote(scriptPath)}`, fromPersistedSeatEnv: true };
    }
  }
  return { isolated: false, scriptPath: null, instanceDir: instDir || null, cmd: fallbackCmd };
}

/** 构造新建壳时需保留的标签参数：除 herdr/ovis 布局标签外，完整保留 agent_panel.* 隔离元信息与
 * codinghub.agy_home（复活鉴权真源）；codinghub.lifecycle 仅从原终端标签（origLabels）继承
 * （新生两态随会话走，壳重建不清除——S3/D-014；壳复用 corpse 的 inherit 不收 lifecycle，防陈旧标签串席）。 */
export function buildPreservedLabelArgs(inherit, origLabels = {}) {
  const merged = {};
  if (inherit && typeof inherit === 'object') {
    for (const k of ['herdr.space', 'herdr.tab', 'ovis.tab', 'ovis.workspace']) {
      if (inherit[k]) merged[k] = inherit[k];
    }
    for (const [k, v] of Object.entries(inherit)) {
      if ((k.startsWith('agent_panel.') || k === 'codinghub.agy_home') && v !== undefined && v !== null && v !== '') merged[k] = String(v);
    }
  }
  if (origLabels && typeof origLabels === 'object') {
    for (const [k, v] of Object.entries(origLabels)) {
      if ((k.startsWith('agent_panel.') || k === 'codinghub.lifecycle' || k === 'codinghub.agy_home') && v !== undefined && v !== null && v !== '') merged[k] = String(v);
    }
  }
  const args = ['--label', 'herdr.seen=0'];
  for (const [k, v] of Object.entries(merged)) {
    args.push('--label', `${k}=${v}`);
  }
  args.push('--label', 'codinghub.keep=1');
  return args;
}

/** 向空闲 shell 发送复活命令：opts.shellPid 有效时先对终端常驻 shell 做 PTY 彻底复位（I-059，
 *  resetShellPty 直写复位序列 + SIGINT 丢弃 readline 脏行；hcGet 失败时 shellPid 为 undefined 自动跳过），
 *  再前置 printf 纯 ASCII 复位前缀（I-053→I-059，取代旧 ctrl+u 清残余草稿），前导空格防污染 ~/.bash_history。
 *  I-090：默认超时放宽为 75_000（大于 herdr-core draft_wait=60s）；复位后按兼容规则清草稿——HC_BIN 测试
 *  夹具（既有单测「唯一 send、零 keys」时序不变式，test-stage021/043/045）下零 hc keys，真实运行才补发
 *  `hc keys <term> ctrl+c` 秒破 60s 草稿锁（与 resetShellPty 的 testHarness 门槛同构；opts.skipKeys 可显式
 *  禁用，opts.deps.hc 可注入清草稿实现）。 */
export function sendShellCommandClean(addr, cmd, timeoutMs = 75_000, opts = {}) {
  if (opts?.shellPid != null) resetShellPty(opts.shellPid);
  const skipKeys = opts?.skipKeys ?? Boolean(process.env.HC_BIN);
  if (!skipKeys) clearTerminalDraft(addr, { mode: 'shell', deps: opts?.deps ?? null });
  return hc(['send', addr, wrapShellResetCommand(` ${String(cmd ?? '').trimStart()}`)], timeoutMs);
}

export function needsHeal(obs, root = null) {
  if (isMemberPaused(root, obs)) return false;
  // 新生中（rotating）席位归 watchdog 新生接管分支专管，常规崩溃自愈一律让路（S3 防误抢拉；
  // rotating_blocked 不在此拒——CLI/人工拉活放行，watchdog 自行停手）
  if (root && obs?.role && obs?.g && !obs.g.error
    && memberLifecycleState(root, obs.role, obs.g.labels) === 'rotating') return false;
  if (obs.g.error || obs.g.state !== 'live') return true;
  if (obs.g.status === null) return !isEngineArgv(obs.g.fgArgv || '');
  return false;
}

/** 原子目录锁（防 watchdog tick 与手动 revive.mjs 并发双拉同一成员；B3-06：staleMs 覆盖慢复活全预算并支持长复活续期）。 */
export function acquireReviveLock(root, role, staleMs = 180_000) {
  if (!root || !role) return { acquired: true, renew: () => {}, release: () => {} };
  const statusDir = existsSync(join(root, 'work', 'status'))
    ? join(root, 'work', 'status')
    : join(root, 'work', 'runtime');
  mkdirSync(statusDir, { recursive: true });
  const lockDir = join(statusDir, `.revive-${role}.lock`);
  const ownerFile = join(lockDir, 'owner.json');
  const writeOwnerAtomic = () => {
    const tmp = join(lockDir, `.owner.json.tmp-${process.pid}-${Date.now()}-${Math.random().toString(16).slice(2)}`);
    writeFileSync(tmp, JSON.stringify({ pid: process.pid, ts: Date.now() }), 'utf8');
    renameSync(tmp, ownerFile);
  };
  const tryCreate = () => {
    try {
      mkdirSync(lockDir);
      writeOwnerAtomic();
      return true;
    } catch (e) {
      if (e?.code !== 'EEXIST') return false;
      return false;
    }
  };
  if (!tryCreate()) {
    try {
      const owner = JSON.parse(readFileSync(ownerFile, 'utf8'));
      const alive = owner?.pid && isPidAlive(owner.pid);
      const fresh = owner?.ts && (Date.now() - Number(owner.ts) < staleMs);
      if (alive && fresh && Number(owner.pid) !== process.pid) {
        return { acquired: false, holderPid: owner.pid };
      }
    } catch { /* 坏锁或过期锁，清理重抢 */ }
    try { rmSync(lockDir, { recursive: true, force: true }); } catch { /* ignore */ }
    if (!tryCreate()) return { acquired: false, holderPid: null };
  }
  return {
    acquired: true,
    renew: () => {
      try {
        const cur = JSON.parse(readFileSync(ownerFile, 'utf8'));
        if (Number(cur?.pid) === process.pid) writeOwnerAtomic();
      } catch { /* ignore */ }
    },
    release: () => {
      try { rmSync(lockDir, { recursive: true, force: true }); } catch { /* ignore */ }
    },
  };
}

/** 映射变更时原子回写 roster.md 的「hc终端」列（updateRosterMember 薄包装，同步更新 subcli 父级终端）。 */
export function updateRosterHcTerm(root, role, oldTerm, newTerm, onLog = () => {}) {
  try {
    const res = updateRosterMember(root, role, { hcTerm: newTerm });
    if (!res.ok) {
      if (!res.matched && res.error && res.error.includes('未找到非注释')) {
        onLog(`${role} roster 回写未命中`, `未找到非注释 ${role} 行`);
      } else {
        onLog(`${role} roster 回写失败`, res.error || '回写失败');
      }
      return;
    }
    onLog(`${role} roster 映射回写`, `hcTerm ${oldTerm} → ${newTerm}`);
  } catch (e) { onLog(`${role} roster 回写失败`, e.message); }
}

/** 轮询确认 resume 命令打入后引擎进程已拉起且未报命令缺失/秒退回 shell。
 *  A7（I-114）：nativeProcessAlive 探测补齐与 healMember 一致的参数（claudeConfigDir / agyHome / home /
 *  procRoot）——隔离实例与副号标签场景下不再漏判活进程。 */
function verifyEngineStartup(term, o, { claudeConfigDir = null, agyHome = null, home = null, procRoot = null } = {}) {
  const maxPolls = Number(process.env.REVIVE_STARTUP_POLLS ?? 6);
  const pollWaitMs = Number(process.env.REVIVE_STARTUP_POLL_MS ?? 250);
  for (let i = 0; i < maxPolls; i++) {
    const g = hcGet(term);
    if (g.error || g.state !== 'live') {
      return { ok: false, detail: `终端 ${term} 在拉起期间退出（${g.error || g.state}）` };
    }
    if (g.status !== null || isEngineArgv(g.fgArgv || '')
      || nativeProcessAlive(o.engine, o.nativeId, { claudeConfigDir: claudeConfigDir ?? undefined, agyHome: agyHome ?? undefined, home: home ?? undefined, procRoot: procRoot ?? PROC_ROOT })) {
      return { ok: true };
    }
    if (pollWaitMs > 0) Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, pollWaitMs);
  }
  const gFinal = hcGet(term);
  if (gFinal.error || gFinal.state !== 'live') {
    return { ok: false, detail: `终端 ${term} 已失联（${gFinal.error || gFinal.state}）` };
  }
  if (isIdleShell(gFinal.fgArgv || '')) {
    const rd = hc(['read', '--json', term], 5_000);
    let screen = rd.out || '';
    try {
      const j = JSON.parse(screen);
      if (j && typeof j.text === 'string') screen = j.text;
    } catch { /* plain text */ }
    const clean = stripAnsi(screen).trim();
    if (/command not found|未找到命令|No such file or directory|session.*not found|invalid.*session|permission denied/i.test(clean) || process.env.REVIVE_REQUIRE_ENGINE_FG === '1') {
      return { ok: false, detail: `resume 命令执行失败并退回空闲 shell（${clean.split('\n').slice(-2).join(' ').slice(0, 80)}）` };
    }
  }
  return { ok: true };
}

/** I-046（T130）：复活后等待引擎 TUI 真正就绪再发唤醒消息。
 * 非 herdrNative 引擎（customShell 等，无 hc 状态机）→ { ready:true, skipped:true }；
 * herdrNative（按 engines.json kind 动态判定，阶段 042 起自动涵盖 kimi）轮询 getFn(term)（默认 hcGet）：status 兼容字符串与 {state} 对象两种形态，
 * 归一化后见 idle/done → 再等 settle → { ready:true, status }；见 error / state!=='live' / blocked →
 * 立即 { ready:false, status: status || 'dead' }（不白等）；到上限 → { ready:false, timedOut:true }。
 * 上限/间隔/settle：opts.maxMs/pollMs/settleMs 可覆盖，缺省读 REVIVE_READY_MAX_MS/REVIVE_READY_POLL_MS/
 * REVIVE_READY_SETTLE_MS 环境变量（默认 15000/400/500）。getFn/sleepFn 可注入（纯单测不碰真实 hc）；
 * 同步实现（Atomics.wait 睡眠），供 watchdog 同步 tryHeal 流程调用。 */
export function waitForEngineReady(term, engine, opts = {}) {
  if (getEngineSpec(engine)?.kind !== 'herdrNative') return { ready: true, skipped: true };
  const getFn = opts.getFn ?? hcGet;
  const sleepFn = opts.sleepFn
    ?? ((ms) => { if (ms > 0) Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms); });
  const maxMs = Number(opts.maxMs ?? process.env.REVIVE_READY_MAX_MS ?? 15_000);
  const pollMs = Number(opts.pollMs ?? process.env.REVIVE_READY_POLL_MS ?? 400);
  const settleMs = Number(opts.settleMs ?? process.env.REVIVE_READY_SETTLE_MS ?? 500);
  const startedAt = Date.now();
  for (;;) {
    const g = getFn(term) ?? {};
    const raw = g.status;
    const status = typeof raw === 'string'
      ? raw
      : (raw && typeof raw === 'object' ? raw.state ?? null : null);
    if (g.error || g.state !== 'live' || status === 'blocked') {
      return { ready: false, status: status || 'dead' };
    }
    if (status === 'idle' || status === 'done') {
      if (settleMs > 0) sleepFn(settleMs);
      return { ready: true, status };
    }
    if (Date.now() - startedAt >= maxMs) return { ready: false, timedOut: true };
    if (pollMs > 0) sleepFn(pollMs);
  }
}

/**
 * 阶段 098：解析当前成员持久化的 `## 席位环境`（严格校验 engine + nativeId，防旧账串号）。
 * 优先 ctx.seatEnvs（watchdog/rotate 透传），否则读 roster.md；任何异常一律 null。
 */
function resolvePersistedSeatEnv(o, ctx) {
  try {
    const name = o?.name || o?.role;
    if (!name) return null;
    const seatEnvs = Array.isArray(ctx?.seatEnvs)
      ? ctx.seatEnvs
      : (ctx?.root ? parseRoster(ctx.root)?.seatEnvs : null);
    if (!Array.isArray(seatEnvs)) return null;
    return findPersistedSeatEnv({ seatEnvs }, name, { engine: o.engine, nativeId: o.nativeId });
  } catch {
    return null;
  }
}

/** 席位环境刷新是否启用：真实非 mock 环境，或调用方显式 ctx.seatEnvSync === true（测试/嵌入）。 */
function seatEnvRefreshEnabled(ctx) {
  if (ctx?.seatEnvSync === true || ctx?.deps?.seatEnvSync === true) return true;
  if (ctx?.seatEnvSync === false || ctx?.deps?.seatEnvSync === false) return false;
  return !process.env.HC_BIN && !isTestMode();
}

/** 复活/回收成功后尽力刷新 `## 席位环境`（任何异常静默降级，绝不阻断复活）。 */
function refreshSeatEnvAfterRespawn(root, role, { engine, nativeId, term, persistedSeatEnv, ctx, onLog = () => {} } = {}) {
  try {
    if (!seatEnvRefreshEnabled(ctx) || !root || !role || !engine) return null;
    const homeDir = ctx?.homeDir || homedir();
    const getFn = typeof ctx?.deps?.hcGet === 'function' ? ctx.deps.hcGet : hcGet;
    let info = null;
    try {
      info = term ? getFn(term) : null;
    } catch {
      info = null;
    }
    let entry = probeLiveSeatEnv(
      { name: role, engine, nativeId },
      info,
      { homeDir, procRoot: PROC_ROOT, readProcEnvVar: ctx?.deps?.readProcEnvVar },
    );
    if (entry && !entry.accountHome && !entry.instanceDir && persistedSeatEnv) {
      // 实测不到目录（/proc 不可读/标签缺失）时保留既有有效记录，绝不误抹。
      entry = { ...entry, accountHome: persistedSeatEnv.accountHome ?? null, instanceDir: persistedSeatEnv.instanceDir ?? null };
    }
    if (!entry && persistedSeatEnv) {
      entry = {
        name: role,
        engine,
        nativeId,
        accountHome: persistedSeatEnv.accountHome ?? null,
        instanceDir: persistedSeatEnv.instanceDir ?? null,
      };
    }
    if (!entry) return null;
    const res = upsertRosterSeatEnv(root, [entry], { homeDir });
    if (res?.changed) onLog(`${role} 席位环境回写`, `${res.count} 条（${engine}）`);
    return res;
  } catch (e) {
    try { onLog(`${role} 席位环境刷新失败`, String(e?.message ?? e).slice(0, 160)); } catch { /* 日志失败不阻断 */ }
    return null;
  }
}

/**
 * 对单个 roster 成员执行安全自愈复活。
 * 返回：{ ok, reason: 'healed_reuse'|'healed_new'|'broken'|'survivor'|'down'|'bad_engine'|'rotating', detail }
 * ctx.allowRotatingRetry（内部参数，CLI 不暴露）：watchdog 新生接管分支同壳重试专用放行；
 *   rotating 态无此参数一律硬拒止（D-014：正常新生期间包括 leader 在内严禁打断）；
 *   rotating_blocked 态放行拉活老进程，且复活成功后原样回贴 codinghub.lifecycle=rotating_blocked
 *   （严禁清除或修改，交 human/leader 决策下一步）。
 */
export function healMember(o, ctx) {
  assertWritableRoot(ctx?.root, 'revive');
  const { root, members, fullAccess = true, usedCorpses = new Set(), onLog = () => {}, ignoreHold = false, skipLock = false, allowRotatingRetry = false } = ctx;
  if (!ignoreHold && isMemberPaused(root, o)) {
    return { ok: false, reason: 'paused', detail: `成员 ${o.role} 处于暂停监控态（roster ⏸ 或 work/status/${o.role}.hold）` };
  }
  const lifecycleBefore = memberLifecycleState(root, o.role, o.g?.labels);
  if (lifecycleBefore === 'rotating' && allowRotatingRetry !== true) {
    return { ok: false, reason: 'rotating', detail: '当前处于 rotating 新生中，禁止重启/复活（待新会话 --complete 解标，或按 D-014 分级介入规则处理）' };
  }
  // rotating_blocked 放行 / allowRotatingRetry 放行：复活成功后必须原样保住 lifecycle 标签（壳复用与新建壳两条路都覆盖）
  const keepLifecycle = lifecycleBefore === 'rotating_blocked'
    || (lifecycleBefore === 'rotating' && allowRotatingRetry === true);
  const assertLifecycle = (term) => {
    if (keepLifecycle && term) setHcLifecycle(term, lifecycleBefore);
  };
  const lock = skipLock ? { acquired: true, renew: () => {}, release: () => {} } : acquireReviveLock(root, o.role);
  if (!lock.acquired) {
    return { ok: false, reason: 'locked', detail: `另一进程（pid=${lock.holderPid ?? '?'}）正在复活 ${o.role}，跳过并发重拉` };
  }
  let ompSnapshot = null;
  let ompGuardEnabled = false;
  let ompGuardPath = null;
  let ompHome = null;
  const restoreOmpGuard = () => {
    if (!ompSnapshot) return;
    const snapshot = ompSnapshot;
    ompSnapshot = null;
    try {
      const restore = typeof ctx?.deps?.restoreOmpConfigSnapshot === 'function'
        ? ctx.deps.restoreOmpConfigSnapshot
        : restoreOmpConfigSnapshot;
      const res = restore(snapshot);
      if (res && res.ok === false) onLog(`${o.role} omp config.yml 还原失败`, String(res.error ?? res.reason ?? 'unknown').slice(0, 160));
      else if (res?.changed) onLog(`${o.role} omp config.yml 已还原`, '用户默认模型未被 --model 改写');
    } catch (err) {
      onLog(`${o.role} omp config.yml 还原失败`, String(err?.message ?? err).slice(0, 160));
    }
  };
  try {
  const persistedSeatEnv = resolvePersistedSeatEnv(o, ctx);
  let effectiveRoster = ctx.roster ?? null;
  if (!effectiveRoster && Array.isArray(ctx.subclis)) {
    effectiveRoster = { members, subclis: ctx.subclis };
  } else if (!effectiveRoster && root && existsSync(join(root, 'ledger', 'roster.md'))) {
    try { effectiveRoster = parseRoster(root); } catch { effectiveRoster = null; }
  }
  const disableNative = hasEnabledSubcliForMember(effectiveRoster, o.name || o.role);
  const baseTokens = resumeArgvTokens(o.engine, o.nativeId, fullAccess, { disableNativeSubagents: disableNative });
  const rawBaseArgv = resumeArgv(o.engine, o.nativeId, fullAccess, { disableNativeSubagents: disableNative });
  const iso = resolveIsolatedReviveCommand(o, rawBaseArgv, persistedSeatEnv);
  const claudeIsoDir = iso.instanceDir && existsSync(join(iso.instanceDir, 'claude'))
    ? join(iso.instanceDir, 'claude')
    : (iso.instanceDir || null);
  // A7（I-114）：agy 探测候选 HOME 含 codinghub.agy_home 标签与 roster 主目录（跨候选 HOME 展开后再 realpath 比较）。
  // 阶段 098：标签为空时回落 `## 席位环境` 持久化的账号目录（仅非隔离 agy；严格匹配 engine + nativeId）。
  const agyHomeLabel = (o.g?.labels?.['codinghub.agy_home'] ?? null)
    || ((o.engine === 'agy' && !iso.isolated) ? (persistedSeatEnv?.accountHome ?? null) : null);
  const agyHomeProbe = agyHomeLabel ?? undefined;
  const homeProbe = o.home ?? undefined;
  // 阶段 098：恢复出的鉴权/隔离标签（新建壳并入保留标签；壳复用成功时经 hc label 回写）。
  const restoredSeatLabels = {};
  if (agyHomeLabel) restoredSeatLabels['codinghub.agy_home'] = agyHomeLabel;
  if (iso.isolated && iso.instanceDir) restoredSeatLabels['agent_panel.instance_dir'] = iso.instanceDir;
  if (!iso.isolated && !nativeFileExists(o.engine, o.nativeId, { claudeConfigDir: claudeIsoDir, agyHome: agyHomeProbe, home: homeProbe, procRoot: PROC_ROOT })) {
    const detail = `roster 原生id ${String(o.nativeId).slice(0, 8)}… 在盘上找不到（不入职重绑即不恢复）`;
    return { ok: false, reason: 'broken', detail };
  }
  if (nativeProcessAlive(o.engine, o.nativeId, { claudeConfigDir: claudeIsoDir, agyHome: agyHomeProbe, home: homeProbe, procRoot: PROC_ROOT })) {
    const detail = '不自动重拉（防双进程分叉）——人工收编（initializer 入职）或杀后由下个 tick 复活';
    return { ok: false, reason: 'survivor', detail };
  }
  if (iso.isolated && iso.scriptPath) {
    const syncRes = syncRunSessionDisableFlags(o.engine, iso.scriptPath, disableNative);
    if (!syncRes.ok) onLog(`${o.role} 隔离脚本同步硬关参数失败`, syncRes.reason || '未知错误');
  }
  const cwd = o.home || nativeCwd(o.engine, o.nativeId) || root || homedir();
  // 阶段 092 R1-1：非隔离续接前用与重生相同的读取器取当前模型/档位（读屏 → rollout/transcript → 配置）；
  // recycleMember 预先探测的结果随 o.resumeRuntime 透传（旧进程已死时仍保住 fgArgv/fgPid/屏幕）。
  let runtimeRes = o.resumeRuntime ?? ctx?.resumeRuntime ?? null;
  if (!iso.isolated && !runtimeRes) {
    let screenText = '';
    if (o.g && !o.g.error && o.g.state === 'live') screenText = readTerminalScreenText(o.hcTerm);
    runtimeRes = resolveResumeRuntimeConfig(o.engine, {
      nativeId: o.nativeId,
      fgArgv: o.g?.fgArgv,
      fgPid: o.g?.fgPid,
      termPid: o.g?.pid,
      cwd,
      home: agyHomeProbe || homeProbe || undefined,
      configDir: claudeIsoDir,
      screenText,
      procRoot: PROC_ROOT,
    });
  }
  if (!iso.isolated && runtimeRes) {
    if (Array.isArray(runtimeRes.extraArgs) && runtimeRes.extraArgs.length > 0) {
      if (Array.isArray(baseTokens) && baseTokens.length > 0) {
        iso.cmd = formatResumeTokens(applyResumeRuntimeToTokens(o.engine, baseTokens, runtimeRes));
      }
      onLog(`${o.role} 续接保留模型/档位`, `${o.engine} ${runtimeRes.extraArgs.join(' ')}`);
    } else {
      onLog(`${o.role} 续接未追加模型/档位（按原样）`, runtimeRes.reason || 'unreadable');
    }
  }
  // 092 S5（AT8 / C239）：omp 的 --model 会回写 config.yml；与 rotate 同策略，启动前快照、拉起后还原。
  // 仅真实宿主运行（非 HC_BIN 测试夹具/注入 hc）或显式可测试开关时启用。
  if (!iso.isolated && runtimeRes?.preserveConfigYml) {
    const testableGuard = ctx?.ompConfigGuard === true
      || ctx?.deps?.ompConfigGuard === true
      || typeof ctx?.deps?.captureOmpConfigSnapshot === 'function';
    ompGuardEnabled = Boolean((!process.env.HC_BIN && !ctx?.hc) || testableGuard);
    ompGuardPath = runtimeRes.ompConfigPath ?? null;
    ompHome = agyHomeProbe || homeProbe || undefined;
  }
  const captureOmpGuard = () => {
    lock.renew?.();
    if (!ompGuardEnabled || ompSnapshot) return;
    try {
      const capture = typeof ctx?.deps?.captureOmpConfigSnapshot === 'function'
        ? ctx.deps.captureOmpConfigSnapshot
        : captureOmpConfigSnapshot;
      ompSnapshot = capture({ configPath: ompGuardPath, home: ompHome });
      if (ompSnapshot?.error) {
        onLog(`${o.role} omp config.yml 快照失败（降级继续）`, String(ompSnapshot.error).slice(0, 160));
      }
    } catch (err) {
      ompSnapshot = null;
      onLog(`${o.role} omp config.yml 快照失败（降级继续）`, String(err?.message ?? err).slice(0, 160));
    }
  };
  if (!iso.isolated && o.engine === 'codex' && iso.cmd) {
    iso.cmd = wrapPaneLaunchCommand(o.engine, iso.cmd);
  }
  let argv2 = iso.cmd;
  if (!argv2) return { ok: false, reason: 'bad_engine', detail: `不支持的引擎: ${o.engine}` };
  // G-035：宿主机原生 agy（钥匙串模式）拉起前清理过期的钥匙串冷却标记；副号标签/指针一律不触发。
  if (o.engine === 'agy' && !iso.isolated) {
    const hostHome = String(process.env.HOME || '').trim() || homedir();
    const sameHostDir = (p) => {
      if (!p) return false;
      try { return realpathSync(p) === realpathSync(hostHome); } catch { return p === hostHome; }
    };
    let useHostDefault = !agyHomeLabel || sameHostDir(agyHomeLabel);
    if (!agyHomeLabel) {
      try {
        const pointer = readAgyDefaultHome({ hostHome });
        if (pointer && !sameHostDir(pointer)) useHostDefault = false;
      } catch { /* 指针不可读按宿主默认处理 */ }
    }
    if (useHostDefault) {
      maybeClearStaleAgyKeyringCache(hostHome, { probeLocked: ctx?.deps?.probeKeyringLocked, onLog });
    }
  }
  // 079 S7 / C077 / A6：claude 复活关闭提示建议；agy 无实例脚本按 codinghub.agy_home 标签重建鉴权环境。
  // 隔离脚本路径（bash '<run-session.sh>'）：claude 仅前置赋值前缀（脚本与 exec 行零触碰，D-014）。
  // I-216：非隔离宿主启动时不赌旧壳 PATH 顺序——agy 无标签按默认账号指针显式拉起（指针缺失/指向宿主时
  // shim PATH 置顶）；claude/codex/kimi/grok 同样在 shims 目录存在时把 shims 前置到 PATH 首位。
  // 阶段 098：agyHomeLabel 已在上方按标签 → 持久化账号目录回落解析（非隔离 agy）。
  if (o.engine === 'claude') {
    argv2 = iso.isolated ? prefixClaudeNoSuggestionCommand(argv2) : wrapClaudeNoSuggestionCommand(argv2);
    if (!iso.isolated) argv2 = applyHostAccountEnvironment(argv2, o.engine);
  } else if (o.engine === 'agy' && !iso.isolated) {
    argv2 = agyHomeLabel
      ? rebuildAgyLaunchCommand(argv2, agyHomeLabel)
      : applyHostAccountEnvironment(argv2, 'agy');
  } else if (!iso.isolated) {
    argv2 = applyHostAccountEnvironment(argv2, o.engine);
  }
  const paneEnv = paneEnvPrefix(o.engine);
  if (paneEnv) {
    argv2 = `${paneEnv} ${argv2}`;
  }
  // 092 S8：非隔离宿主启动统一注入邮局通道（隔离脚本 / 测试假 HC_BIN / 注入假 ctx.hc 的单测一律跳过；
  // ctx.mailInject 显式传入时直接采用）。任何注入失败只降级记录，绝不阻断复活流程。
  let mailInject = ctx?.mailInject !== undefined ? ctx.mailInject : null;
  if (ctx?.mailInject === undefined && !iso.isolated && !process.env.HC_BIN && ctx?.enableMailInject !== false && !ctx?.hc) {
    try {
      mailInject = assembleMailChannelInjectSync(o.engine, 'revive', { seatKey: o.role, projectRoot: root, cwd });
    } catch (err) {
      onLog(`${o.role} 邮局通道注入失败（降级继续）`, String(err?.message ?? err).slice(0, 200));
      mailInject = null;
    }
  }
  if (mailInject) {
    try {
      const written = materializeMailInjectFiles(mailInject.files, cwd);
      if (written.length > 0) onLog(`${o.role} 邮局注入文件落盘`, `${written.length} 个：${written.join(', ')}`);
      argv2 = applyMailInjectToCommand(argv2, mailInject);
    } catch (err) {
      onLog(`${o.role} 邮局通道注入失败（降级继续）`, String(err?.message ?? err).slice(0, 200));
    }
  }
  // 094 S5（I-224）：agy 重启/复活时把一次幂等守望布防作为交互首句随续接命令下发，
  // 无需来信即可完成首次布防；仅项目内席位触发，隔离脚本与无邮局注入路径零变化。
  if (!iso.isolated && o.engine === 'agy') {
    const watchRestartArgs = buildAgyWatchRestartArgs(mailInject);
    if (watchRestartArgs.length > 0) {
      const watchRestartTail = formatResumeTokens(watchRestartArgs);
      if (watchRestartTail) argv2 = `${argv2} ${watchRestartTail}`;
    }
  }

  // 源0：roster 的 space 列；源1：死记录标签
  let inherit = o.space
    ? { 'herdr.space': o.space, 'ovis.workspace': basename(root), 'herdr.tab': `ovis-${randomUUID()}`, 'ovis.tab': o.role }
    : (o.g.labels && (o.g.labels['ovis.workspace'] || o.g.labels['ovis.tab'])) ? { ...o.g.labels } : null;

  // 壳扫描（严格归属：同主目录 + live + 空闲 shell + 本席自有命名/标签；绝不劫持他人或编外壳）
  let corpseAddr = null;
  let corpseName = null;
  let corpseLabels = null;
  {
    const otherTerms = new Set(members.filter((m2) => m2.role !== o.role).map((m2) => m2.hcTerm));
    const ls2 = hc(['ls', '--all']);
    try {
      const terminals = JSON.parse(ls2.out || '{"terminals":[]}').terminals ?? [];
      const picked = selectOwnedCorpseShell(terminals, { role: o.role, hcTerm: o.hcTerm }, {
        cwd,
        otherTerms,
        usedCorpses,
        getTerminal: (addr) => hcGet(addr),
      });
      if (picked) {
        corpseAddr = picked.address;
        corpseName = picked.name || null;
        corpseLabels = picked.labels && Object.keys(picked.labels).length > 0 ? picked.labels : null;
      }
    } catch { /* 扫描失败不阻塞复活 */ }
  }
  if (!inherit && corpseLabels) inherit = corpseLabels;

  // 源3：同主目录其他活终端抄 space
  if (!inherit) {
    const ls3 = hc(['ls']);
    try {
      for (const t of JSON.parse(ls3.out || '{"terminals":[]}').terminals ?? []) {
        if (t.cwd !== cwd) continue;
        const gg = hcGet(t.address);
        const lb = gg.labels ?? {};
        if (lb['herdr.space']) {
          inherit = {
            'herdr.space': lb['herdr.space'],
            'ovis.workspace': lb['ovis.workspace'] ?? basename(root),
            'herdr.tab': `ovis-${randomUUID()}`,
            'ovis.tab': o.role,
          };
          break;
        }
      }
    } catch { /* 兜底失败不阻塞 */ }
  }

  // 壳复用优先（inTurn 终检防同 tick 竞态）
  if (corpseAddr) {
    usedCorpses.add(corpseAddr);
    const g3 = hcGet(corpseAddr);
    const stillShell = !g3.error && isIdleShell(g3.fgArgv);
    if (!stillShell) {
      onLog(`${o.role} 壳复用放弃`, `${corpseAddr} 前台已非空闲 shell（${String(g3.fgArgv).slice(0, 30)}）——转造新`);
    } else {
      captureOmpGuard();
      const s2 = sendShellCommandClean(corpseAddr, argv2, undefined, { shellPid: g3.pid }); // 壳复用：传终端常驻 shell pid（hcGet 失败时 undefined → resetShellPty 内 guard 跳过）；超时走 I-090 新默认 75s
      if (s2.status === 0) {
        const specReuse = getEngineSpec(o.engine);
        if (specReuse?.postResumeKeys?.keys?.length) {
          if (specReuse.postResumeKeys.waitMs > 0) {
            Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, specReuse.postResumeKeys.waitMs);
          }
          for (const k of specReuse.postResumeKeys.keys) hc(['keys', corpseAddr, k]);
        }
        const checkReuse = verifyEngineStartup(corpseAddr, o, { claudeConfigDir: claudeIsoDir, agyHome: agyHomeProbe, home: homeProbe, procRoot: PROC_ROOT });
        restoreOmpGuard();
        if (checkReuse.ok) {
          onLog(`${o.role} 壳复用复活`, `hc send → ${corpseAddr}：${argv2.slice(0, 60)}`);
          const actualTerm = corpseName || corpseAddr;
          if (actualTerm !== o.hcTerm) updateRosterHcTerm(root, o.role, o.hcTerm, actualTerm, onLog);
          assertLifecycle(actualTerm); // 壳复用路：复活席非原终端，补贴 lifecycle 保两态不丢
          // 阶段 098：壳复用分支成功时回写恢复出的鉴权/隔离标签（只写实际有值的项）。
          if (Object.keys(restoredSeatLabels).length > 0) {
            try {
              hc(['label', actualTerm, ...Object.entries(restoredSeatLabels).map(([k, v]) => `${k}=${v}`)], 15_000);
            } catch { /* 标签回写失败不阻断复活 */ }
          }
          resetSeatNotificationsAfterRespawn(root, o.role);
          refreshSeatEnvAfterRespawn(root, o.role, { engine: o.engine, nativeId: o.nativeId, term: actualTerm, persistedSeatEnv, ctx, onLog });
          return { ok: true, reason: 'healed_reuse', detail: `${corpseAddr} (${actualTerm})`, term: actualTerm };
        }
        onLog(`${o.role} 壳复用拉起失败`, checkReuse.detail);
      }
      hc(['kill', corpseAddr]);
      hc(['rm', corpseAddr]);
    }
  }

  // 官方模型兜底：keep shell + 等就绪 + 打入 resume 行（完整保留 herdr/ovis、agent_panel.* 与 codinghub.agy_home 标签）
  const labelArgs = buildPreservedLabelArgs(inherit, { ...(o.g?.labels ?? {}), ...restoredSeatLabels });

  if (!o.g.error) {
    hc(['kill', o.hcTerm]);
    hc(['rm', o.hcTerm]);
  }

  let newName = /^[a-z][a-z0-9_.-]{0,31}$/i.test(o.role) ? o.role : o.hcTerm;
  let r = hc(['run', '--bg', '--name', newName, '--cwd', cwd, '--keep', ...labelArgs, 'bash'], 60_000);
  if (r.status !== 0 && /name_taken/.test(`${r.out}${r.err}`)) {
    const slug = (basename(root).replace(/[^a-zA-Z0-9_.-]/g, '') || 'proj').slice(0, 24);
    newName = `${slug}-${newName}`.slice(0, 32);
    r = hc(['run', '--bg', '--name', newName, '--cwd', cwd, '--keep', ...labelArgs, 'bash'], 60_000);
  }
  let ok = r.status === 0;
  let addr = null;
  try { addr = JSON.parse(r.out || '{}')?.address ?? null; } catch { /* 按名寻址 */ }
  if (ok && addr) usedCorpses.add(addr);
  if (ok) {
    let g2 = null; // 循环外保留末次 get：send 前经 resetShellPty 对新壳常驻 shell 复位（I-059；get 失败时 pid undefined → 跳过）
    for (let i = 0; i < 12; i++) {
      g2 = hcGet(addr ?? newName);
      if (!g2.error && /\b(sh|bash)\b/.test(g2.fgArgv || '')) break;
      Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 400);
    }
    captureOmpGuard();
    const s3 = sendShellCommandClean(addr ?? newName, argv2, undefined, { shellPid: g2?.pid }); // I-090：超时走新默认 75s
    ok = s3.status === 0;
    if (!ok) onLog(`${o.role} 打行失败`, `send → ${addr ?? newName} ｜ err: ${String(s3.err || s3.out).slice(0, 100)}`);
  }
  const spec = getEngineSpec(o.engine);
  if (ok && spec?.postResumeKeys?.keys?.length) {
    if (spec.postResumeKeys.waitMs > 0) {
      Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, spec.postResumeKeys.waitMs);
    }
    for (const k of spec.postResumeKeys.keys) hc(['keys', addr ?? newName, k]);
  }
  let startupErr = '';
  if (ok) {
    const chk = verifyEngineStartup(addr ?? newName, o, { claudeConfigDir: claudeIsoDir, agyHome: agyHomeProbe, home: homeProbe, procRoot: PROC_ROOT });
    restoreOmpGuard();
    if (!chk.ok) {
      ok = false;
      startupErr = chk.detail;
    }
  }
  const detail = `shell ${addr ?? newName} + ${argv2.slice(0, 60)}${ok ? '' : ` ｜ err: ${startupErr || String(r.err || r.out).slice(0, 120)}`}`;
  onLog(`${o.role} ${ok ? '自愈复活（官方模型）' : '复活失败'}`, detail);
  if (ok && newName !== o.hcTerm) updateRosterHcTerm(root, o.role, o.hcTerm, newName, onLog);
  if (ok) assertLifecycle(newName); // 新建壳路：lifecycle 已随 buildPreservedLabelArgs 带入，此处幂等复核保标签
  if (ok) resetSeatNotificationsAfterRespawn(root, o.role);
  if (ok) refreshSeatEnvAfterRespawn(root, o.role, { engine: o.engine, nativeId: o.nativeId, term: newName, persistedSeatEnv, ctx, onLog });
  return { ok, reason: ok ? 'healed_new' : 'down', detail, term: newName };
  } finally {
    restoreOmpGuard();
    lock.release();
  }
}

function isMemberBusyForRecycle(o) {
  if (o.g.error || o.g.state !== 'live') return { busy: false };
  if (o.g.status?.state === 'working') return { busy: true, why: 'hc status=working' };
  const spec = getEngineSpec(o.engine);
  if (!o.g.status && spec?.screenRules?.working?.length) {
    const rd = hc(['read', '--json', o.hcTerm], 10_000);
    if (rd.status === 0) {
      let raw = rd.out;
      try {
        const j = JSON.parse(rd.out);
        if (j && typeof j.text === 'string') raw = j.text;
      } catch { /* fallback */ }
      const tail = stripAnsi(raw).split('\n').map((l) => l.trimEnd()).filter(Boolean).slice(-10).join('\n');
      if (spec.screenRules.working.some((re) => re.test(tail))) {
        return { busy: true, why: 'screenRules=working' };
      }
    }
  }
  return { busy: false };
}

/** 安全减负换壳：预先校验磁盘原生会话并保护正忙回合，杀壳清退后原地 --resume 复活。
 *  A7（I-114）：探测参数与 healMember 一致（claudeConfigDir 取隔离实例 claude 目录；agy 另带
 *  codinghub.agy_home 标签与 roster 主目录）——隔离 claude 实例回收不再误判 broken。
 *  阶段 098：持久化 `## 席位环境` 参与隔离实例/agy 账号目录回落（严格 engine + nativeId 匹配）。 */
export function recycleMember(o, ctx) {
  assertWritableRoot(ctx?.root, 'revive');
  const { force = false, onLog = () => {} } = ctx;
  const persistedSeatEnv = resolvePersistedSeatEnv(o, ctx);
  const isoProbe = resolveIsolatedReviveCommand(o, null, persistedSeatEnv);
  const claudeIsoDir = isoProbe.instanceDir && existsSync(join(isoProbe.instanceDir, 'claude'))
    ? join(isoProbe.instanceDir, 'claude')
    : (isoProbe.instanceDir || null);
  const persistedAgyHome = !isoProbe.isolated ? (persistedSeatEnv?.accountHome ?? null) : null;
  const agyHomeLabel = (o.g?.labels?.['codinghub.agy_home'] ?? null) || persistedAgyHome || undefined;
  if (!nativeFileExists(o.engine, o.nativeId, {
    claudeConfigDir: claudeIsoDir,
    agyHome: agyHomeLabel,
    home: o.home ?? undefined,
    procRoot: PROC_ROOT,
  })) {
    return { ok: false, reason: 'broken', detail: `roster 原生id ${String(o.nativeId).slice(0, 8)}… 在盘上找不到，拒绝销毁` };
  }
  if (!force) {
    const b = isMemberBusyForRecycle(o);
    if (b.busy) return { ok: false, reason: 'busy', detail: `成员正忙（${b.why}），拒绝对活跃回合强杀；空闲后再回收或加 --force` };
  }
  let savedLabels = o.g?.labels ? { ...o.g.labels } : null;
  if (agyHomeLabel || (isoProbe.isolated && persistedSeatEnv?.instanceDir)) {
    savedLabels = savedLabels || {};
    if (agyHomeLabel && !savedLabels['codinghub.agy_home']) savedLabels['codinghub.agy_home'] = agyHomeLabel;
    if (isoProbe.isolated && persistedSeatEnv?.instanceDir && !savedLabels['agent_panel.instance_dir']) {
      savedLabels['agent_panel.instance_dir'] = persistedSeatEnv.instanceDir;
    }
  }
  const savedPid = o.g?.fgPid || o.g?.pid || null;
  // 阶段 092 R1-1：杀进程前用与重生相同的读取器取当前模型/档位（fgPid/fgArgv/屏幕随后会丢失），
  // 结果随 deadObs 透传给 healMember，避免重启后回落到 settings.json 默认模型。
  const preKillScreen = o.g && !o.g.error && o.g.state === 'live'
    ? readTerminalScreenText(o.hcTerm)
    : '';
  const resumeRuntime = resolveResumeRuntimeConfig(o.engine, {
    nativeId: o.nativeId,
    fgArgv: o.g?.fgArgv,
    fgPid: o.g?.fgPid,
    termPid: o.g?.pid,
    cwd: o.home || nativeCwd(o.engine, o.nativeId) || ctx.root || homedir(),
    home: agyHomeLabel || o.home || undefined,
    configDir: claudeIsoDir,
    screenText: preKillScreen,
    procRoot: PROC_ROOT,
  });
  if (o.g && !o.g.error) {
    onLog(`${o.role} 减负回收`, `关闭 ${o.hcTerm}（释放 RSS 后原位 --resume ${String(o.nativeId).slice(0, 12)}…）`);
    hc(['kill', o.hcTerm], 15_000);
    hc(['rm', o.hcTerm], 15_000);
    if (savedPid) {
      for (let i = 0; i < 10; i++) {
        if (!isPidAlive(savedPid)) break;
        Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 200);
      }
    }
  }
  const deadObs = {
    ...o,
    g: { error: 'recycled', state: 'dead', labels: savedLabels },
    resumeRuntime,
  };
  return healMember(deadObs, ctx);
}

// ---------- CLI 入口 ----------
const IS_REVIVE_CLI = (() => {
  try { return Boolean(process.argv[1]) && realpathSync(process.argv[1]) === fileURLToPath(import.meta.url); }
  catch { return false; }
})();

if (IS_REVIVE_CLI) {
  assertNotInSubcli('revive.mjs');
  const args = process.argv.slice(2);
  let root = null;
  let recycle = false;
  let force = false;
  const pos = [];
  for (let i = 0; i < args.length; i++) {
    if (args[i] === '--project-root') {
      if (i + 1 >= args.length) { console.error('--project-root 缺少路径'); process.exit(2); }
      root = args[++i];
    } else if (args[i] === '--recycle') {
      recycle = true;
    } else if (args[i] === '--force') {
      force = true;
    } else if (args[i].startsWith('-')) {
      console.error(`未知选项: ${args[i]}`);
      process.exit(2);
    } else {
      pos.push(args[i]);
    }
  }
  const target = pos[0];
  if (!target) {
    console.error('用法：node scripts/revive.mjs <职位|all> [--recycle [--force]] [--project-root <目录>]');
    process.exit(2);
  }
  root = findProjectRoot(root);
  if (!root || !existsSync(join(root, 'ledger', 'roster.md'))) {
    console.error('未找到项目根——请传 --project-root <dir>（或设置 CODINGHUB_PROJECT_ROOT）');
    process.exit(3);
  }
  const roster = parseRoster(root);
  const allMembers = roster.members.filter((m) => m.hcTerm && m.hcTerm !== '—');
  const targets = target === 'all'
    ? allMembers
    : allMembers.filter((m) => m.role === target);
  if (targets.length === 0) {
    console.error(`roster 无可用成员 "${target}"；可选: ${allMembers.map((m) => m.role).join(', ') || '（空）'}`);
    process.exit(3);
  }

  const usedCorpses = new Set();
  if (recycle) {
    let callerRole = null;
    const selfTid = process.env.HC_TERMINAL_ID;
    if (selfTid) {
      const gSelf = hcGet(selfTid);
      // I-100：m.hcTerm / gSelf.name / gSelf.address 均先判真值再比对，
      // 防止未命名 hc 终端（name/address 为 null）以 null === null 误中 roster 首行 human。
      const hit = roster.members.find((m) => Boolean(m.hcTerm) && (
        m.hcTerm === selfTid ||
        (!gSelf.error && ((Boolean(gSelf.name) && m.hcTerm === gSelf.name) || (Boolean(gSelf.address) && m.hcTerm === gSelf.address)))
      ));
      callerRole = hit ? hit.role : selfTid;
    } else {
      const procHit = await resolveFromProcAncestry(roster);
      if (procHit) callerRole = procHit.role;
    }
    if (callerRole && callerRole !== 'leader') {
      console.error(`✗ 权限越界：hc 终端内代理 "${callerRole}" 禁止执行 --recycle（仅允许 leader 或宿主机 human）`);
      process.exit(2);
    }
  }
  let failed = 0;
  for (const m of targets) {
    const obs = { ...m, g: hcGet(m.hcTerm) };
    // 新生联动（S3/D-014）：rotating 一律硬拒止（含 --recycle；退出码 4）；rotating_blocked 放行拉活
    // 老进程且由 healMember 保证 codinghub.lifecycle=rotating_blocked 标签原样保留
    if (memberLifecycleState(root, m.role, obs.g.labels) === 'rotating') {
      if (target === 'all') {
        console.log(`· ${m.role} 当前处于 rotating 新生中，跳过自动复活（新生接管归 watchdog）`);
      } else {
        console.error(`✗ ${m.role} 当前处于 rotating 新生中，禁止重启/复活（待新会话 --complete 解标，或按 D-014 分级介入规则处理）`);
        failed++;
      }
      continue;
    }
    if (recycle) {
      const res = recycleMember(obs, {
        root,
        roster,
        members: allMembers,
        fullAccess: roster.fullAccess,
        usedCorpses,
        force,
        ignoreHold: true,
        onLog: (evName, detail) => console.log(`· ${evName}: ${detail}`),
      });
      if (res.ok) console.log(`✓ ${m.role} 已回收并重拉（${res.term}）`);
      else { console.error(`✗ ${m.role} 回收未执行（${res.reason}）：${res.detail}`); failed++; }
      continue;
    }
    if (target === 'all' && isMemberPaused(root, obs)) {
      console.log(`· ${m.role} 已标暂停（⏸ 或 .hold），跳过自动复活`);
      continue;
    }
    if (!needsHeal(obs, target === 'all' ? root : null)) {
      console.log(`✓ ${m.role} 已在线（${m.hcTerm}，status=${obs.g.status?.state ?? 'live'}），无需复活`);
      continue;
    }
    const res = healMember(obs, {
      root,
      roster,
      members: allMembers,
      fullAccess: roster.fullAccess,
      usedCorpses,
      ignoreHold: target !== 'all',
      onLog: (evName, detail) => console.log(`· ${evName}: ${detail}`),
    });
    if (res.ok) {
      console.log(`✓ ${m.role} 复活完成（${res.term}）`);
    } else {
      console.error(`✗ ${m.role} 复活失败（${res.reason}）：${res.detail}`);
      failed++;
    }
  }
  process.exit(failed > 0 ? 4 : 0);
}
