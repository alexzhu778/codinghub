#!/usr/bin/env node
// 传话桥 · send v4 —— 硬格式零私货协议 + 邮局统一入队（D-022 第 3 条 / 阶段 079 S3）
//
// 用法：
//   M 模式代理（禁止自由正文）：
//     node scripts/send.mjs <目标职位> --type <枚举> [--stage NNN | --id C### | --round R1|R2 ...] [--wait] [--bypass-rotate-queue]
//   宿主机 human 特权：
//     node scripts/send.mjs <目标职位> "<消息>" [--wait] [--bypass-rotate-queue]
//   协调编号领号（宿主 human / hc 终端内代理均可调用）：
//     node scripts/send.mjs --next-id [--project-root <dir>]  # 原子领取下一个 C### 编号并仅打印编号
//
// 邮局语义（D-022）：协议校验与身份识别通过后一律原子入队 work/mail/<收件人>/queue/ 并 0 秒打印信件 ID
// （先落盘后投递；投递由常驻投递员按统一门禁执行：终端不在场 / 重生中 / blocked / 无输入框等一律留局，
// 不投不丢；过期转死信并通知 leader）。发送方不再直连 hc，也不再因死终端退出 4。
//   · 默认：入队即返回，退出码 0（终端不在场只打印提示，留局交看门狗复活后投递）。
//   · --wait：轮询信件状态至 delivered（退出 0）/ dead（退出 4）；超时 SEND_MAIL_WAIT_MS（默认 600000ms，
//     SEND_MAIL_POLL_MS 可调轮询间隔，默认 2000）→ 退出 0 并提示仍在排队。
//   · --bypass-rotate-queue：仅供 watchdog 系统通道与宿主机 human 的系统通信（权限检查不变）；通过时置
//     system:true——重生期间也放行的系统信（hc 终端内代理带此标志一律拒绝，退出码 2，D-014）。
//   · --clear-draft / --force：保留解析但已由邮局接管，打印「参数无效」并忽略（清空与守卫由投递员暂存流程负责）。
//
// 退出码：0=已投入邮局 / 信件已投递 / --wait 超时仍在排队 ｜ 2=用法/协议/越权错误 ｜ 3=roster 无此职位/未锁终端 ｜ 4=--wait 下信件转死信

import { existsSync } from 'node:fs';
import { join } from 'node:path';
import { parseRoster, findProjectRoot } from './roster.mjs';
import { HC_BIN, hc, hcGet, hcRpc, isLockReadonly, parseHcTerminal } from './hc.mjs';
import { buildProtocolMessage, AGENT_TYPES_USAGE, allocateNextCoordId } from './protocol.mjs';
import { enqueueMail, normalizeNativeId, readMail } from './mail.mjs';
import { assertNotInSubcli, resolveCallerRole } from './identity.mjs';

assertNotInSubcli('send.mjs');

function fail(code, msg) { console.error(msg); process.exit(code); }

// --wait 轮询信件状态上限（默认 600000ms）；SEND_MAIL_POLL_MS 轮询间隔（默认 2000ms）。均供测试缩短。
const MAIL_WAIT_MS = () => (Number(process.env.SEND_MAIL_WAIT_MS) || 600000);
const MAIL_POLL_MS = () => (Number(process.env.SEND_MAIL_POLL_MS) || 2000);
const sleep = (ms) => { if (ms > 0) Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms); };

// ---------- 参数解析 ----------
const VALUE_FLAGS = new Set([
  '--from', '--type', '--stage', '--id', '--round', '--verdict',
  '--pass', '--fail', '--block', '--code', '--metric', '--role', '--project-root', '--bound-native-id',
]);
const BOOL_FLAGS = new Set(['--wait', '--clear-draft', '--force', '--bypass-rotate-queue', '--next-id', '--session-scoped', '--urgent', '--help', '-h']);

