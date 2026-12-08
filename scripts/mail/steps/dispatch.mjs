// 邮局步骤层：通道分派与统一锁屏投递（阶段 092 S3：旧 socket / PTY 实现已迁至 mail/channels/）。
// 依赖方向（单向 DAG）：constants → steps/{identity,lock,screen,confirm,stash} → 本文件 → flow.mjs → courier.mjs。
// 通道行为一律由配置（`[engine.mail]` + 通道 `meta`）驱动；本文件与 mail/* 不得出现引擎名字面量。
import { existsSync } from 'node:fs';
import { join } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import {
  appendMailLog, applyHold, listQueue, readMail, settleMail,
} from '../../mail.mjs';
import { getEngineSpec, getMailSpec, loadEngines } from '../../engines.mjs';
import { isRoleRotating } from '../../rotate.mjs';
import {
  appendHoldLogOnce, DELIVER_LOCK_TTL_MS, markLettersNotified, nextNotificationId, queuedLetter, recordNotifyTrail,
  sanitizeReasonCode, trailFor, transitionQueued,
} from '../constants.mjs';
import { checkGate, isTerminalCircuitOpen, runHcAsync } from './identity.mjs';
import { createPaneLockSession, deliverBatchPty } from '../channels/pty.mjs';
import { readScreenPair } from './screen.mjs';
import { composeNotifyText } from './confirm.mjs';
import { probeSlashEmptyBox } from './slash-probe.mjs';

/** 仅当信仍在 queue/ 未读时才允许转死信（no_route 等后置结算）；已读/已死返回 null。 */
export function settleQueuedDead(root, role, id, patch = {}) {
  if (!queuedLetter(root, role, id)) return null;
  return settleMail(root, role, id, patch, 'dead');
}

export function rotatingStateSafe(root, role, labels) {
  try { return isRoleRotating(root, role, labels ?? {}) ; } catch { return null; }
}

// ---------- 旧通道实现的兼容出口（真实实现已迁至 channels/） ----------

/** 从配置推导「非 PTY 便捷通道」名（engines.json [engine.mail].adapter，代码零引擎名）。 */
function configuredAdapterNames() {
  const out = [];
  try {
    for (const spec of Object.values(loadEngines().engines ?? {})) {
      const adapter = spec?.mail?.adapter;
      if (typeof adapter !== 'string') continue;
      const name = adapter.trim();
      if (name !== '' && name !== 'pty' && !out.includes(name)) out.push(name);
    }
  } catch { /* 配置不可读：无便捷通道 */ }
  return out;
}

/**
 * 兼容出口：旧 socket 发送器（.mjs 调用方按名字使用，真实实现位于 channels/）。
 * 按配置名动态加载通道，绝不在此文件写死任何通道/引擎名；优先选择确实导出该发送器的通道。
 */
export async function claudeSocketSendViaProc(ctx, term, text, opts = {}) {
  for (const adapter of configuredAdapterNames()) {
    let plugin = null;
    try { plugin = await loadChannelPlugin(adapter); } catch { plugin = null; }
    const send = plugin?.claudeSocketSendViaProc;
    if (typeof send === 'function') return send(ctx, term, text, opts);
  }
  return { ok: false, reason: 'channel_missing' };
}

/**
 * 调用方/单测透传的 `[engine.mail]` 覆盖（ctx.mailSpecOverride 可为对象或 (engine) => 对象）：
 * 未提供返回 null，调用方回落 engines.json。零引擎名判断。
 */
export function resolveCtxMailSpec(ctx, engine) {
  const override = ctx?.mailSpecOverride;
  if (typeof override === 'function') {
    try {
      const spec = override(String(engine ?? ''));
      return isPlainObject(spec) ? spec : null;
    } catch { return null; }
  }
  return isPlainObject(override) ? override : null;
}

/**
 * 门禁是否需要读屏（纯配置解析，零引擎名字面量）：
 * - 无 `channels` / 无活动通道 → true（沿用旧门禁，读屏兜底）；
 * - 存在至少一个活动通道且其 `meta.needs` 不含 'screen' → false（该道不依赖读屏即可投递）；
 * - 所有活动通道都声明了 'screen' → true。
 * `support === 'no'` / `enabled === false` 的道不计入活动通道（与通道循环同一口径）。
 */
export async function engineRequiresGateScreen(engine, { mailSpec, channelsDir, loader } = {}) {
  let channels = [];
  try {
    const mail = engineMailConfig(engine, mailSpec);
    if (!Array.isArray(mail.channels) || mail.channels.length === 0) return true;
    channels = await resolveEngineMailChannels(engine, { mailSpec: mail, channelsDir, loader });
  } catch { return true; }
  if (channels.length === 0) return true;
  for (const entry of channels) {
    const needs = Array.isArray(entry?.meta?.needs) ? entry.meta.needs : [];
    if (!needs.includes('screen')) return false;
  }
  return true;
}

/**
 * 旧批量投递入口（079–090 兼容）：配置了 `channels` 一律走统一通道循环；
 * 只有读到旧配置（无 channels）时才按旧 adapter 选择 socket 适配器并在失败后回退 PTY。
 */
export async function deliverBatch(ctx, member, letters, opts = {}) {
  const role = member?.role;
  if (!role || !Array.isArray(letters) || letters.length === 0) {
    return { role: role ?? null, outcome: 'empty', notified: [] };
  }
  // S6（AT9）：同信箱已有系统通知停等（框内可能残留半截通知）时，任何批次都不得触框。
  // deliverSystemNow 新信路径已提前并入同一 hold；此处兜住其它调用方，绝不让碎片进 PRESEND/暂存。
  let heldSystem = [];
  try {
    const ids = new Set(letters.map((l) => l.id));
    heldSystem = listQueue(ctx.root, role).filter((l) => !ids.has(l.id)
      && (l.holdReason === 'system_notify_failed' || l.holdReason === 'system_notify_manual'));
  } catch { heldSystem = []; }
  if (heldSystem.length > 0) {
    const reason = String(heldSystem[0].holdReason);
    for (const l of letters) {
      if (l.system !== true || l.state !== 'queued') continue;
      try { applyHold(ctx.root, role, l.id, { reason, now: ctx.now() }); } catch { /* ignore */ }
    }
    return { role, outcome: 'held', hold: reason, notified: [], systemHeld: heldSystem.length };
  }
  const explicitSpec = isPlainObject(opts.mailSpec) ? opts.mailSpec : resolveCtxMailSpec(ctx, member.engine);
  const mailSpec = engineMailConfig(String(member.engine ?? ''), explicitSpec);
  if (Array.isArray(mailSpec.channels) && mailSpec.channels.length > 0) {
    return deliverBatchUnified(ctx, member, letters, mailSpec, opts);
  }
  const spec = getMailSpec(String(member.engine ?? ''));
  const adapter = String(spec?.adapter ?? '');
  if (adapter !== '' && adapter !== 'pty') {
    let plugin = null;
    try { plugin = await loadChannelPlugin(adapter); } catch { plugin = null; }
    const legacy = plugin?.deliverBatchClaudeSocket;
    if (typeof legacy === 'function') return legacy(ctx, member, letters, spec, opts);
    const generic = plugin?.deliverBatch;
    if (typeof generic === 'function') return generic(ctx, member, letters, spec, opts);
  }
  return deliverBatchPty(ctx, member, letters, spec, opts);
}

