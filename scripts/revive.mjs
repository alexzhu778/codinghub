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

import { existsSync, mkdirSync, readFileSync, renameSync, rmSync, writeFileSync } from 'node:fs';
import { join, dirname, basename } from 'node:path';
import { homedir } from 'node:os';
import { randomUUID } from 'node:crypto';
import { fileURLToPath } from 'node:url';
import { findProjectRoot, parseRoster } from './roster.mjs';
import { hc, hcGet, resolveFromProcAncestry, stripAnsi } from './hc.mjs';
import {
  getEngineSpec,
  isEngineArgv,
  isPidAlive,
  nativeFileExists,
  nativeProcessAlive,
  nativeCwd,
  resumeArgv,
} from './engines.mjs';
import { isRoleRotating, resetShellPty, setHcLifecycle, wrapShellResetCommand } from './rotate.mjs';
import { clearTerminalDraft } from './pty-lock.mjs';

export { nativeFileExists, nativeProcessAlive, nativeCwd, resumeArgv };

const isIdleShell = (fgArgv) => !isEngineArgv(fgArgv) && /\b(sh|bash|zsh|fish)\b/.test(fgArgv || '');

/** 目标席位当前新生两态（'rotating' | 'rotating_blocked' | null）。root/labels 缺失或判定异常一律 null（保守放行常规自愈）。 */
export function memberLifecycleState(root, role, labels) {
  if (!root || !role) return null;
  try {
    return isRoleRotating(root, role, labels ?? {});
  } catch {
    return null;
  }
}

/** 检查成员是否被标记为暂停监控（roster 状态列含 ⏸/pause/hold，或存在 work/status/<role>.hold / work/runtime/<role>.hold）。 */
export function isMemberPaused(root, member) {
  if (!member) return false;
  if (/⏸|pause|hold/i.test(String(member.status ?? ''))) return true;
  if (root && member.role) {
    if (existsSync(join(root, 'work', 'status', `${member.role}.hold`))) return true;
    if (existsSync(join(root, 'work', 'runtime', `${member.role}.hold`))) return true;
  }
  return false;
}