const rawArgs = process.argv.slice(2);
const opts = { wait: false, clearDraft: false, force: false, bypassRotateQueue: false, sessionScoped: false, urgent: false };
const pos = [];

for (let i = 0; i < rawArgs.length; i++) {
  const a = rawArgs[i];
  if (a === '--help' || a === '-h') {
    console.log(`用法：node scripts/send.mjs <目标职位> --type <枚举> [锚点参数] [--wait] [--bypass-rotate-queue]\n      node scripts/send.mjs --next-id [--project-root <dir>]  # 原子领取下一个协调编号 C### 并打印\n${AGENT_TYPES_USAGE}`);
    process.exit(0);
  }
  if (BOOL_FLAGS.has(a)) {
    if (a === '--wait') opts.wait = true;
    else if (a === '--clear-draft') opts.clearDraft = true;
    else if (a === '--force') opts.force = true;
    else if (a === '--bypass-rotate-queue') opts.bypassRotateQueue = true;
    else if (a === '--session-scoped') opts.sessionScoped = true;
    else if (a === '--urgent') opts.urgent = true;
    else if (a === '--next-id') opts.nextId = true;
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

// ---------- --next-id：原子领取协调编号（无需目标职位 / --type） ----------
if (opts.nextId) {
  const nextRoot = findProjectRoot(opts.projectRoot);
  if (!nextRoot) fail(2, '未找到项目根——请传 --project-root <dir>（或设置 CODINGHUB_PROJECT_ROOT）');
  // 尽力解析领号者名字用于归属记录：无 roster / 解析失败一律回落 null，绝不破坏临时目录单测。
  let owner = null;
  try {
    if (existsSync(join(nextRoot, 'ledger', 'roster.md'))) {
      const nextRoster = parseRoster(nextRoot);
      const detectedCaller = await resolveCallerRole(nextRoster);
      if (detectedCaller && !detectedCaller.resolutionError) {
        owner = detectedCaller.name || detectedCaller.role || null;
      }
    }
  } catch {
    owner = null;
  }
  let nextId;
  try {
    nextId = allocateNextCoordId(nextRoot, { owner });
  } catch (e) {
    fail(4, `协调编号领取失败：${e.message}`);
  }
  console.log(nextId);
  process.exit(0);
}

const [toRole, ...freeTextParts] = pos;
if (!toRole) fail(2, `缺少目标职位。\n${AGENT_TYPES_USAGE}`);

// ---------- roster 寻址 ----------
const root = findProjectRoot(opts.projectRoot);
if (!root) fail(2, '未找到项目根——请传 --project-root <dir>（或设置 CODINGHUB_PROJECT_ROOT）');
const roster = parseRoster(root);
const target = roster.members.find((m) => m.role === toRole);
if (!target) fail(3, `roster 无职位 "${toRole}"；现有: ${roster.members.map((m) => m.role).join(', ') || '（空）'}`);
if (!target.hcTerm || target.hcTerm === '—') fail(3, `职位 "${toRole}" 未锁定 hc 终端名（roster「hc终端」列）`);

const detected = await resolveCallerRole(roster);
if (detected.resolutionError) fail(4, detected.resolutionError);
const fromRole = detected.inHc ? detected.role : (opts.from || detected.role);
// 085 S4（D6）：按职位校验。显式 --from 时优先按 roster 名字查职位；否则用身份解析结果，最后回落名字。
const fromMember = roster.members.find((m) => m.role === fromRole || m.name === fromRole);
const fromPosition = fromMember?.position || detected.position || fromRole;
const toPosition = target.position || target.role;

// ---------- 结构化标（C264/C266）：sessionScoped / boundNativeId / urgent 仅限系统通道 ----------
// 普通信不打标；带任一标记者仅放行宿主机 watchdog 系统通道与 human，hc 终端内代理一律拒绝。
if (opts.sessionScoped || opts.boundNativeId || opts.urgent) {
  const scopedAllowed = !detected.inHc && (fromRole === 'watchdog' || fromRole === 'human');
  if (!scopedAllowed) {
    fail(2, `权限越界：--session-scoped / --bound-native-id / --urgent 仅供 watchdog 系统通道与宿主机 human（当前${detected.inHc ? `为 hc 终端内代理 "${fromRole}"` : `身份 "${fromRole}"`}）`);
  }
}

// ---------- 强类型协议校验与线格式合成 ----------
const proto = buildProtocolMessage({
  root,
  mode: roster.mode || 'M',
  fromRole,
  toRole,
  fromPosition,
  toPosition,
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

// ---------- 旧参数：已由邮局接管，保留解析、提示并忽略 ----------
if (opts.clearDraft || opts.force) {
  console.log('ℹ --clear-draft / --force 已由邮局接管，参数无效（清空与草稿守卫由投递员暂存流程负责）');
}

// ---------- --bypass-rotate-queue 权限检查（不变）：仅 watchdog 系统通道与宿主机 human；通过时置 system ----------
let systemLetter = false;
if (opts.bypassRotateQueue) {
  const bypassAllowed = !detected.inHc && (fromRole === 'watchdog' || fromRole === 'human');
  if (!bypassAllowed) {
    fail(2, `权限越界：--bypass-rotate-queue 仅供 watchdog 系统通道与宿主机 human 穿透新生信箱（当前${detected.inHc ? `为 hc 终端内代理 "${fromRole}"` : `身份 "${fromRole}"`}），D-014：正常新生期间严禁其他 Agent 打断`);
  }
  systemLetter = true;
}

// ---------- 统一传输适配探测（lock 只读沙箱走 Unix socket JSON-RPC；仅用于在场提示） ----------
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

// ---------- 邮局入队（D-022 第 3 条）：校验全部通过 → 原子落盘 0 秒返回信件 ID ----------
let mail;
try {
  mail = enqueueMail(root, {
    from: fromRole,
    to: toRole,
    type: opts.type ?? null,
    system: systemLetter,
    signed,
    sessionScoped: Boolean(opts.sessionScoped),
    boundNativeId: normalizeNativeId(opts.boundNativeId),
    urgent: Boolean(opts.urgent),
  });
} catch (e) {
  fail(4, `邮局入队失败：${e.message}`);
}
console.log(`✉ 已投入邮局：${mail.id}${mail.deduped ? '（命中去重，复用既有信件）' : ''}`);

// 终端不在场只提示（留局交投递员门禁与看门狗复活，不投不丢），不再退出 4
try {
  const info = await getTermInfo(target.hcTerm);
  if (!info || info.error || info.state !== 'live') {
    console.log(`⚠ 终端 "${target.hcTerm}"（职位 ${toRole}）当前不在场：信件留局，投递员按门禁留候，看门狗复活后自动投递`);
  }
} catch { /* 在场提示失败不影响入队结果 */ }

// ---------- --wait：轮询信件状态（delivered → 0 ｜ dead → 4 ｜ 超时 → 0 仍在排队） ----------
if (opts.wait) {
  const deadline = Date.now() + MAIL_WAIT_MS();
  for (;;) {
    const record = readMail(root, toRole, mail.id);
    if (record?.state === 'delivered') {
      console.log(`✓ 信件 ${mail.id} 已投递 → ${toRole}`);
      process.exit(0);
    }
    if (record?.state === 'dead') {
      fail(4, `✗ 信件 ${mail.id} 已入死信盒（原因 ${record.deadReason || '?'}）；宿主机可用 node scripts/mail.mjs retry ${toRole} ${mail.id} 重投`);
    }
    const remain = deadline - Date.now();
    if (remain <= 0) break;
    sleep(Math.min(MAIL_POLL_MS(), remain));
  }
  console.log(`⏳ 等待超时（${Math.round(MAIL_WAIT_MS() / 1000)} 秒），信件 ${mail.id} 仍在排队（投递员按门禁分批投递），本命令先行退出`);
}
process.exit(0);