/**
 * 统一通道循环投递（生产三入口共用）：入口核验 → I-208 通知 → 单一锁屏逐道尝试 →
 * 失败退队/重试/卡信。全部驱动自 `[engine.mail] channels` 与通道 `meta`，零引擎名字面量。
 */
async function deliverBatchUnified(ctx, member, letters, mailSpec, opts = {}) {
  const root = ctx.root;
  const role = String(member?.role ?? '');
  const engine = String(member?.engine ?? '');
  // a. 入口核验：只投仍在 queue/ 的普通未读信（claimed/sending/escalated/系统停等一律跳过）。
  const queueIds = new Set(listQueue(root, role).map((l) => String(l.id ?? '')));
  const pending = [];
  const seen = new Set();
  for (const raw of letters) {
    const id = String(raw?.id ?? '');
    if (!id || seen.has(id) || !queueIds.has(id) || !queuedLetter(root, role, id)) continue;
    seen.add(id);
    const cur = readMail(root, role, id);
    if (!cur) continue;
    if (['claimed', 'sending', 'escalated', 'delivered', 'dead'].includes(String(cur.state ?? ''))) continue;
    if (cur.holdReason === 'system_notify_failed' || cur.holdReason === 'system_notify_manual') continue;
    pending.push(cur);
  }
  if (pending.length === 0) return { role, outcome: 'empty', notified: [] };
  // b. I-208 通知文案（无封数；空信箱不产生假通知）与统一 payload。
  const notificationId = opts.notification?.id ? String(opts.notification.id) : nextNotificationId(ctx.now());
  const text = composeNotifyText(listQueue(root, role).length, notificationId, { root });
  if (!text) return { role, outcome: 'empty', notified: [] };
  const payload = {
    kind: 'mail-notify',
    text,
    notificationId,
    letterId: pending[0].id,
    letterIds: pending.map((l) => l.id),
    systemOnly: pending.every((l) => l.system === true),
  };
  // c. 通道 ctx：projectRoot + 异步 hc（经单终端熔断器；兼容注入的同步 ctx.hc / ctx.hcAsync）。
  // 包装函数打标：runHcAsync 见到它时只委托不复记，保证同一次 read/get 只记一次熔断。
  const channelHcAsync = (args, ms) => runHcAsync(ctx, args, ms);
  channelHcAsync.codinghubChannelHcAsync = true;
  const channelCtx = {
    ...ctx,
    projectRoot: ctx.projectRoot ?? ctx.root,
    hcAsync: channelHcAsync,
  };
  const loader = typeof ctx.channelLoader === 'function' ? ctx.channelLoader : null;
  // d/e. 单锁屏逐道投递；singleRound=true 每次 tick 只跑一轮，失败按盘上 attempts 退队或卡信。
  const rounds = await runUnifiedDeliveryRounds(ctx, member, payload, {
    ...opts,
    mailSpec,
    role,
    letters: pending,
    channelCtx,
    singleRound: true,
    ...(loader ? { loader } : {}),
    ...(ctx.channelsDir ? { channelsDir: ctx.channelsDir } : {}),
  });
  if (rounds.outcome === 'queued') {
    const channel = String(rounds.channel ?? '');
    // f. 通知成功：先写通知身份与通道成功轨迹；notified 审计由 markLettersNotified 在
    //    firstNotify 时写唯一一行（I-143），重复通知只递增 notificationCount。信件仍留 queue 等 read。
    markLettersNotified(root, role, pending, {
      now: ctx.now(), via: channel, notificationId, term: member.hcTerm, engine,
      logReason: channel ? `${channel}:${notificationId}` : notificationId,
    });
    recordNotifyTrail(root, role, pending, channel);
    return {
      role,
      outcome: 'notified',
      adapter: channel,
      via: channel,
      channel,
      receipt: rounds.receipt ?? null,
      attempts: rounds.attempts ?? [],
      lockCount: rounds.lockCount ?? 0,
      notified: pending.map((l) => l.id),
      notificationId,
    };
  }
  // g. 全部失败：留局或已升级卡信（attempts/lockCount 透出供调用方观测）。
  return {
    role,
    outcome: rounds.escalated ? 'escalated' : 'held',
    hold: rounds.reason ?? rounds.holdReason ?? null,
    escalated: Boolean(rounds.escalated),
    attempts: rounds.attempts ?? [],
    lockCount: rounds.lockCount ?? 0,
    notified: [],
  };
}

/**
 * 080 F1（C097）：带预定目标的信按目标独立投递。
 * 门禁、批次与通道适配器一律按信件落盘的 targetTerm/targetEngine 重判（checkGate 会解析地址并读屏），
 * 绝不回落到 roster 默认窗格；无目标 legacy 信仍走 runCourierTick 原路径。
 */
