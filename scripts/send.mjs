#!/usr/bin/env node
// 传话桥 · send v3.7 —— hc 统一通道 + 硬格式零私货协议 + customShell 草稿守卫 + 新生信箱（D-014）
//
// 用法：
//   M 模式代理（禁止自由正文）：
//     node scripts/send.mjs <目标职位> --type <枚举> [--stage NNN | --id C### | --round R1|R2 ...] [--wait] [--clear-draft] [--force]
//   宿主机 human 特权：
//     node scripts/send.mjs <目标职位> "<消息>" [--wait] [--clear-draft] [--force]
//
// 新生并发防撞（阶段 021 / D-014 第 4 条）：目标 rotating / rotating_blocked 时——
//   · 默认：0 秒将已校验签名消息原子写入 work/handoffs/<toRole>/.inbox/（FIFO 文件名 <ts>-<seq>-<from>.json）
//     并退出 0（不阻塞发送方）；解标后由 rotate.mjs --complete 按 FIFO 冲刷，watchdog 补发遗留。
//   · 显式 --wait：轮询等待新生状态解除后再投递；等待上限 SEND_ROTATE_WAIT_MS（默认 600000ms，与
//     hc send --wait 600s 同量级），超时自动转入 .inbox/ 排队退出 0（零丢信；SEND_ROTATE_POLL_MS 可调轮询间隔，默认 2000）。
//   · --bypass-rotate-queue：仅供 watchdog 系统通道与宿主机 human 的系统通信穿透（只跳过入队，协议校验
//     照常全做）；hc 终端内代理带此标志一律拒绝（退出码 2，D-014：正常 rotating 期间严禁任何 Agent 打断）。
//
// 退出码：0=投递+回执／已入队 .inbox/（防撞入队或 --wait 超时转队列）｜ 2=用法/协议/越权错误 ｜ 3=roster 无此职位/未锁终端 ｜ 4=通道或文件前置失败（死终端/缺文件/输入框有草稿）

import { linkSync, mkdirSync, readdirSync, unlinkSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { parseRoster, findProjectRoot } from './roster.mjs';
import { HC_BIN, hc, hcGet, hcRpc, isLockReadonly, parseHcTerminal, resolveFromProcAncestry, stripAnsi } from './hc.mjs';
import { getEngineSpec } from './engines.mjs';
import { buildProtocolMessage, AGENT_TYPES_USAGE } from './protocol.mjs';
import { isRoleRotating } from './rotate.mjs';

function fail(code, msg) { console.error(msg); process.exit(code); }

const ROTATE_POLL_MS = () => (Number(process.env.SEND_ROTATE_POLL_MS) || 2000);
// --wait 等待新生解标的上限（默认 600000ms，与文件内 hc send --wait 600s 同量级）；超时不无限挂起，
// 转入 .inbox/ 信箱排队（零丢信、不阻塞发送方）。SEND_ROTATE_WAIT_MS 供测试缩短。
const ROTATE_WAIT_MS = () => (Number(process.env.SEND_ROTATE_WAIT_MS) || 600000);
const sleep = (ms) => { if (ms > 0) Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms); };

/**
 * 原子入队 .inbox/ 信箱（D-014）：文件名 <ts13位毫秒>-<seq定宽6>-<fromRole>.json，字典序即 FIFO。
 * seq 取同毫秒既有最大值 +1；tmp + link(EEXIST 重试) 双保险防并发覆盖零丢信；内容 { ts, from, to, signed, rawType }。
 * 返回落盘绝对路径。
 */