export function shellSingleQuote(s) {
  return `'${String(s ?? '').replace(/'/g, `'\\''`)}'`;
}

/**
 * 识别 agent_panel 换号隔离实例脚本（run-session.sh）：
 * 1) 优先读终端标签 agent_panel.instance_dir -> <dir>/run-session.sh；
 * 2) 兜底从终端 argv / fgArgv 提取 run-session.sh 绝对路径。
 * 命中时返回 { isolated: true, scriptPath, instanceDir, cmd }，避免崩溃复活串回宿主默认账号。
 */
export function resolveIsolatedReviveCommand(obs, fallbackCmd) {
  const labels = obs?.g?.labels ?? {};
  const instDir = typeof labels['agent_panel.instance_dir'] === 'string' ? labels['agent_panel.instance_dir'].trim() : '';
  if (instDir) {
    const scriptPath = join(instDir, 'run-session.sh');
    if (existsSync(scriptPath)) {
      return { isolated: true, scriptPath, instanceDir: instDir, cmd: `bash ${shellSingleQuote(scriptPath)}` };
    }
  }
  const argvHaystack = `${obs?.g?.argv || ''} ${obs?.g?.fgArgv || ''}`;
  const m = /(\/[^\s'"]+run-session\.sh)\b/.exec(argvHaystack);
  if (m && existsSync(m[1])) {
    return { isolated: true, scriptPath: m[1], instanceDir: dirname(m[1]), cmd: `bash ${shellSingleQuote(m[1])}` };
  }
  return { isolated: false, scriptPath: null, instanceDir: instDir || null, cmd: fallbackCmd };
}

/** 构造新建壳时需保留的标签参数：除 herdr/ovis 布局标签外，完整保留 agent_panel.* 隔离元信息；
 * codinghub.lifecycle 仅从原终端标签（origLabels）继承（新生两态随会话走，壳重建不清除——S3/D-014；
 * 壳复用 corpse 的 inherit 不收 lifecycle，防陈旧标签串席）。 */
export function buildPreservedLabelArgs(inherit, origLabels = {}) {
  const merged = {};
  if (inherit && typeof inherit === 'object') {
    for (const k of ['herdr.space', 'herdr.tab', 'ovis.tab', 'ovis.workspace']) {
      if (inherit[k]) merged[k] = inherit[k];
    }
    for (const [k, v] of Object.entries(inherit)) {
      if (k.startsWith('agent_panel.') && v !== undefined && v !== null && v !== '') merged[k] = String(v);
    }
  }
  if (origLabels && typeof origLabels === 'object') {
    for (const [k, v] of Object.entries(origLabels)) {
      if ((k.startsWith('agent_panel.') || k === 'codinghub.lifecycle') && v !== undefined && v !== null && v !== '') merged[k] = String(v);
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

/** 原子目录锁（防 watchdog tick 与手动 revive.mjs 并发双拉同一成员）。 */
export function acquireReviveLock(root, role, staleMs = 90_000) {
  if (!root || !role) return { acquired: true, release: () => {} };
  const statusDir = existsSync(join(root, 'work', 'status'))
    ? join(root, 'work', 'status')
    : join(root, 'work', 'runtime');
  mkdirSync(statusDir, { recursive: true });
  const lockDir = join(statusDir, `.revive-${role}.lock`);
  const ownerFile = join(lockDir, 'owner.json');
  const tryCreate = () => {
    try {
      mkdirSync(lockDir);
      writeFileSync(ownerFile, JSON.stringify({ pid: process.pid, ts: Date.now() }));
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
    release: () => {
      try { rmSync(lockDir, { recursive: true, force: true }); } catch { /* ignore */ }
    },
  };
}

/** 映射变更时原子回写 roster.md 的「hc终端」列（第 3 列），严格跳过 HTML 注释块。 */
export function updateRosterHcTerm(root, role, oldTerm, newTerm, onLog = () => {}) {
  try {
    const rp = join(root, 'ledger', 'roster.md');
    const rs = readFileSync(rp, 'utf8');
    const escaped = role.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
    const rowRe = new RegExp(`^(\\|\\s*${escaped}\\s*\\|[^|]*\\|)[^|]+(\\|)`);
    let inComment = false;
    let matched = false;
    const outLines = rs.split('\n').map((line) => {
      let wasInComment = inComment;
      if (line.includes('<!--')) {
        wasInComment = true;
        if (!line.includes('-->')) inComment = true;
      }
      if (inComment && line.includes('-->')) {
        inComment = false;
      }
      if (wasInComment || matched) return line;
      if (rowRe.test(line)) {
        matched = true;
        return line.replace(rowRe, `$1 ${newTerm} $2`);
      }
      return line;
    });
    if (!matched) {
      onLog(`${role} roster 回写未命中`, `未找到非注释 ${role} 行`);
      return;
    }
    const tmp = join(dirname(rp), `.roster.md.tmp-${process.pid}-${Date.now()}`);
    writeFileSync(tmp, outLines.join('\n'));
    renameSync(tmp, rp);
    onLog(`${role} roster 映射回写`, `hcTerm ${oldTerm} → ${newTerm}`);
  } catch (e) { onLog(`${role} roster 回写失败`, e.message); }
}

/** 轮询确认 resume 命令打入后引擎进程已拉起且未报命令缺失/秒退回 shell。 */
function verifyEngineStartup(term, o) {
  const maxPolls = Number(process.env.REVIVE_STARTUP_POLLS ?? 6);
  const pollWaitMs = Number(process.env.REVIVE_STARTUP_POLL_MS ?? 250);
  for (let i = 0; i < maxPolls; i++) {
    const g = hcGet(term);
    if (g.error || g.state !== 'live') {
      return { ok: false, detail: `终端 ${term} 在拉起期间退出（${g.error || g.state}）` };
    }
    if (g.status !== null || isEngineArgv(g.fgArgv || '') || nativeProcessAlive(o.engine, o.nativeId)) {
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
 * 对单个 roster 成员执行安全自愈复活。
 * 返回：{ ok, reason: 'healed_reuse'|'healed_new'|'broken'|'survivor'|'down'|'bad_engine'|'rotating', detail }
 * ctx.allowRotatingRetry（内部参数，CLI 不暴露）：watchdog 新生接管分支同壳重试专用放行；
 *   rotating 态无此参数一律硬拒止（D-014：正常新生期间包括 leader 在内严禁打断）；
 *   rotating_blocked 态放行拉活老进程，且复活成功后原样回贴 codinghub.lifecycle=rotating_blocked
 *   （严禁清除或修改，交 human/leader 决策下一步）。
 */
export function healMember(o, ctx) {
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
  const lock = skipLock ? { acquired: true, release: () => {} } : acquireReviveLock(root, o.role);
  if (!lock.acquired) {
    return { ok: false, reason: 'locked', detail: `另一进程（pid=${lock.holderPid ?? '?'}）正在复活 ${o.role}，跳过并发重拉` };
  }
  try {
  const baseArgv = resumeArgv(o.engine, o.nativeId, fullAccess);
  const iso = resolveIsolatedReviveCommand(o, baseArgv);
  const claudeIsoDir = iso.instanceDir && existsSync(join(iso.instanceDir, 'claude'))
    ? join(iso.instanceDir, 'claude')
    : (iso.instanceDir || null);
  if (!iso.isolated && !nativeFileExists(o.engine, o.nativeId, { claudeConfigDir: claudeIsoDir })) {
    const detail = `roster 原生id ${String(o.nativeId).slice(0, 8)}… 在盘上找不到（不入职重绑即不恢复）`;
    return { ok: false, reason: 'broken', detail };
  }
  if (nativeProcessAlive(o.engine, o.nativeId, { claudeConfigDir: claudeIsoDir })) {
    const detail = '不自动重拉（防双进程分叉）——人工收编（initializer 入职）或杀后由下个 tick 复活';
    return { ok: false, reason: 'survivor', detail };
  }
  const cwd = o.home || nativeCwd(o.engine, o.nativeId) || root || homedir();
  const argv2 = iso.cmd;
  if (!argv2) return { ok: false, reason: 'bad_engine', detail: `不支持的引擎: ${o.engine}` };

  // 源0：roster 的 space 列；源1：死记录标签
  let inherit = o.space
    ? { 'herdr.space': o.space, 'ovis.workspace': basename(root), 'herdr.tab': `ovis-${randomUUID()}`, 'ovis.tab': o.role }
    : (o.g.labels && (o.g.labels['ovis.workspace'] || o.g.labels['ovis.tab'])) ? { ...o.g.labels } : null;

  // 壳扫描（同主目录 + live + shell 前台 + ovis/keep 标记 + 非他人窗格）
  let corpseAddr = null;
  let corpseName = null;
  {
    const otherTerms = new Set(members.filter((m2) => m2.role !== o.role).map((m2) => m2.hcTerm));
    const ls2 = hc(['ls', '--all']);
    try {
      for (const t of JSON.parse(ls2.out || '{"terminals":[]}').terminals ?? []) {
        if (t.cwd !== cwd || t.state !== 'live' || otherTerms.has(t.name) || otherTerms.has(t.address)) continue;
        const gg = hcGet(t.address);
        const lb = gg.labels ?? {};
        const isShell = isIdleShell(gg.fgArgv);
        if (isShell && !usedCorpses.has(t.address) && (lb['ovis.workspace'] || lb['ovis.tab'] || lb['codinghub.keep'] || lb['multi_cli.keep'])) {
          if (!inherit) inherit = lb;
          corpseAddr = t.address;
          corpseName = t.name || null;
          break;
        }
      }
    } catch { /* 扫描失败不阻塞复活 */ }
  }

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
      const s2 = sendShellCommandClean(corpseAddr, argv2, undefined, { shellPid: g3.pid }); // 壳复用：传终端常驻 shell pid（hcGet 失败时 undefined → resetShellPty 内 guard 跳过）；超时走 I-090 新默认 75s
      if (s2.status === 0) {
        const specReuse = getEngineSpec(o.engine);
        if (specReuse?.postResumeKeys?.keys?.length) {
          if (specReuse.postResumeKeys.waitMs > 0) {
            Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, specReuse.postResumeKeys.waitMs);
          }
          for (const k of specReuse.postResumeKeys.keys) hc(['keys', corpseAddr, k]);
        }
        const checkReuse = verifyEngineStartup(corpseAddr, o);
        if (checkReuse.ok) {
          onLog(`${o.role} 壳复用复活`, `hc send → ${corpseAddr}：${argv2.slice(0, 60)}`);
          const actualTerm = corpseName || corpseAddr;
          if (actualTerm !== o.hcTerm) updateRosterHcTerm(root, o.role, o.hcTerm, actualTerm, onLog);
          assertLifecycle(actualTerm); // 壳复用路：复活席非原终端，补贴 lifecycle 保两态不丢
          return { ok: true, reason: 'healed_reuse', detail: `${corpseAddr} (${actualTerm})`, term: actualTerm };
        }
        onLog(`${o.role} 壳复用拉起失败`, checkReuse.detail);
      }
      hc(['kill', corpseAddr]);
      hc(['rm', corpseAddr]);
    }
  }

  // 官方模型兜底：keep shell + 等就绪 + 打入 resume 行（完整保留 herdr/ovis 与 agent_panel.* 标签）
  const labelArgs = buildPreservedLabelArgs(inherit, o.g?.labels);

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
    const chk = verifyEngineStartup(addr ?? newName, o);
    if (!chk.ok) {
      ok = false;
      startupErr = chk.detail;
    }
  }
  const detail = `shell ${addr ?? newName} + ${argv2.slice(0, 60)}${ok ? '' : ` ｜ err: ${startupErr || String(r.err || r.out).slice(0, 120)}`}`;
  onLog(`${o.role} ${ok ? '自愈复活（官方模型）' : '复活失败'}`, detail);
  if (ok && newName !== o.hcTerm) updateRosterHcTerm(root, o.role, o.hcTerm, newName, onLog);
  if (ok) assertLifecycle(newName); // 新建壳路：lifecycle 已随 buildPreservedLabelArgs 带入，此处幂等复核保标签
  return { ok, reason: ok ? 'healed_new' : 'down', detail, term: newName };
  } finally {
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

/** 安全减负换壳：预先校验磁盘原生会话并保护正忙回合，杀壳清退后原地 --resume 复活。 */
export function recycleMember(o, ctx) {
  const { force = false, onLog = () => {} } = ctx;
  if (!nativeFileExists(o.engine, o.nativeId)) {
    return { ok: false, reason: 'broken', detail: `roster 原生id ${String(o.nativeId).slice(0, 8)}… 在盘上找不到，拒绝销毁` };
  }
  if (!force) {
    const b = isMemberBusyForRecycle(o);
    if (b.busy) return { ok: false, reason: 'busy', detail: `成员正忙（${b.why}），拒绝对活跃回合强杀；空闲后再回收或加 --force` };
  }
  const savedLabels = o.g?.labels ? { ...o.g.labels } : null;
  const savedPid = o.g?.fgPid || o.g?.pid || null;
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
  };
  return healMember(deadObs, ctx);
}

// ---------- CLI 入口 ----------
if (process.argv[1] && process.argv[1].endsWith('revive.mjs')) {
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
  root = root || findProjectRoot(dirname(fileURLToPath(import.meta.url)));
  if (!root || !existsSync(join(root, 'ledger', 'roster.md'))) {
    console.error('未找到项目根（ledger/roster.md）');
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