export async function deliverTargetedBatch(ctx, member, target, letters) {
  const root = ctx.root;
  const role = member.role;
  const paneMember = {
    ...member,
    ...(target.term ? { hcTerm: String(target.term) } : {}),
    ...(target.engine ? { engine: String(target.engine) } : {}),
  };
  const targetInfo = { targetTerm: String(paneMember.hcTerm ?? ''), targetEngine: String(paneMember.engine ?? '') };
  const markHold = (list, reason) => {
    for (const l of list) {
      try {
        // I-142：指定窗格 hold 与 legacy 同口径——写 holdSince、同因零重复日志，进入 30/60 分钟链。
        applyHold(root, role, l.id, { reason, now: ctx.now() });
      } catch { /* ignore */ }
    }
  };
  const explicitSpec = resolveCtxMailSpec(ctx, paneMember.engine);
  const requireScreen = await engineRequiresGateScreen(String(paneMember.engine ?? ''), {
    ...(explicitSpec ? { mailSpec: explicitSpec } : {}),
    ...(ctx.channelsDir ? { channelsDir: ctx.channelsDir } : {}),
    ...(typeof ctx.channelLoader === 'function' ? { loader: ctx.channelLoader } : {}),
  });
  const gate = await checkGate(ctx, paneMember, { systemOnly: false, letters, requireScreen });
  if (gate.dead === 'no_route') {
    for (const l of letters) {
      try {
        if (settleQueuedDead(root, role, l.id, { state: 'dead', deadReason: 'no_route' })) {
          appendMailLog(root, role, 'dead', { from: l.from ?? '', to: role, id: l.id, reason: 'no_route' });
        }
      } catch { /* ignore */ }
    }
    return { role, outcome: 'dead', reason: 'no_route', count: letters.length, ...targetInfo };
  }
  // C097 P1-1：D2-5 重生门只在门禁未命中其它致命 hold 时生效（D3 / C154 二.1 起暂停/看门狗异常
  // 也会先返回 hold，同时 out.rotating 为真；此时普通/非 rotate 信必须按 fatalHold 留局，不能被
  // rotating 过滤改写 hold 原因）。blocked 等其他门仍由 fatalHold 拦截。
  const fatalHold = gate.hold && gate.hold !== 'rotating' ? gate.hold : null;
  if (fatalHold) {
    markHold(letters, fatalHold);
    return { role, outcome: 'held', hold: fatalHold, count: letters.length, ...targetInfo };
  }
  const heldRotating = [];
  let deliverable = letters;
  if (gate.rotating) {
    heldRotating.push(...deliverable.filter((l) => l.system !== true));
    deliverable = deliverable.filter((l) => l.system === true);
    for (const l of heldRotating) {
      try {
        // I-142：rotating hold 同样走 applyHold（写 holdSince、同因去重、可升级）。
        applyHold(root, role, l.id, { reason: 'rotating', now: ctx.now() });
      } catch { /* ignore */ }
    }
    if (deliverable.length === 0) return { role, outcome: 'held', hold: 'rotating', count: heldRotating.length, ...targetInfo };
  }
  // C109：一条通知覆盖全部未读；不再按正文封数/字节拆批。
  const take = deliverable;
  const finalMember = {
    ...paneMember,
    hcTerm: gate.term || paneMember.hcTerm,
    ...(gate.status?.state ? { hcState: String(gate.status.state) } : {}),
  };
  const batchResult = await deliverBatch(ctx, finalMember, take, {
    notification: { count: listQueue(root, role).length, id: nextNotificationId(ctx.now()) },
  });
  return {
    ...batchResult,
    count: take.length,
    leftQueued: 0,
    heldRotating: heldRotating.length,
    gateHold: null,
    gateHeldCount: 0,
    gateHeldOthers: 0,
    targetTerm: String(finalMember.hcTerm ?? ''),
    targetEngine: String(finalMember.engine ?? ''),
  };
}

// ---------- 通道接口：插件加载 / 参数合并 / 步骤组装 / 分派（阶段 092 S2） ----------
//
// 全部驱动自配置（`[engine.mail]` 与通道 `meta`），代码里不写死任何具体通道的行为。
// 三条接口契约（与 `scripts/mail/channels/<通道>.mjs` 一致）：
//   probe(ctx, member, params) → { ok, reason? }
//   deliver(ctx, member, payload, params) → { outcome: 'queued' | 'rejected' | 'unknown', receipt?, reason? }
//   inject(engine, launchPath, params) → { argv, env, files }

const CHANNEL_NAME_RE = /^[A-Za-z0-9][A-Za-z0-9_-]*$/;
const DEFAULT_CHANNELS_DIR = fileURLToPath(new URL('../channels/', import.meta.url));
const DEFAULT_ACK_TIMEOUT_MS = 5000;
const DEFAULT_RETRY_WAIT_MS = 3000;
const DEFAULT_MAX_FAIL_ROUNDS = 3;
// 能承载 raw-command（按键/读屏类）的步骤名：只有声明了这些步骤的通道才允许发 raw-command。
const RAW_COMMAND_STEPS = new Set(['screen', 'typing']);
const channelPluginCache = new Map();

function isPlainObject(value) {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}

function positiveNumber(value, fallback) {
  const n = Number(value);
  return Number.isFinite(n) && n > 0 ? n : fallback;
}

/** 清空通道模块缓存（单测用）。 */
export function resetChannelPluginCache() {
  channelPluginCache.clear();
}

/** 通道名 → 模块绝对路径（通道名只许 [A-Za-z0-9_-]，防路径穿越）。 */
export function channelModulePath(channelName, channelsDir = DEFAULT_CHANNELS_DIR) {
  const name = String(channelName ?? '').trim();
  if (!CHANNEL_NAME_RE.test(name)) throw new Error(`通道名非法：${JSON.stringify(channelName)}`);
  return join(String(channelsDir || DEFAULT_CHANNELS_DIR), `${name}.mjs`);
}

/**
 * 动态加载通道插件并校验必需导出：`meta.name` / `meta.needs` 数组 / `meta.params` 对象 /
 * `probe` / `deliver` / `inject`。模块文件不存在返回 null（如尚未落盘的通道），带模块缓存。
 */
export async function loadChannelPlugin(channelName, { channelsDir = DEFAULT_CHANNELS_DIR } = {}) {
  const modulePath = channelModulePath(channelName, channelsDir);
  if (channelPluginCache.has(modulePath)) return channelPluginCache.get(modulePath);
  if (!existsSync(modulePath)) {
    channelPluginCache.set(modulePath, null);
    return null;
  }
  const mod = await import(pathToFileURL(modulePath).href);
  const problems = [];
  if (!isPlainObject(mod?.meta)) {
    problems.push('缺少 meta 对象');
  } else {
    if (typeof mod.meta.name !== 'string' || mod.meta.name.trim() === '') problems.push('meta.name 必须是非空字符串');
    if (!Array.isArray(mod.meta.needs)) problems.push('meta.needs 必须是数组');
    if (!isPlainObject(mod.meta.params)) problems.push('meta.params 必须是对象');
  }
  for (const fn of ['probe', 'deliver', 'inject']) {
    if (typeof mod?.[fn] !== 'function') problems.push(`${fn} 必须是函数`);
  }
  if (problems.length > 0) {
    throw new Error(`通道插件不合约（${modulePath}）：${problems.join('；')}`);
  }
  channelPluginCache.set(modulePath, mod);
  return mod;
}