function enqueueInboxMessage(root, toRole, fromRole, signed, rawType) {
  const dir = join(root, 'work', 'handoffs', toRole, '.inbox');
  mkdirSync(dir, { recursive: true });
  const fromSafe = String(fromRole ?? 'unknown').replace(/[^A-Za-z0-9_-]/g, '_').replace(/^_+/, '').slice(0, 64) || 'unknown';
  const ts = Date.now();
  const prefix = `${ts}-`;
  let seq = 0;
  try {
    for (const f of readdirSync(dir)) {
      if (!f.startsWith(prefix) || !f.endsWith('.json') || f.startsWith('.')) continue;
      const m = /^(\d+)-/.exec(f.slice(prefix.length));
      const s = m ? Number(m[1]) : -1;
      if (Number.isFinite(s) && s >= seq) seq = s + 1;
    }
  } catch { /* 首封 */ }
  const record = { ts, from: fromRole, to: toRole, signed, rawType: rawType ?? null };
  const body = `${JSON.stringify(record, null, 2)}\n`;
  for (;;) {
    const name = `${prefix}${String(seq).padStart(6, '0')}-${fromSafe}.json`;
    const dest = join(dir, name);
    const tmp = join(dir, `.${name}.tmp-${process.pid}-${ts}-${Math.random().toString(16).slice(2)}`);
    writeFileSync(tmp, body, 'utf8');
    try {
      linkSync(tmp, dest); // EEXIST=同毫秒并发抢号，bump seq 重试；link 原子不存在半截文件
      try { unlinkSync(tmp); } catch { /* ignore */ }
      return dest;
    } catch (e) {
      try { unlinkSync(tmp); } catch { /* ignore */ }
      if (e?.code === 'EEXIST') { seq++; continue; }
      throw e;
    }
  }
}

/**
 * 识别调用方身份：
 * 1) 优先按 $HC_TERMINAL_ID 反查自身职位；
 * 2) 若 $HC_TERMINAL_ID 被 env -i 清空或 hc get 瞬时失败，沿 /proc/<pid>/stat ppid 链比对 hc ls 各终端 pid/fgPid；
 * 3) 仅当既无 $HC_TERMINAL_ID 又非任何 hc 终端子孙进程时，才判为宿主机 human（或 S 模式 agent）。
 */
async function resolveFromRole(roster) {
  const selfTid = process.env.HC_TERMINAL_ID;
  if (selfTid) {
    const directHit = roster.members.find((m) => m.hcTerm && m.hcTerm === selfTid);
    if (directHit) return { role: directHit.role, inHc: true, via: 'env_direct' };

    let info = null;
    const g = hc(['get', selfTid], 10_000);
    if (!g.error && g.status === 0) {
      try { info = parseHcTerminal(JSON.parse(g.out)); } catch { /* 忽略 */ }
    } else if (isLockReadonly(g) || !HC_BIN) {
      try {
        const [t] = await hcRpc([{ method: 'terminal.get', params: { terminal: selfTid } }], 10_000);
        if (t) info = parseHcTerminal(t);
      } catch { /* 忽略 */ }
    }
    if (info) {
      const hit = roster.members.find(
        (m) => m.hcTerm && (m.hcTerm === selfTid || m.hcTerm === info.name || m.hcTerm === info.address)
      );
      if (hit) return { role: hit.role, inHc: true, via: 'env_hc_get' };
      return { role: info.name || selfTid, inHc: true, via: 'env_unmapped', unmapped: true };
    }
    const procFallback = await resolveFromProcAncestry(roster);
    if (procFallback) return procFallback;
    return {
      role: null,
      inHc: true,
      resolutionError: `无法解析当前 hc 终端 "${selfTid}" 的角色映射（hc get 失败且未在 roster 命中）——请核对 ledger/roster.md 与 hc ls`,
    };
  }

  const procHit = await resolveFromProcAncestry(roster);
  if (procHit) return procHit;

  return { role: roster.mode === 'S' ? 'agent' : 'human', inHc: false, via: 'host' };
}

// ---------- 参数解析 ----------
const VALUE_FLAGS = new Set([
  '--from', '--type', '--stage', '--id', '--round', '--verdict',
  '--pass', '--fail', '--block', '--code', '--metric', '--role', '--project-root',
]);
const BOOL_FLAGS = new Set(['--wait', '--clear-draft', '--force', '--bypass-rotate-queue', '--help', '-h']);

const rawArgs = process.argv.slice(2);
const opts = { wait: false, clearDraft: false, force: false, bypassRotateQueue: false };
const pos = [];