/**
 * 用 `meta.params` 的 default 补全缺省字段，再叠加 TOML 配置（不改调用方对象）。
 * 未知键原样透传（严格性由配置校验器把关）；数组一律复制，避免共享 default 引用。
 */
export function mergeChannelParams(metaParams, rawConfig = {}) {
  const merged = {};
  for (const [key, spec] of Object.entries(isPlainObject(metaParams) ? metaParams : {})) {
    if (spec && Object.prototype.hasOwnProperty.call(spec, 'default')) {
      merged[key] = Array.isArray(spec.default) ? spec.default.slice() : spec.default;
    }
  }
  if (isPlainObject(rawConfig)) {
    for (const [key, value] of Object.entries(rawConfig)) {
      merged[key] = Array.isArray(value) ? value.slice() : value;
    }
  }
  return merged;
}

/** 引擎的 `[engine.mail]` 段：显式 mailSpec > engines.json 同名条目。 */
function engineMailConfig(engine, mailSpec) {
  if (isPlainObject(mailSpec) && (Array.isArray(mailSpec.channels) || isPlainObject(mailSpec.channel))) {
    return mailSpec;
  }
  const spec = getEngineSpec(String(engine ?? ''));
  return isPlainObject(spec?.mail) ? spec.mail : {};
}

/** 成员配置的全部通道名（含 disabled/support=no；双投清理要遍历其余通道）。 */
function configuredChannelNames(engine, mailSpec) {
  const mail = engineMailConfig(engine, mailSpec);
  if (!Array.isArray(mail.channels)) return [];
  const out = [];
  for (const raw of mail.channels) {
    if (typeof raw !== 'string') continue;
    const name = raw.trim();
    if (name && !out.includes(name)) out.push(name);
  }
  return out;
}

/**
 * 按配置解析引擎的活动通道：读 `mail.channels` 顺序与 `mail.channel.<name>` 参数，
 * 跳过 `support === 'no'` 与 `enabled === false` 的道，返回 `[{ name, plugin, meta, params }]`。
 * 尚未落盘的通道保留在列表里（plugin/meta 为 null），由分派器按失败尝试继续下一道。
 */
export async function resolveEngineMailChannels(engine, { mailSpec, channelsDir, loader } = {}) {
  const mail = engineMailConfig(engine, mailSpec);
  const names = Array.isArray(mail.channels) ? mail.channels : [];
  const channelConfigs = isPlainObject(mail.channel) ? mail.channel : {};
  const load = typeof loader === 'function' ? loader : loadChannelPlugin;
  const out = [];
  const seen = new Set();
  for (const rawName of names) {
    if (typeof rawName !== 'string' || rawName.trim() === '') continue;
    const name = rawName.trim();
    if (seen.has(name)) continue;
    seen.add(name);
    const rawConfig = isPlainObject(channelConfigs[name]) ? channelConfigs[name] : {};
    if (rawConfig.support === 'no' || rawConfig.enabled === false) continue;
    const plugin = await load(name, { channelsDir });
    const meta = isPlainObject(plugin?.meta) ? plugin.meta : null;
    const params = mergeChannelParams(meta?.params ?? null, rawConfig);
    out.push({ name, plugin, meta, params });
  }
  return out;
}

/**
 * `[engine.rotate].rawCommandChannels` 兜底通道解析（阶段 092 R1-2）：
 * 常规 `mail.channels` 都不接受 raw-command（清一色非键入通道）时，按键入类通道兜底发送 `/new` 等原始命令。
 * 与 `resolveEngineMailChannels` 的差异：**忽略** `[engine.mail.channel.<名>]` 的 `support = "no"` 限制
 * （该标只表示「普通投信不走本道」），但仍按其合法参数（ackTimeoutMs / visibleTimeoutMs 等）合并；
 * 显式 `enabled = false` 仍然尊重（彻底关闭）。全部参数来自配置，零通道/引擎名字面量。
 */
export async function resolveRawCommandFallbackChannels(engine, { rotateSpec, mailSpec, channelsDir, loader } = {}) {
  const rotate = isPlainObject(rotateSpec) ? rotateSpec : getEngineSpec(String(engine ?? ''))?.rotate;
  const names = Array.isArray(rotate?.rawCommandChannels) ? rotate.rawCommandChannels : [];
  if (names.length === 0) return [];
  const mail = engineMailConfig(engine, mailSpec);
  const channelConfigs = isPlainObject(mail.channel) ? mail.channel : {};
  const load = typeof loader === 'function' ? loader : loadChannelPlugin;
  const out = [];
  const seen = new Set();
  for (const rawName of names) {
    if (typeof rawName !== 'string' || rawName.trim() === '') continue;
    const name = rawName.trim();
    if (seen.has(name)) continue;
    seen.add(name);
    const rawConfig = isPlainObject(channelConfigs[name]) ? channelConfigs[name] : {};
    if (rawConfig.enabled === false) continue;
    let plugin = null;
    try { plugin = await load(name, { channelsDir }); } catch { plugin = null; }
    const meta = isPlainObject(plugin?.meta) ? plugin.meta : null;
    out.push({ name, plugin, meta, params: mergeChannelParams(meta?.params ?? null, rawConfig) });
  }
  return out;
}

/**
 * 按 `meta.needs` 组装锁屏之外的步骤清单（screen / stash / slashProbe 等）。
 * `slashProbe` 受 `mailSpec.slashProbe` 开关控制；raw-command 只允许声明了键入/读屏步骤的通道。
 */
export function assembleChannelSteps(meta, payload, { mailSpec } = {}) {
  const declared = Array.isArray(meta?.needs) ? meta.needs : [];
  const needs = [...new Set(declared.filter((need) => typeof need === 'string' && need.trim() !== '').map((need) => need.trim()))];
  const slashProbeEnabled = mailSpec?.slashProbe === true;
  const steps = needs.filter((step) => step !== 'slashProbe' || slashProbeEnabled);
  if (payload?.kind === 'raw-command') {
    const typingCapable = needs.some((step) => RAW_COMMAND_STEPS.has(step));
    if (!typingCapable) {
      return { allowed: false, reason: 'raw_command_requires_typing_channel', steps, needs };
    }
  }
  return { allowed: true, steps, needs };
}

/** 与 ackTimeoutMs 竞争：超时返回 { timedOut: true }；失败也不留未处理的 rejection。 */
function raceAck(promise, timeoutMs) {
  const timeout = Number.isFinite(Number(timeoutMs)) && Number(timeoutMs) > 0
    ? Number(timeoutMs)
    : DEFAULT_ACK_TIMEOUT_MS;
  let timer = null;
  // 不 unref：单测里事件循环上可能只剩这个定时器，unref 会让进程提前退出、等不到判败时限。
  const limit = new Promise((resolve) => {
    timer = setTimeout(() => resolve({ timedOut: true }), timeout);
  });
  const settled = Promise.resolve(promise).then(
    (value) => ({ timedOut: false, value }),
    (error) => ({ timedOut: false, error: error ?? new Error('deliver_failed') }),
  );
  return Promise.race([settled, limit]).finally(() => {
    if (timer) clearTimeout(timer);
  });
}

// ---------- 统一锁屏投递服务（阶段 092 S3 / AT4） ----------

/**
 * 挂窗格锁：生产走 lock 步骤（deliver 锁 + pty_lock 标签 + gate=locked）；
 * 单测可注入 `opts.lock` / `opts.unlock`，整轮只挂一次锁、只在整轮结束后解锁。
 */
async function openUnifiedPaneLock(ctx, member, payload, opts = {}) {
  if (typeof opts.lock === 'function') {
    const handle = await opts.lock(ctx, member, payload);
    let released = false;
    return {
      count: 1,
      unlock: async () => {
        if (released) return;
        released = true;
        if (typeof opts.unlock === 'function') await opts.unlock(ctx, member, handle);
        else if (typeof handle === 'function') await handle();
        else if (handle && typeof handle.unlock === 'function') await handle.unlock();
      },
    };
  }
  const term = String(member?.hcTerm ?? '');
  const role = String(member?.role ?? '');
  const systemOnly = opts.systemOnly === true || payload?.systemOnly === true;
  const letterId = payload?.letterId ?? payload?.notificationId ?? '';
  // 无终端/hc 的注入式 ctx（单测）没有可挂的 PTY 锁：退化为 gate 锁屏，仍保证整轮只锁一次。
  if (!ctx?.root || (typeof ctx?.hc !== 'function' && typeof ctx?.hcAsync !== 'function')) {
    let phased = false;
    try {
      ctx?.gate?.setPhase?.(term, 'locked', { until: ctx.now() + DELIVER_LOCK_TTL_MS });
      phased = true;
    } catch { /* gate 缺失不阻断 */ }
    let released = false;
    return {
      count: 1,
      unlock: async () => {
        if (released) return;
        released = true;
        if (!phased) return;
        try { ctx.gate.setPhase(term, '', {}); } catch { /* ignore */ }
      },
    };
  }
  const session = createPaneLockSession(ctx, {
    role, term, reason: `mail:${String(letterId)}`, message: '信件投递中', systemOnly,
  });
  const claim = await session.claim();
  if (!claim.ok) return { count: 0, error: sanitizeReasonCode(claim.error ?? 'lock_busy'), unlock: async () => {} };
  try {
    await session.observe();
    await session.lockPty();
  } catch (err) {
    try { await session.unlock(); } catch { /* ignore */ }
    return { count: 0, error: sanitizeReasonCode(err?.reason ?? err?.message ?? err), unlock: async () => {} };
  }
  let released = false;
  return {
    count: 1,
    unlock: async () => {
      if (released) return;
      released = true;
      try { await session.unlock(); } catch { /* ignore */ }
    },
  };
}

/**
 * 双投防护：任一道拿到 queued 后，遍历该成员配置的其余通道；凡导出 `removeSpoolEntry`
 * （如 Stop 钩子信筒）就按通知/信件 ID 清掉副本，避免钩子在回合结束时再次续投。
 */
async function cleanupSiblingSpools(ctx, member, payload, channels, engine, mailSpec, opts = {}) {
  const ids = new Set();
  if (Array.isArray(payload?.letterIds)) {
    for (const id of payload.letterIds) if (id != null && String(id) !== '') ids.add(String(id));
  }
  for (const key of ['letterId', 'notificationId']) {
    if (payload?.[key] != null && String(payload[key]) !== '') ids.add(String(payload[key]));
  }
  if (ids.size === 0) return { removed: 0, channels: [] };
  const byName = new Map((Array.isArray(channels) ? channels : []).map((entry) => [String(entry?.name ?? ''), entry]));
  const rawConfigs = isPlainObject(engineMailConfig(engine, mailSpec).channel)
    ? engineMailConfig(engine, mailSpec).channel
    : {};
  const cleaned = [];
  let removed = 0;
  for (const name of configuredChannelNames(engine, mailSpec)) {
    let entry = byName.get(name);
    if (!entry) {
      let plugin = null;
      try {
        plugin = typeof opts.loader === 'function'
          ? await opts.loader(name, { channelsDir: opts.channelsDir })
          : await loadChannelPlugin(name, { channelsDir: opts.channelsDir });
      } catch { plugin = null; }
      const raw = isPlainObject(rawConfigs[name]) ? rawConfigs[name] : {};
      entry = { name, plugin, params: mergeChannelParams(plugin?.meta?.params ?? null, raw) };
    }
    const plugin = entry?.plugin;
    if (!plugin || typeof plugin.removeSpoolEntry !== 'function') continue;
    const rawParams = isPlainObject(entry.params) ? entry.params : {};
    // 与 deliver 同一口径补齐 seatKey/projectRoot：信筒目录按这些参数定位，清副本必须同源。
    const params = {
      ...rawParams,
      seatKey: rawParams.seatKey || member?.seat || member?.role,
      projectRoot: rawParams.projectRoot || ctx?.projectRoot || '',
    };
    for (const id of ids) {
      try {
        const res = await plugin.removeSpoolEntry(ctx, member, id, params);
        if (res && res.removed === true) removed += 1;
      } catch { /* 清理失败不阻断投递（钩子自身幂等） */ }
    }
    cleaned.push(name);
  }
  return { removed, channels: cleaned };
}