for (let i = 0; i < rawArgs.length; i++) {
  const a = rawArgs[i];
  if (a === '--help' || a === '-h') {
    console.log(`用法：node scripts/send.mjs <目标职位> --type <枚举> [锚点参数] [--wait] [--clear-draft] [--force]\n${AGENT_TYPES_USAGE}`);
    process.exit(0);
  }
  if (BOOL_FLAGS.has(a)) {
    if (a === '--wait') opts.wait = true;
    else if (a === '--clear-draft') opts.clearDraft = true;
    else if (a === '--force') opts.force = true;
    else if (a === '--bypass-rotate-queue') opts.bypassRotateQueue = true;
    continue;
  }
  if (VALUE_FLAGS.has(a)) {
    if (i + 1 >= rawArgs.length) fail(2, `${a} 缺少参数值`);
    const v = rawArgs[++i];
    if (v.startsWith('-')) fail(2, `${a} 参数值不能以 '-' 开头（防旗标注入）：${v}`);
    const key = a.slice(2).replace(/-([a-z])/g, (_, c) => c.toUpperCase());
    opts[key] = v;
    continue;
  }
  if (a.startsWith('-')) fail(2, `未知选项 "${a}"`);
  pos.push(a);
}

const [toRole, ...freeTextParts] = pos;
if (!toRole) fail(2, `缺少目标职位。\n${AGENT_TYPES_USAGE}`);

// ---------- roster 寻址 ----------
const root = findProjectRoot(opts.projectRoot);
if (!root) fail(2, '未找到项目根（向上查找 ledger/roster.md 失败）——请在 CodingHub 项目内运行');
const roster = parseRoster(root);
const target = roster.members.find((m) => m.role === toRole);
if (!target) fail(3, `roster 无职位 "${toRole}"；现有: ${roster.members.map((m) => m.role).join(', ') || '（空）'}`);
if (!target.hcTerm || target.hcTerm === '—') fail(3, `职位 "${toRole}" 未锁定 hc 终端名（roster「hc终端」列）`);

const detected = await resolveFromRole(roster);
if (detected.resolutionError) fail(4, detected.resolutionError);
const fromRole = detected.inHc ? detected.role : (opts.from || detected.role);

// ---------- 强类型协议校验与线格式合成 ----------
const proto = buildProtocolMessage({
  root,
  mode: roster.mode || 'M',
  fromRole,
  toRole,
  inHcTerminal: detected.inHc,
  explicitFrom: opts.from ?? null,
  type: opts.type ?? null,
  stage: opts.stage ?? null,
  id: opts.id ?? null,
  round: opts.round ?? null,
  verdict: opts.verdict ?? null,
  passCount: opts.pass ?? null,
  failCount: opts.fail ?? null,
  blockCount: opts.block ?? null,
  code: opts.code ?? null,
  metric: opts.metric ?? null,
  role: opts.role ?? null,
  freeTextParts,
});
if (proto.error) fail(proto.exitCode || 2, proto.error);
const signed = proto.signed;

// ---------- 统一传输适配（hc CLI 优先，lock 只读沙箱走 Unix socket JSON-RPC） ----------
let useRpc = !HC_BIN;
if (!useRpc) {
  const probe = hc(['get', target.hcTerm], 15_000);
  if (isLockReadonly(probe.raw ?? probe)) useRpc = true;
}

async function getTermInfo(term) {
  if (useRpc) {
    const [t] = await hcRpc([{ method: 'terminal.get', params: { terminal: term } }], 15_000);
    return t ? { ...parseHcTerminal(t), error: null } : { error: 'not_found' };
  }
  return hcGet(term);
}

async function readScreenText(term) {
  if (useRpc) {
    const [rd] = await hcRpc([{ method: 'terminal.read', params: { terminal: term, lines: 0 } }], 15_000);
    return rd?.text || '';
  }
  const r = hc(['read', '--json', term], 15_000);
  if (r.status !== 0) throw new Error(r.err || r.out || 'hc read 失败');
  try {
    const j = JSON.parse(r.out);
    if (j && typeof j.text === 'string') return j.text;
  } catch { /* 纯文本兼容 */ }
  return r.out || '';
}