/**
 * 通道参数补齐 seatKey/projectRoot；对自带严格 `validateParams` 且不识别控制键的通道退回归一化参数，
 * 保证旧通道合约不被额外键拒收（零引擎名判断）。
 */
function channelParamsWithControl(plugin, params, fallbackParams, member, channelCtx) {
  if (typeof plugin?.validateParams !== 'function') return params;
  try {
    const validated = plugin.validateParams(params);
    if (validated && validated.ok === true) return params;
  } catch { /* 校验器异常：按不支持控制参数处理 */ }
  return fallbackParams;
}

/** 判败时限内等待回执（可注入 opts.waitReceipt）：拿到 queued/receipt 才算数。 */
async function waitForReceipt(ctx, member, payload, attempt, params, opts) {
  if (typeof opts.waitReceipt !== 'function') return null;
  const ackTimeoutMs = positiveNumber(params?.ackTimeoutMs, DEFAULT_ACK_TIMEOUT_MS);
  const waited = await raceAck(
    Promise.resolve().then(() => opts.waitReceipt(ctx, member, { payload, attempt, params })),
    ackTimeoutMs,
  );
  if (waited.timedOut || waited.error !== undefined) return null;
  const value = isPlainObject(waited.value) ? waited.value : null;
  if (value?.outcome === 'queued' || value?.receipt != null) {
    return { outcome: 'queued', receipt: value?.receipt ?? null };
  }
  return null;
}

/**
 * 统一锁屏投递循环（邮局与 S5 重生 `/new` 共用）：
 *   1. 不分通道先挂窗格锁，直到整轮通道尝试结束才解锁（第一道失败转第二道中间绝不解锁）；
 *   2. 第一道 probe 不过 / deliver rejected ⇒ 立刻第二道；unknown / 无回执 ⇒ 在 ackTimeoutMs 内等回执，
 *      超时才走第二道；
 *   3. 任一道 queued ⇒ 清其余通道的信筒副本（双投防护）→ 解锁 → 返回 { outcome:'queued', ... }；
 *   4. 全部未 queued ⇒ 解锁 → 返回 { outcome:'failed', reason, attempts, lockCount:1, retryWaitMs, maxFailRounds }。
 */
export async function deliverWithUnifiedLock(ctx, member, payload, opts = {}) {
  const engine = String(member?.engine ?? opts.engine ?? '');
  const mailSpec = engineMailConfig(engine, opts.mailSpec);
  const channelCtx = isPlainObject(opts.channelCtx) ? opts.channelCtx : ctx;
  const explicitChannels = Array.isArray(opts.channels);
  let channels = explicitChannels
    ? opts.channels
    : await resolveEngineMailChannels(engine, { mailSpec, channelsDir: opts.channelsDir, loader: opts.loader });
  // R1-2：raw-command（/new 等）只走 `[engine.rotate].rawCommandChannels` 兜底；mail-notify 绝不读该配置。
  if (!explicitChannels && payload?.kind === 'raw-command') {
    const typingCapable = channels.some((entry) => assembleChannelSteps(entry?.meta ?? null, payload, { mailSpec }).allowed);
    if (!typingCapable) {
      try {
        const fallback = await resolveRawCommandFallbackChannels(engine, {
          mailSpec,
          channelsDir: opts.channelsDir,
          loader: opts.loader,
        });
        const known = new Set(channels.map((entry) => String(entry?.name ?? '')));
        for (const entry of fallback) {
          if (known.has(entry.name)) continue;
          known.add(entry.name);
          channels = [...channels, entry];
        }
      } catch { /* 兜底解析失败：按原通道集失败，交调用方回退 */ }
    }
  }
  const retryWaitMs = positiveNumber(opts.retryWaitMs ?? mailSpec?.retryWaitMs, DEFAULT_RETRY_WAIT_MS);
  const maxFailRounds = Math.max(1, Math.floor(positiveNumber(opts.maxFailRounds ?? mailSpec?.maxFailRounds, DEFAULT_MAX_FAIL_ROUNDS)));
  const attempts = [];
  let slashProbe = null;
  let slashProbeRan = false;
  let lastOutcome = null;
  let lastReason = null;
  let steps = [];
  let lock = null;
  let lockCount = 0;

  const fail = (reason, extra = {}) => ({
    outcome: 'failed', reason, attempts, lockCount, retryWaitMs, maxFailRounds, slashProbe, ...extra,
  });

  try {
    lock = await openUnifiedPaneLock(ctx, member, payload, opts);
    lockCount = lock.count;
    if (lock.error) return fail(lock.error);

    for (const entry of channels) {
      const name = String(entry?.name ?? '');
      const params = isPlainObject(entry?.params) ? entry.params : {};
      const effectiveParams = {
        ...params,
        seatKey: params.seatKey || member?.seat || member?.role,
        projectRoot: params.projectRoot || channelCtx?.projectRoot || '',
      };
      const assembled = assembleChannelSteps(entry?.meta ?? null, payload, { mailSpec });
      steps = assembled.steps;
      if (!assembled.allowed) {
        attempts.push({ channel: name, outcome: 'rejected', reason: assembled.reason, phase: 'gate' });
        lastOutcome = 'rejected';
        lastReason = assembled.reason;
        continue;
      }

      // 需读屏的通道（如键入类）：先做屏幕校验再 probe/deliver；
      // 熔断立即终止整轮（下道决不代跑），无输入框只淘汰本道，不影响其它不读屏通道。
      if (assembled.steps.includes('screen')) {
        const term = String(member?.hcTerm ?? member?.term ?? '');
        let scr = null;
        try { scr = await readScreenPair(channelCtx, term, engine); } catch { scr = { error: 'read_failed' }; }
        if (scr?.error === 'circuit_open' || isTerminalCircuitOpen(ctx, term)) {
          attempts.push({ channel: name, outcome: 'rejected', reason: 'circuit_open', phase: 'screen' });
          lastOutcome = 'rejected';
          lastReason = 'circuit_open';
          break;
        }
        const state = String(scr?.rec?.state ?? '');
        if (scr?.error || !['ready', 'draft', 'placeholder'].includes(state)) {
          attempts.push({ channel: name, outcome: 'rejected', reason: 'no_input_box', phase: 'screen' });
          lastOutcome = 'rejected';
          lastReason = 'no_input_box';
          continue;
        }
      }

      // 可选步骤：`/` 空框探针只在真正走到声明该步骤的通道时执行，同一把锁内至多 1 次；
      // 先行的不读屏硬通道命中/淘汰时零按键、零读屏，避免污染其它通道。
      if (assembled.steps.includes('slashProbe') && !slashProbeRan) {
        slashProbeRan = true;
        try {
          slashProbe = await probeSlashEmptyBox(ctx, member, { mailSpec, ...(opts.slashProbeOpts ?? {}) });
        } catch (err) {
          slashProbe = { skipped: false, ok: false, reason: sanitizeReasonCode(err?.message ?? err) };
        }
      }

      const plugin = entry?.plugin ?? null;
      if (!plugin || typeof plugin.probe !== 'function' || typeof plugin.deliver !== 'function') {
        attempts.push({ channel: name, outcome: 'rejected', reason: 'plugin_missing', phase: 'load' });
        lastOutcome = 'rejected';
        lastReason = 'plugin_missing';
        continue;
      }
      const dispatchParams = channelParamsWithControl(plugin, effectiveParams, params, member, channelCtx);

      let probed;
      try {
        probed = await plugin.probe(channelCtx, member, dispatchParams);
      } catch (err) {
        probed = { ok: false, reason: sanitizeReasonCode(err?.code ?? err?.message ?? err) };
      }
      if (!probed || probed.ok !== true) {
        const reason = sanitizeReasonCode(probed?.reason ?? 'probe_failed');
        attempts.push({ channel: name, outcome: 'rejected', reason, phase: 'probe' });
        lastOutcome = 'rejected';
        lastReason = reason;
        continue;
      }

      const baseAckTimeoutMs = positiveNumber(dispatchParams.ackTimeoutMs, DEFAULT_ACK_TIMEOUT_MS);
      // R1-2：raw-command（/new、/thinking）经 hc keys enter / editor ctrl+g 触发 herdr ~3s 键入回稳，
      // 放宽单次 raceAck 上限（至少 10s，保留 mail-notify 的严格 ackTimeoutMs 判败时限）。
      const ackTimeoutMs = payload?.kind === 'raw-command' ? Math.max(baseAckTimeoutMs, 10_000) : baseAckTimeoutMs;
      const deliverStartedAt = typeof ctx?.now === 'function' ? ctx.now() : Date.now();
      let delivered;
      try {
        delivered = plugin.deliver(channelCtx, member, payload, dispatchParams);
      } catch (err) {
        delivered = Promise.reject(err);
      }
      const raced = await raceAck(delivered, ackTimeoutMs);
      let outcome = null;
      let reason = null;
      let receipt = null;
      let attemptRecord = null;
      if (raced.timedOut) {
        outcome = 'unknown';
        reason = 'ack_timeout';
      } else if (raced.error !== undefined) {
        outcome = 'rejected';
        reason = sanitizeReasonCode(raced.error?.code ?? raced.error?.message ?? raced.error);
      } else {
        const res = isPlainObject(raced.value) ? raced.value : null;
        if (res?.outcome === 'queued') {
          outcome = 'queued';
          receipt = res.receipt ?? null;
        } else {
          outcome = res?.outcome === 'rejected' ? 'rejected' : 'unknown';
          reason = String(res?.reason ?? (outcome === 'rejected' ? 'rejected' : 'invalid_outcome'));
        }
        attemptRecord = res;
      }

      // unknown / 判败时限内未拿到回执：在 ackTimeoutMs 内等回执，超时才走下一道（中间不解锁）。
      if (outcome === 'unknown') {
        if (typeof opts.waitReceipt === 'function') {
          const waited = await waitForReceipt(channelCtx, member, payload, attemptRecord, { ...dispatchParams, ackTimeoutMs }, opts);
          if (waited) {
            outcome = 'queued';
            receipt = waited.receipt;
          } else {
            reason = 'ack_timeout';
          }
        } else {
          // 无回执探针：把判败时限剩余窗口等满，避免 unknown 立刻转下一道（AT4 判败时限语义）。
          const nowMs = typeof ctx?.now === 'function' ? ctx.now() : Date.now();
          const remaining = ackTimeoutMs - (nowMs - deliverStartedAt);
          if (remaining > 0) {
            const sleep = typeof opts.sleep === 'function'
              ? opts.sleep
              : typeof ctx?.sleep === 'function' ? (ms) => ctx.sleep(ms) : (ms) => new Promise((resolve) => setTimeout(resolve, ms));
            await sleep(remaining);
          }
          reason = 'ack_timeout';
        }
      }

      if (outcome === 'queued') {
        attempts.push({ channel: name, outcome: 'queued', phase: 'deliver', receipt });
        const spoolCleanup = await cleanupSiblingSpools(channelCtx, member, payload, channels, engine, mailSpec, opts);
        if (lock) { await lock.unlock(); lock = null; }
        return {
          outcome: 'queued', channel: name, receipt, attempts, lockCount, steps, slashProbe, spoolCleanup,
        };
      }
      attempts.push({ channel: name, outcome, reason, phase: 'deliver' });
      lastOutcome = outcome;
      lastReason = reason;
    }

    if (lock) { await lock.unlock(); lock = null; }
    if (lastReason === 'circuit_open') return fail('circuit_open');
    if (channels.length === 0) return fail('no_channels');
    return fail(lastReason ?? lastOutcome ?? 'rejected');
  } catch (err) {
    return fail(sanitizeReasonCode(err?.reason ?? err?.message ?? err));
  } finally {
    if (lock) {
      try { await lock.unlock(); } catch { /* ignore */ }
    }
  }
}

/**
 * 多轮失败进卡信计数：整轮失败 → 解锁回队（attempts+1 + holdReason）→ 等 retryWaitMs 后整轮重来；
 * 连续 maxFailRounds 轮失败 → 升级 escalated（holdReason/escalatedAt 落账，留 queue 等人工处置）。
 */