async function sendTermKeys(term, keys) {
  if (useRpc) {
    await hcRpc([{ method: 'terminal.keys', params: { terminal: term, keys } }], 15_000);
    return;
  }
  const r = hc(['keys', term, ...keys], 15_000);
  if (r.status !== 0) throw new Error(r.err || r.out || 'hc keys 失败');
}

function inspectGuardTail(screenText, guard) {
  const n = Number(guard.tailLines) || 8;
  const lines = stripAnsi(screenText).split('\n').map((l) => l.trimEnd()).filter((l) => l.length > 0).slice(-n);
  const tailStr = lines.join('\n');
  const patterns = (guard.safePatterns || []).map((p) => new RegExp(p));
  const safe = patterns.some((re) => re.test(tailStr));
  return { safe, lines };
}

try {
  const info = await getTermInfo(target.hcTerm);
  if (info.error || info.state !== 'live') {
    fail(4, `终端 "${target.hcTerm}"（职位 ${toRole}）不在场：${info.error || `state=${info.state}`}——可用 node scripts/revive.mjs ${toRole} 复活`);
  }

  // ---------- 新生并发防撞（D-014 第 4 条）：目标 rotating/rotating_blocked 时 0 秒入队 .inbox/ ----------
  // 协议校验（--type/防伪造/权限矩阵/锚点前置）已在上方 buildProtocolMessage 全部通过，这里只决定「直投还是入队」；
  // --bypass-rotate-queue 只跳过入队这一步，且仅限宿主机系统通道（watchdog / 宿主 human）。
  const rotState = isRoleRotating(root, toRole, info.labels ?? {});
  if (rotState) {
    const bypassAllowed = !detected.inHc && (fromRole === 'watchdog' || fromRole === 'human');
    if (opts.bypassRotateQueue && !bypassAllowed) {
      fail(2, `权限越界：--bypass-rotate-queue 仅供 watchdog 系统通道与宿主机 human 穿透新生信箱（当前${detected.inHc ? `为 hc 终端内代理 "${fromRole}"` : `身份 "${fromRole}"`}），D-014：正常新生期间严禁其他 Agent 打断`);
    }
    if (opts.bypassRotateQueue) {
      console.log(`⏩ 目标 ${toRole} 当前处于 ${rotState}，--bypass-rotate-queue 系统通道穿透直投（信箱零入队）`);
    } else if (opts.wait) {
      console.log(`⏳ 目标 ${toRole} 当前处于 ${rotState}（--wait 生效），轮询等待新生完成后投递…`);
      const waitDeadline = Date.now() + ROTATE_WAIT_MS();
      let cleared = false;
      for (;;) {
        const remain = waitDeadline - Date.now();
        if (remain <= 0) break;
        sleep(Math.min(ROTATE_POLL_MS(), remain));
        const g2 = await getTermInfo(target.hcTerm);
        if (!isRoleRotating(root, toRole, g2.labels ?? {})) { cleared = true; break; }
      }
      if (!cleared) {
        // 超时兜底：与默认分支同一条原子入队路径，保「不阻塞发送方、零丢信」
        const waitedSec = Math.round(ROTATE_WAIT_MS() / 1000);
        const queuedFile = enqueueInboxMessage(root, toRole, fromRole, signed, opts.type ?? null);
        console.log(`⏳ 等待新生完成超时（${waitedSec} 秒），消息已转入 .inbox/ 排队，解标后自动投递`);
        console.log(`↳ ${queuedFile}`);
        process.exit(0);
      }
    } else {
      const queuedFile = enqueueInboxMessage(root, toRole, fromRole, signed, opts.type ?? null);
      console.log(`⏳ 目标 ${toRole} 当前处于 ${rotState}，消息已入队 .inbox/，新生完成后自动投递`);
      console.log(`↳ ${queuedFile}`);
      process.exit(0);
    }
  }

  // ---------- customShell 输入框草稿/弹窗守卫（G-009 ② / I-012） ----------
  const targetSpec = getEngineSpec(target.engine);
  const guard = targetSpec?.inputGuard;
  let clearedDraft = false;
  if (!opts.force && guard) {
    let check = inspectGuardTail(await readScreenText(target.hcTerm), guard);
    if (!check.safe) {
      if (opts.clearDraft && Array.isArray(guard.clearDraftKeys) && guard.clearDraftKeys.length > 0) {
        await sendTermKeys(target.hcTerm, guard.clearDraftKeys);
        Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 150);
        check = inspectGuardTail(await readScreenText(target.hcTerm), guard);
        if (!check.safe) {
          fail(4, `发送清草稿键 (${guard.clearDraftKeys.join(' ')}) 后输入框仍未就绪，疑有弹窗或跨行草稿——已拒发：\n${check.lines.join('\n')}`);
        }
        clearedDraft = true;
      } else {
        fail(4, `终端输入框疑有残余草稿或未处理弹窗（未命中安全占位），已拒发防拼接：\n${check.lines.join('\n')}\n提示：确认可清空时加 --clear-draft，或加 --force 强发`);
      }
    }
  }

  const isCustomShell = targetSpec?.kind === 'customShell';
  const via = useRpc ? '·socket' : '';
  const clearNote = clearedDraft ? '·已清草稿' : '';

  if (!opts.wait) {
    let turn = '?';
    let statusStr = null;
    let started = false;
    if (useRpc) {
      const [res] = await hcRpc([{ method: 'terminal.send', params: { terminal: target.hcTerm, text: signed, wait: false } }], 65_000);
      turn = res?.turn ?? '?';
      statusStr = res?.status ?? null;
      started = Boolean(res?.started);
    } else {
      const s = hc(['send', '--json', target.hcTerm, signed], 65_000);
      if (s.status !== 0) fail(4, `hc send 失败（${s.status}）: ${s.err || s.out}`);
      try {
        const j = JSON.parse(s.out);
        turn = j.turn ?? '?';
        statusStr = j.status ?? null;
        started = Boolean(j.started);
      } catch { /* 非 JSON fallback */ }
    }
    const ack = (isCustomShell || statusStr === null)
      ? `turn=${turn} status=shell(已粘贴提交)`
      : `turn=${turn} status=${statusStr} (${started ? '已启动' : '已入队'})`;
    console.log(`✓ 已发往 ${toRole}（hc 终端 ${target.hcTerm}；发完即止${via}${clearNote}）：${ack}`);
    process.exit(0);
  }

  if (useRpc) {
    const [, rd] = await hcRpc([
      { method: 'terminal.send', params: { terminal: target.hcTerm, text: signed, wait: true } },
      { method: 'terminal.read', params: { terminal: target.hcTerm, lines: 0 } },
    ], 600_000);
    const tail = stripAnsi(rd?.text || '').split('\n').map((l) => l.trim()).filter(Boolean).slice(-6);
    console.log(`✓ 已投递 → ${toRole}（hc 终端 ${target.hcTerm}${via}${clearNote}）`);
    for (const l of tail) console.log(`↳ ${l}`);
    process.exit(0);
  }

  const s = hc(['send', '--wait', target.hcTerm, signed], 600_000);
  if (s.status !== 0) fail(4, `hc send --wait 失败（${s.status}）: ${s.err || s.out}`);
  let tail = ['（回执读取失败，投递本身已成功）'];
  try {
    tail = stripAnsi(await readScreenText(target.hcTerm)).split('\n').map((l) => l.trim()).filter(Boolean).slice(-6);
  } catch { /* 保持兜底提示 */ }
  console.log(`✓ 已投递 → ${toRole}（hc 终端 ${target.hcTerm}${clearNote}）`);
  for (const l of tail) console.log(`↳ ${l}`);
} catch (e) {
  fail(4, `投递失败（${target.hcTerm}${useRpc ? '·socket' : ''}）：${e.message}`);
}