export async function runUnifiedDeliveryRounds(ctx, member, payload, opts = {}) {
  const engine = String(member?.engine ?? opts.engine ?? '');
  const mailSpec = engineMailConfig(engine, opts.mailSpec);
  const retryWaitMs = positiveNumber(opts.retryWaitMs ?? mailSpec?.retryWaitMs, DEFAULT_RETRY_WAIT_MS);
  const maxFailRounds = Math.max(1, Math.floor(positiveNumber(opts.maxFailRounds ?? mailSpec?.maxFailRounds, DEFAULT_MAX_FAIL_ROUNDS)));
  const role = String(member?.role ?? opts.role ?? '');
  const letters = Array.isArray(opts.letters) ? opts.letters : [];
  const letterIds = (letters.length > 0
    ? letters.map((l) => l?.id)
    : Array.isArray(payload?.letterIds) ? payload.letterIds : [])
    .filter((id) => typeof id === 'string' && id.length > 0);
  const sleep = typeof opts.sleep === 'function'
    ? opts.sleep
    : typeof ctx?.sleep === 'function' ? (ms) => ctx.sleep(ms) : (ms) => new Promise((resolve) => setTimeout(resolve, ms));
  const nowFn = typeof ctx?.now === 'function' ? () => ctx.now() : () => Date.now();
  const roundResults = [];
  let lockCount = 0;

  // 单轮模式（生产 tick 入口）：每轮 tick 只跑一次统一锁屏，不在这里等待 retryWaitMs / 阻塞事件循环。
  // 失败按盘上信件当前 attempts 决定退队（attempts+1）还是直接卡信（escalated）。
  if (opts.singleRound === true) {
    const result = await deliverWithUnifiedLock(ctx, member, payload, { ...opts, mailSpec });
    const lockCountOnce = Number(result.lockCount) || 0;
    if (result.outcome === 'queued') {
      return { ...result, rounds: 1, escalated: false, roundResults: [result], lockCount: lockCountOnce };
    }
    const reason = String(result.reason ?? 'delivery_failed');
    const now = nowFn();
    const attemptList = Array.isArray(result.attempts) ? result.attempts : [];
    const failedChannel = String(attemptList[attemptList.length - 1]?.channel ?? '');
    let escalated = 0;
    if (ctx.root && role) {
      for (const id of letterIds) {
        try {
          const cur = readMail(ctx.root, role, id);
          if (!cur || ['delivered', 'dead', 'escalated'].includes(String(cur.state ?? ''))) continue;
          const priorAttempts = Math.max(0, Number(cur.attempts) || 0);
          if (priorAttempts + 1 < maxFailRounds) {
            // 解锁已由本轮完成：退回 queue、累加失败次数并同步记录本轮失败通道轨迹。
            const patch = { attempts: priorAttempts + 1 };
            if (failedChannel) {
              patch.fallbackTrail = trailFor(ctx.root, role, cur, { channel: failedChannel, ok: false, reason });
            }
            applyHold(ctx.root, role, id, { reason, now, patch });
            continue;
          }
          // 已达连续失败上限：本轮回队即转 escalated（留 queue 等人工处置）。
          const merged = transitionQueued(ctx.root, role, id, {
            state: 'escalated', holdReason: reason, escalatedAt: now,
          });
          if (merged && String(merged.state) === 'escalated') {
            appendMailLog(ctx.root, role, 'escalated', { from: cur.from ?? '', to: role, id, reason });
            escalated += 1;
          }
        } catch { /* 单封失败不阻断 */ }
      }
    }
    return {
      ...result,
      outcome: escalated > 0 ? 'escalated' : 'failed',
      escalated: escalated > 0,
      holdReason: reason,
      rounds: 1,
      roundResults: [result],
      lockCount: lockCountOnce,
      retryWaitMs,
      maxFailRounds,
    };
  }

  for (let round = 1; round <= maxFailRounds; round += 1) {
    const result = await deliverWithUnifiedLock(ctx, member, payload, { ...opts, mailSpec });
    roundResults.push(result);
    lockCount += Number(result.lockCount) || 0;
    if (result.outcome === 'queued') {
      return { ...result, rounds: round, escalated: false, roundResults, lockCount };
    }
    const reason = String(result.reason ?? 'delivery_failed');
    const now = nowFn();
    let escalated = 0;
    if (ctx.root && role) {
      for (const id of letterIds) {
        try {
          const cur = readMail(ctx.root, role, id);
          if (!cur || ['delivered', 'dead', 'escalated'].includes(String(cur.state ?? ''))) continue;
          if (round < maxFailRounds) {
            // 两道都失败：解锁已由本轮完成；这里只把信退回队列并累加失败次数。
            applyHold(ctx.root, role, id, {
              reason, now, patch: { attempts: (Number(cur.attempts) || 0) + 1 },
            });
            continue;
          }
          const merged = transitionQueued(ctx.root, role, id, { state: 'escalated', holdReason: reason, escalatedAt: now });
          if (merged && String(merged.state) === 'escalated') {
            appendMailLog(ctx.root, role, 'escalated', { from: cur.from ?? '', to: role, id, reason });
            escalated += 1;
          }
        } catch { /* 单封失败不阻断 */ }
      }
    }
    if (round < maxFailRounds) {
      await sleep(retryWaitMs);
      continue;
    }
    return {
      ...result,
      outcome: escalated > 0 ? 'escalated' : 'failed',
      escalated: escalated > 0,
      holdReason: reason,
      rounds: maxFailRounds,
      roundResults,
      lockCount,
      retryWaitMs,
      maxFailRounds,
    };
  }
  return {
    outcome: 'failed', escalated: false, rounds: maxFailRounds, roundResults, lockCount, retryWaitMs, maxFailRounds,
  };
}

/**
 * 兼容入口（阶段 092 S2 语义）：统一锁屏编排后返回旧形状 { outcome, channel, receipt, attempts }。
 * 全部通道失败时按最后一道结果返回 rejected/unknown（旧调度器口径）。
 */
export async function dispatchPayloadViaChannels(ctx, member, payload, opts = {}) {
  const result = await deliverWithUnifiedLock(ctx, member, payload, opts);
  if (result.outcome === 'queued') {
    return {
      outcome: 'queued',
      channel: result.channel ?? null,
      receipt: result.receipt ?? null,
      attempts: result.attempts ?? [],
      steps: result.steps ?? [],
      lockCount: result.lockCount ?? 0,
    };
  }
  const last = Array.isArray(result.attempts) && result.attempts.length > 0
    ? result.attempts[result.attempts.length - 1]
    : null;
  return {
    outcome: last?.outcome === 'unknown' ? 'unknown' : 'rejected',
    channel: null,
    reason: result.reason ?? last?.reason ?? 'rejected',
    attempts: result.attempts ?? [],
    steps: result.steps ?? [],
    lockCount: result.lockCount ?? 0,
  };
}

export { appendHoldLogOnce, createPaneLockSession, deliverBatchPty, markLettersNotified, nextNotificationId, recordNotifyTrail };
