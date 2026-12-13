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
import { existsSync, readFileSync, writeFileSync, mkdirSync, statSync, readdirSync, realpathSync, renameSync, unlinkSync } from 'node:fs';
import { join, dirname, basename } from 'node:path';
import { homedir } from 'node:os';
import { spawn, spawnSync } from 'node:child_process';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { findProjectRoot, parseRoster, isContractClosed, isContractAssignedToSupervisor, updateRosterMember, upsertRosterSeatEnv } from './roster.mjs';
import { hc, hcCoreReachable, hcGet, stripAnsi } from './hc.mjs';
import { isMemberPaused, needsHeal, healMember, waitForEngineReady } from './revive.mjs';
import { getEngineSpec, getMailSpec, readPidRssMb, measureSessionStorage, extractIdFromArgv, readProcEnvVar, getHalfDeadRules, matchHalfDeadScreen, lookupNativeIdByEngine } from './engines.mjs';
import { readRotateSettings } from './rotate-config.mjs';
import { buildProtocolMessage, supervisorStageFiles } from './protocol.mjs';
import { recognizeInputRow } from './input-row.mjs';
import { enqueueMail, kickMail, listQueue, normalizeNativeId, readMail } from './mail.mjs';
import { isRoleRotating, readRotateLock, writeRotateLock, flushInboxQueue, setHcLifecycle, LIFECYCLE_LABEL } from './rotate.mjs';
import { assertNotInSubcli } from './identity.mjs';
import { reapSubcliJobs } from './subcli/runner.mjs';
import { gcProject } from './subcli/worktree.mjs';
import { assertWritableRoot } from './test-guard.mjs';

// 精确路径判定（非后缀）：单测 test-stage093.mjs 等通过 ESM import 引用本模块时必须零 tick 副作用。
export const IS_WATCHDOG_CLI = (() => {
  try {
    return Boolean(process.argv[1]) && existsSync(process.argv[1])
      && realpathSync(process.argv[1]) === realpathSync(fileURLToPath(import.meta.url));
  } catch { return false; }
})();

// CLI 上下文（模块导入态保持 null/false；tick 逻辑只能在 IS_WATCHDOG_CLI 分支内读取）。
let root = null;
let roster = null;
let IS_S_MODE = false;
let LEDGER = null;
let L = null;

if (IS_WATCHDOG_CLI) {
  assertNotInSubcli('watchdog.mjs');

  const argv = process.argv;
  root = argv.includes('--project-root')
    ? argv[argv.indexOf('--project-root') + 1]
    : findProjectRoot(null);
  if (!root || !existsSync(join(root, 'ledger', 'roster.md'))) {
    console.error('未找到项目根——请传 --project-root <dir>（或设置 CODINGHUB_PROJECT_ROOT）');
    process.exit(3);
  }
  assertWritableRoot(root, 'watchdog');
  roster = parseRoster(root, { defaultMode: 'M' });
  // 统一骨架：缺省 / 非显式 `mode: S` 一律按 `'M'` 运行（仅保留显式 S 遗留项目的兼容分支，不再静默退出）。
  const effectiveMode = roster.mode === 'S' ? 'S' : 'M';
  IS_S_MODE = effectiveMode === 'S';
  LEDGER = IS_S_MODE
    ? join(root, 'work', 'runtime', 'watchdog.md')
    : join(root, 'work', 'status', 'watchdog.md');
}
/** 085 S4（D6）：成员职位（v3.5 roster）；缺失时回落名字，兼容旧格式。 */
const memberPos = (m) => m?.position || m?.role;
const DEF = { suspiciousMin: 30, inquiryWindowMin: 10, workingTimeoutMin: 120, rssWarnMb: 2500, waitDefaultMin: 60 };
const NOW = Number(process.env.WATCHDOG_NOW_MS) || Date.now();
const USED_CORPSES = new Set(); // tick 内壳消费登记（防多席抢同一壳）
const MIN = 60000;
// 存储体积探测 /proc 根（默认真实 /proc；单测注入 WATCHDOG_PROC_ROOT 指向伪造目录树，零碰宿主会话数据）
const PROC_ROOT = process.env.WATCHDOG_PROC_ROOT || '/proc';
// S7-2 draft_stuck（D4）：同一草稿连续 N 轮不变 → 告警一次（契约固定 10）
const DRAFT_STUCK_ROUNDS = 10;
// 085 S3（D3 / AT6）：subcli 每日自动清理节流窗口（默认 24h；WATCHDOG_SUBCLI_GC_INTERVAL_MS 仅供测试微调）。
const SUBCLI_GC_INTERVAL_MS = (() => {
  const raw = Number(process.env.WATCHDOG_SUBCLI_GC_INTERVAL_MS);
  return Number.isFinite(raw) && raw > 0 ? raw : 24 * 60 * 60 * 1000;
})();

/**
 * D4 纯文本安全回退识别输入框草稿（S7-2 draft_stuck 专用；样式模式留给投递员，看门狗按纯文本口径：
 * 找不到引擎提示符 → gone；找到且非空 → draft，安全方向 typed=false）。返回 recognizeInputRow 形状或 null。
 */
function recognizePlainDraft(engine, plain) {
  try {
    const rec = recognizeInputRow(engine, null, plain ?? '');
    return rec && rec.state === 'draft' && rec.draftText ? rec : null;
  } catch { return null; }
}

/** I-118：敲门信状态描述（账本原因用）——已投 / 留局（hold:<reason>）/ 死信 / 未知。 */
function describeKnockLetter(role, letterId) {
  if (!letterId) return '敲门信投递结果未知';
  try {
    const rec = readMail(root, role, letterId);
    if (!rec) return '敲门信投递结果未知';
    if (rec.state === 'delivered') return '敲门信已投';
    if (rec.state === 'dead') return `敲门信死信（${rec.deadReason ?? '?'}）`;
    return `敲门信留局（hold:${rec.holdReason ?? 'queued'}）`;
  } catch { return '敲门信投递结果未知'; }
}

/**
 * I-118 复审窗口收口（idle/done/null 与 blocked 分支共用）：
 * lastActivityMs 已推进 → 复审通过清零（记「假闲置复审通过」）；窗口（inquiryWindowMin，默认 10min）到期
 * 仍未刷新 → 恰一次 false_idle 告警（leader 本人发 human），原因附敲门信状态（已投 / 留局 hold:* / 死信）。
 * 告警后同一段沉寂不再敲不再告警（idlePokeAlerted 锚）。
 */
function settleIdlePokeReview(o, st, L2) {
  if (st.idlePokeAt == null) return;
  const sfB = readRoleStatusFile(root, o.role);
  const activityMs = Math.max(sfB.mtimeMs || 0, readRoleActivityMs(root, o.role, null, memberPos(o)) || 0);
  if (activityMs > (st.idlePokeActivityMs ?? 0)) {
    st.idlePokeAt = null; st.idlePokeActivityMs = null; st.idlePokeLetterId = null; st.idlePokeAlerted = false;
    st.falseIdleMtimeMs = null; // I-118：复审通过清除 D2-4 / 门户消警标记
    ev(L2, `${o.role} 假闲置复审通过`, `敲门后心跳/交付已刷新（lastActivity 推进），视为在场`);
    return;
  }
  if (NOW - Number(st.idlePokeAt) >= L2.params.inquiryWindowMin * MIN && st.idlePokeAlerted !== true) {
    st.idlePokeAlerted = true;
    // I-118：到期告警写 falseIdleMtimeMs（D2-4 留局与门户告警活跃判定的事实源）；复审通过/working/活动刷新清零
    st.falseIdleMtimeMs = Number(st.idlePokeActivityMs) || 0;
    const ageMin = Math.round((NOW - (sfB.mtimeMs || NOW)) / MIN);
    ev(
      L2,
      `${o.role} 疑似假闲置（撞限流/异常退回空闲）`,
      `心跳「${(sfB.label || sfB.firstLine).slice(0, 40)}」已 ${ageMin}min 无活动；敲门复审 ${Math.round((NOW - Number(st.idlePokeAt)) / MIN)}min 无刷新——${describeKnockLetter(o.role, st.idlePokeLetterId)}`
    );
    sendTyped(memberPos(o) === 'leader' ? 'human' : 'leader', [
      '--type', 'watchdog_alert', '--code', 'false_idle', '--role', o.role, '--metric', `${ageMin}min`,
    ]);
  }
}

// ---------- 账本读写（继承 D-003 结构） ----------
function loadLedger() {
  let text = '';
  try { text = readFileSync(LEDGER, 'utf8'); } catch { /* 首次生成 */ }
  const params = { ...DEF };
  const pm = /suspiciousMin=(\d+)\s+inquiryWindowMin=(\d+)(?:\s+workingTimeoutMin=(\d+))?(?:\s+rssWarnMb=(\d+))?(?:\s+waitDefaultMin=(\d+))?/.exec(text);
  if (pm) {
    params.suspiciousMin = +pm[1]; params.inquiryWindowMin = +pm[2];
    if (pm[3] !== undefined) params.workingTimeoutMin = +pm[3];
    if (pm[4] !== undefined) params.rssWarnMb = +pm[4];
    if (pm[5] !== undefined) params.waitDefaultMin = +pm[5];
  }
  const wm = /\bwaitDefaultMin=(\d+)\b/.exec(text);
  if (wm) params.waitDefaultMin = +wm[1];
  const state = /^state:\s*(\w+)\s*$/m.exec(text)?.[1] ?? 'normal';
  let machine = {};
  try { machine = JSON.parse(/<!-- machine\n([\s\S]*?)\n-->/.exec(text)?.[1] ?? '{}'); } catch { /* 重置 */ }
  const events = text.split('\n').filter((l) => l.startsWith('| 2')).slice(0, 49); // 新在上(unshift)，保留最新 49 条
  return { params, state, machine, events, _startedStopped: state === 'stopped' };
}

function saveLedger(L) {
  assertWritableRoot(LEDGER, 'watchdog.saveLedger');
  // 在途 tick 防覆盖已停账本（C446 方案 B）：本轮启动时非 stopped、却在运行中被外部停用，跳过回写；
  // _startedStopped 为 watchdog-start 重启已停项目的合法迁移放行（stopped -> normal）。
  if (L.state !== 'stopped' && !L._startedStopped && existsSync(LEDGER)) {
    try {
      if (/^state:\s*stopped\b/m.test(readFileSync(LEDGER, 'utf8'))) return;
    } catch { /* 盘上账本不可读则照常落盘 */ }
  }
  const members = Object.entries(L.machine.members ?? {}).map(([k, v]) => `    "${k}": ${JSON.stringify(v)}`).join(',\n');
  // I-078：hcCoreDown 是机器级（非成员级）标记，须随账本持久化——供恢复首 tick 判定与 server.mjs::collectWatchdogAlerts 消警
  const hpOffset = Number.isInteger(L.machine.healthProbeOffset) && L.machine.healthProbeOffset >= 0
    ? L.machine.healthProbeOffset
    : null;
  const hpSuffix = hpOffset == null ? '' : `, "healthProbeOffset": ${hpOffset}`;
  // 085 S3（D3 / AT6）：subcli 每日清理的节流锚点必须跨 tick 持久化（否则每轮都重跑清理）。
  const subcliGcAt = Number.isFinite(L.machine.subcliGcAt) && L.machine.subcliGcAt > 0
    ? L.machine.subcliGcAt
    : null;
  const gcSuffix = subcliGcAt == null ? '' : `, "subcliGcAt": ${subcliGcAt}`;
  const machineJson = typeof L.machine.hcCoreDown === 'boolean'
    ? `{"hcCoreDown": ${L.machine.hcCoreDown}, "members":{\n${members}\n}${hpSuffix}${gcSuffix}}`
    : `{"members":{\n${members}\n}${hpSuffix}${gcSuffix}}`;
  const body = [
    '# watchdog 账本（程序独占写——agent 勿手编；human 可读）',
    '',
    '> v3.6（T020/T029/T034）：hc 状态机 + screenRules 兜底 + 假闲置交叉比对 + RSS 过载告警 + 对账自愈。参数（改本行即改本项目）：',
    `> params: suspiciousMin=${L.params.suspiciousMin} inquiryWindowMin=${L.params.inquiryWindowMin} workingTimeoutMin=${L.params.workingTimeoutMin} rssWarnMb=${L.params.rssWarnMb} waitDefaultMin=${L.params.waitDefaultMin}`,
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
  const tmp = join(dirname(LEDGER), `.watchdog.md.tmp-${process.pid}-${Date.now()}-${Math.random().toString(16).slice(2)}`);
  writeFileSync(tmp, body, 'utf8');
  try {
    renameSync(tmp, LEDGER);
  } catch (e) {
    try { unlinkSync(tmp); } catch { /* ignore */ }
    throw e;
  }
}

const sanitizeCell = (s) => String(s ?? '').replace(/[\r\n]+/g, ' ').replace(/\|/g, '｜').trim();
const ev = (L, event, detail) => {
  L.events.unshift(`| ${new Date(NOW).toLocaleString('sv').slice(0, 16)} | ${sanitizeCell(event)} | ${sanitizeCell(detail)} |`);
};

// ---------- 外部健康探测（084 D3）：读 health-probe.log 新增的卡死/重启/恢复行，按项目写账本事件 ----------
const HEALTH_PROBE_LOG = process.env.CODINGHUB_HEALTH_PROBE_LOG_FILE
  || join(homedir(), '.local', 'state', 'codinghub', 'health-probe.log');
const HEALTH_PROBE_PORT = (() => {
  const fromUrl = process.env.CODINGHUB_HEALTH_PROBE_URL;
  if (fromUrl) {
    try { return new URL(fromUrl).port || String(new URL(fromUrl).protocol === 'https:' ? 443 : 80); } catch { /* 回落默认端口 */ }
  }
  return process.env.INITIALIZER_PORT || process.env.PORTAL_PORT || '7320';
})();

/** 将探测日志行翻译为 leader 可读事件；非卡死/恢复行返回 null。 */
function describeHealthProbeLine(line) {
  if (line.includes('恢复') || line.includes('recovered')) {
    return `外部探测恢复（:${HEALTH_PROBE_PORT} 探测成功）`;
  }
  if (!line.includes('stuck=true')) return null;
  const fails = /\bfails=(\d+)\b/.exec(line)?.[1];
  const restart = /\brestart=(ok|fail|skipped|none)\b/.exec(line)?.[1] ?? 'none';
  let detail = `外部探测判定 :${HEALTH_PROBE_PORT} 卡死${fails ? `（连续 ${fails} 次）` : ''}`;
  if (restart === 'ok') detail += ' → 已自动重启';
  else if (restart === 'fail') detail += ' → 重启失败';
  else if (restart === 'skipped') detail += '（autoRestart=false，仅记录）';
  return detail;
}

/** 只消费 offset 之后的新行；首次无 offset 时读当前文件并落 offset，后续 tick 不重复记。 */
function readHealthProbeEvents(L) {
  let st;
  try { st = statSync(HEALTH_PROBE_LOG); } catch { return; } // 日志不存在：零副作用，保持既有 tick 行为
  if (!st.isFile()) return;
  let offset = Number.isInteger(L.machine.healthProbeOffset) && L.machine.healthProbeOffset >= 0
    ? L.machine.healthProbeOffset
    : 0;
  if (st.size < offset) offset = 0; // 已轮转（新文件更小）→ 从头读
  if (st.size <= offset) return;
  let buf;
  try { buf = readFileSync(HEALTH_PROBE_LOG).subarray(offset); } catch { return; }
  const lastNl = buf.lastIndexOf(0x0a);
  if (lastNl < 0) return; // 只消费完整行；半行留待下一 tick，避免并发追加时丢事件
  const text = buf.subarray(0, lastNl + 1).toString('utf8');
  for (const line of text.split('\n')) {
    if (!line.trim()) continue;
    const detail = describeHealthProbeLine(line);
    if (detail) ev(L, '外部健康探测', detail);
  }
  L.machine.healthProbeOffset = offset + lastNl + 1;
}

// ---------- 投递（结构化 --from watchdog --type ...；--bypass-rotate-queue 系统通道穿透新生信箱） ----------

/** 会话作用域告警码（C264）：仅这些 watchdog_alert 跟随收件人当前原生会话，普通告警/普通信不打标。 */
const SESSION_SCOPED_ALERT_CODES = new Set(['rotate_warn', 'rotate_retry', 'rotate_blocked', 'false_idle']);

/** 收件人当前原生会话 ID（roster 第 4 列；'—'/空一律 null）。 */
function nativeIdForRole(toRole, rosterArg = roster) {
  try {
    const member = (rosterArg?.members ?? []).find((m) => m.role === toRole || m.name === toRole);
    return normalizeNativeId(member?.nativeId);
  } catch { return null; }
}

/** 按信件类型/告警码生成结构化标（C264 + C266）：普通信一律 false/null。 */
function mailRoutingFlags(type, code, toRole, rosterArg = roster) {
  const urgent = type === 'watchdog_inquiry' || type === 'watchdog_alert';
  const sessionScoped = type === 'watchdog_inquiry'
    || (type === 'watchdog_alert' && SESSION_SCOPED_ALERT_CODES.has(String(code ?? '')));
  return { urgent, sessionScoped, boundNativeId: sessionScoped ? nativeIdForRole(toRole, rosterArg) : null };
}

/** sendTyped 的 M 模式旗标追加：urgent / sessionScoped / boundNativeId（仅非空时）。 */
function mailRoutingArgs(type, code, toRole, rosterArg = roster) {
  const flags = mailRoutingFlags(type, code, toRole, rosterArg);
  return [
    ...(flags.urgent ? ['--urgent'] : []),
    ...(flags.sessionScoped ? ['--session-scoped'] : []),
    ...(flags.boundNativeId ? ['--bound-native-id', flags.boundNativeId] : []),
  ];
}

/** S 模式允许账本之外入邮局的告警码（C077-A；093 R1-2 增补未读提醒 reconcile）。
 * rotate_blocked 等其余告警仍仅写账本，供门户通知 human。 */
export const S_MODE_MAIL_ALERT_CODES = new Set(['rotate_warn', 'rotate_retry', 'reconcile']);

// —— 阶段 105 S2：watchdog 真忙闲接入 ——
// 按相对路径懒加载 L1 herdr-client；安装态回退到 ~/.local/share/codinghub 下的分层内核。
// 加载结果（含失败）缓存于模块级变量，任何异常都安全降级为 hcState，绝不影响 watchdog 主流程。
let herdrClientForWatchdogPromise = null;
let capabilitiesForWatchdogPromise = null;

async function loadHerdrClientForWatchdog() {
  if (!herdrClientForWatchdogPromise) {
    herdrClientForWatchdogPromise = (async () => {
      const candidates = [];
      try {
        candidates.push(fileURLToPath(new URL('../core/l1/herdr-client.mjs', import.meta.url)));
      } catch { /* import.meta.url 异常时继续走安装态回退 */ }
      try {
        candidates.push(join(homedir(), '.local/share/codinghub/core/l1/herdr-client.mjs'));
      } catch { /* homedir 异常时仅保留相对路径候选 */ }
      for (const file of candidates) {
        try {
          if (!existsSync(file)) continue;
          return await import(pathToFileURL(file).href);
        } catch { /* 单个候选加载失败，继续尝试下一个 */ }
      }
      return null;
    })();
  }
  return herdrClientForWatchdogPromise;
}

async function loadCapabilitiesForWatchdog() {
  if (!capabilitiesForWatchdogPromise) {
    capabilitiesForWatchdogPromise = (async () => {
      const candidates = [];
      try {
        candidates.push(fileURLToPath(new URL('../core/l2/capabilities.mjs', import.meta.url)));
      } catch { /* import.meta.url 异常时继续走安装态回退 */ }
      try {
        candidates.push(join(homedir(), '.local/share/codinghub/core/l2/capabilities.mjs'));
      } catch { /* homedir 异常时仅保留相对路径候选 */ }
      for (const file of candidates) {
        try {
          if (!existsSync(file)) continue;
          return await import(pathToFileURL(file).href);
        } catch { /* 单个候选加载失败，继续尝试下一个 */ }
      }
      return null;
    })();
  }
  return capabilitiesForWatchdogPromise;
}

/**
 * 计算 watchdog 视角的有效忙闲态：herdr 原始状态 + 本机守望/子任务探针。
 * 仅在调用方判定需要时才触发（当前仅在 herdr working 态调用），模块不可用时原样返回 hcState。
 */
export async function resolveEffectiveStateForWatchdog(root, member, hcState, terminalObj = null) {
  try {
    const mod = await loadHerdrClientForWatchdog();
    if (!mod
      || typeof mod.probeProjectWatchAndSubcli !== 'function'
      || typeof mod.computeEffectiveState !== 'function') {
      return hcState;
    }

    const memberName = typeof member === 'string'
      ? member
      : (member?.name || member?.role || '');
    const probe = mod.probeProjectWatchAndSubcli(root, memberName);
    const engine = member && typeof member === 'object' ? member.engine : '';

    let terminal;
    if (terminalObj && typeof terminalObj === 'object') {
      terminal = {
        ...terminalObj,
        state: terminalObj.state || 'live',
        status: terminalObj.status,
      };
    } else {
      terminal = {
        state: 'live',
        status: hcState ? { state: hcState } : null,
      };
    }

    if (typeof terminal.status === 'string' && terminal.status) {
      terminal.status = { state: terminal.status };
    }

    const capsMod = await loadCapabilitiesForWatchdog();
    if (capsMod && typeof capsMod.engineUsesWatchIdleCorrection === 'function') {
      const statusApp = terminal.status && typeof terminal.status === 'object'
        ? terminal.status.app
        : '';
      let watchIdleCorrection = false;
      try {
        watchIdleCorrection = Boolean(
          (engine && capsMod.engineUsesWatchIdleCorrection(engine))
          || (statusApp && capsMod.engineUsesWatchIdleCorrection(statusApp)),
        );
      } catch { /* 能力目录异常时保持默认不纠偏 */ }
      return mod.computeEffectiveState(terminal, { ...probe, watchIdleCorrection });
    }

    return mod.computeEffectiveState(terminal, probe);
  } catch {
    return hcState;
  }
}

/** S 模式专用（079 S7 / C077-A）：把 rotate_warn / rotate_retry / reconcile 同款提示正文入邮局 system 信
 * （watchdog 发件人、system:true、正文与 buildProtocolMessage.signed 逐字一致）并写 .kick 唤醒投递员；
 * 投递经 D3 状态机享有暂存保障。投递/入局失败仅记 stderr 不崩溃；账本事件仍由调用点 ev() 负责。
 * 返回信件 ID（供 I-118 敲门信状态复审），构建失败返回 null。 */
function deliverAgentMail(toRole, typeArgs, ctx = {}) {
  const ctxRoot = ctx.root ?? root;
  const rosterArg = ctx.roster ?? roster;
  const getVal = (flag) => { const i = typeArgs.indexOf(flag); return i >= 0 ? typeArgs[i + 1] : null; };
  const code = getVal('--code');
  const proto = buildProtocolMessage({
    root: ctxRoot, fromRole: 'watchdog', toRole, type: 'watchdog_alert',
    code, role: toRole, metric: getVal('--metric'),
  });
  if (!proto.ok) {
    console.error(`S 模式 system 信构建失败（${toRole}）：${proto.error || '未知错误'}`);
    return null;
  }
  try {
    const flags = mailRoutingFlags('watchdog_alert', code, toRole, rosterArg);
    const { id } = enqueueMail(ctxRoot, {
      from: 'watchdog', to: toRole, type: 'watchdog_alert', system: true, signed: proto.signed,
      sessionScoped: flags.sessionScoped, boundNativeId: flags.boundNativeId, urgent: flags.urgent,
    });
    try { kickMail(ctxRoot, toRole); } catch { /* kick 失败不阻塞（服务端/watchdog tick 兑底） */ }
    return id;
  } catch (e) {
    console.error(`S 模式 system 信入局失败（${toRole}）：${String(e?.message ?? e).slice(0, 120)}`);
    return null;
  }
}

/** 按上下文构造投递函数（CLI tick 与模块导入态共用；ctx.root / ctx.isSMode 缺省回落 CLI 全局）。 */
function createSendTyped({ root: ctxRoot, isSMode = false, roster: rosterArg = roster } = {}) {
  return (toRole, typeArgs) => sendTypedWithContext(toRole, typeArgs, {
    root: ctxRoot ?? root, isSMode, roster: rosterArg,
  });
}

function sendTypedWithContext(toRole, typeArgs, { root: ctxRoot, isSMode, roster: rosterArg } = {}) {
  const projectRoot = ctxRoot ?? root;
  const sMode = isSMode ?? IS_S_MODE;
  if (process.env.WATCHDOG_NO_SEND) return console.log(`[NO_SEND] → ${toRole}: ${typeArgs.join(' ')}`);
  if (sMode || toRole === 'human') {
    console.log(`[报 human→账本] ${typeArgs.join(' ')}`);
    // S 模式下 rotate_warn / rotate_retry / reconcile 的收件方是目标代理自身：账本之外入邮局 system 信
    // （C077-A + 093 R1-2，投递员经 D3 暂存保障投递，C266 urgent 旁路 notified_unread；
    // rotate_blocked 等其余告警仍仅写账本，供门户通知 human）。
    if (sMode && toRole !== 'human') {
      const i = typeArgs.indexOf('--code');
      const code = i >= 0 ? typeArgs[i + 1] : null;
      if (S_MODE_MAIL_ALERT_CODES.has(code)) {
        return deliverAgentMail(toRole, typeArgs, {
          root: projectRoot, isSMode: sMode, roster: rosterArg, ledgerPath: LEDGER, now: NOW,
        });
      }
    }
    return null;
  }
  const cleanEnv = { ...process.env };
  delete cleanEnv.HC_TERMINAL_ID;
  const hereSend = join(dirname(fileURLToPath(import.meta.url)), 'send.mjs');
  const sendScript = existsSync(join(projectRoot, 'scripts', 'send.mjs')) ? join(projectRoot, 'scripts', 'send.mjs') : hereSend;
  // C264 + C266：watchdog 问询/告警按结构化标打标（普通信不打），供换会话时精确作废旧通知。
  const typeVal = (() => { const i = typeArgs.indexOf('--type'); return i >= 0 ? typeArgs[i + 1] : null; })();
  const codeVal = (() => { const i = typeArgs.indexOf('--code'); return i >= 0 ? typeArgs[i + 1] : null; })();
  const routingArgs = mailRoutingArgs(typeVal, codeVal, toRole, rosterArg);
  const r = spawnSync(process.execPath, [sendScript, toRole, '--from', 'watchdog', '--bypass-rotate-queue', '--project-root', projectRoot, ...typeArgs, ...routingArgs], {
    encoding: 'utf8', cwd: projectRoot, env: cleanEnv,
  });
  if (r.status !== 0) console.error(`告警投递失败（${toRole}）：${(r.stderr || '').trim()}`);
  // 079 S7（I-118）：send.mjs 入邮局 0 秒返回 `✉ 已投入邮局：<id>`——解析信件 ID 供敲门信状态复审。
  // C085：去重时 send.mjs 在同印后紧跟 `（命中去重，复用既有信件）`（无空格分隔），ID 只取到中文括号前。
  const m = /✉ 已投入邮局：([^\s（]+)/.exec(r.stdout || '');
  return m ? m[1] : null;
}

/** CLI tick 的默认投递入口（模块导入态不调用；由 createSendTyped 显式注入上下文）。 */
function sendTyped(toRole, typeArgs) {
  return sendTypedWithContext(toRole, typeArgs, { root, isSMode: IS_S_MODE, roster });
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
    sendTyped(memberPos(o) === 'leader' ? 'human' : 'leader', [
      '--type', 'watchdog_alert', '--code', 'rotate_blocked', '--role', o.role, '--metric', String(reason).slice(0, 48),
    ]);
  }
}

/** rotating 席新生接管：仅处理 preparing 超时三分支（force 硬切 / auto 同壳重试 / 重试耗尽切阻塞）。
 * 无锁或未超时一律不动作（等 rotate 进程自身推进或下轮 tick）。switching/awaiting_new 死锁不在此判
 * ——isRoleRotating 已将其合成为 rotating_blocked，由调用方切阻塞告警。 */
function takeoverRotating(o, st, L2, settings, membersList = []) {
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
      members: membersList,
      seatEnvs: roster.seatEnvs,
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

/** 体积阈值判定（D-014 / C231 缺口 C）：只按存储度量选择阈值，绝不写死引擎名单。
 * · 会话库度量 dbBytes（含 -wal）→ agyDbMb；同引擎旁路 jsonl → agyJsonlMb；
 * · 仅有 jsonlBytes → jsonlMb；
 * · 仅有 rssMb（只测 RSS 的引擎）→ zcodeRssMb。
 * 超标返回度量标签，否则 null。 */
function storageOverThreshold(_engine, s, settings) {
  if (!s) return null;
  const mb = 1024 * 1024;
  if (s.dbBytes != null) {
    if (s.dbBytes >= Number(settings.agyDbMb) * mb) return s.displayLabel;
    if (s.jsonlBytes != null && s.jsonlBytes >= Number(settings.agyJsonlMb) * mb) return s.displayLabel;
    return null;
  }
  if (s.jsonlBytes != null) {
    return s.jsonlBytes >= Number(settings.jsonlMb) * mb ? s.displayLabel : null;
  }
  if (s.rssMb != null) {
    return s.rssMb >= Number(settings.zcodeRssMb) ? s.displayLabel : null;
  }
  return null;
}

/**
 * 142 C-S3（I-339）：巡检时回填 `?` 原生会话编号。仅当成员 nativeId 为 `?`、终端存活且在跑
 * agent（未 needsHeal、有效 pid、非 rotating/rotating_blocked）时，以 strictProcUnique
 * 严格反查（只认进程实际打开的会话文件，唯一才返回）；命中后回写 `## 成员` 与
 * `## 席位环境` 两张表（席位环境须保留原 accountHome/instanceDir，非空才同步以防删行），
 * 并同步内存对象与账本事件。依赖函数均可注入便于单测。
 */
export function tryBackfillNativeId({
  root: rootArg,
  member,
  live,
  rosterSeatEnvs,
  roster: rosterArg = null,
  procRoot,
  onLog,
  updateMemberFn,
  upsertSeatEnvFn,
  lookupFn,
  ledger: ledgerArg = null,
  L: ledgerAlias = null,
} = {}) {
  const projectRoot = rootArg ?? root;
  const ledger = ledgerArg || ledgerAlias || null;
  if (!member || typeof member !== 'object') return { updated: false, reason: 'no_member' };
  const roleName = member.role || member.name || '';
  if (String(member.nativeId ?? '').trim() !== '?') return { updated: false, reason: 'not_question_mark' };
  if (!live || typeof live !== 'object' || live.error) return { updated: false, reason: 'not_live' };
  const pidNum = Number(live.fgPid || live.pid);
  if (!Number.isInteger(pidNum) || pidNum <= 0) return { updated: false, reason: 'no_pid' };
  const lifeFromLabels = live.labels?.[LIFECYCLE_LABEL] ?? member.labels?.[LIFECYCLE_LABEL] ?? member.rotState ?? null;
  if (lifeFromLabels === 'rotating' || lifeFromLabels === 'rotating_blocked') {
    return { updated: false, reason: 'rotating' };
  }
  if (projectRoot && roleName) {
    try {
      const rot = isRoleRotating(projectRoot, roleName, live.labels ?? {});
      if (rot === 'rotating' || rot === 'rotating_blocked') return { updated: false, reason: 'rotating' };
    } catch { /* 判定异常不放行回填外其余逻辑：保守跳过 */ return { updated: false, reason: 'rotating' }; }
  }
  try {
    if (needsHeal({ ...member, role: roleName || member.role, g: live }, projectRoot)) {
      return { updated: false, reason: 'needs_heal' };
    }
  } catch {
    return { updated: false, reason: 'needs_heal' };
  }
  const lookup = typeof lookupFn === 'function' ? lookupFn : lookupNativeIdByEngine;
  let res;
  try {
    res = lookup(member.engine, {
      pid: pidNum,
      fgPid: live.fgPid ?? null,
      termPid: live.pid ?? null,
      fgArgv: live.fgArgv,
      procRoot: procRoot || PROC_ROOT,
      strictProcUnique: true,
    });
  } catch (e) {
    return { updated: false, reason: 'lookup_error', how: String(e?.message ?? e) };
  }
  const found = res?.nativeId != null ? String(res.nativeId).trim() : '';
  if (!found || found === '?' || found === '—') {
    return { updated: false, reason: 'lookup_miss', how: res?.how ?? null };
  }
  const logFn = typeof onLog === 'function' ? onLog : () => {};
  const updateFn = typeof updateMemberFn === 'function' ? updateMemberFn : updateRosterMember;
  let upd;
  try {
    upd = updateFn(projectRoot, member.role || member.name, { nativeId: found }, logFn);
  } catch (e) {
    return { updated: false, reason: 'update_failed', how: String(e?.message ?? e) };
  }
  if (upd && upd.ok === false) return { updated: false, reason: 'update_failed', how: upd.error ?? null };

  let seatList = Array.isArray(rosterSeatEnvs) ? rosterSeatEnvs : null;
  if (!seatList && rosterArg && Array.isArray(rosterArg.seatEnvs)) seatList = rosterArg.seatEnvs;
  if (!seatList) {
    try { seatList = parseRoster(projectRoot).seatEnvs; } catch { seatList = []; }
  }
  const existing = seatList.find((s) => s && (s.name === roleName || s.name === member.name || s.role === roleName));
  const seatPathFilled = (v) => typeof v === 'string' ? (v.trim() !== '' && v.trim() !== '—' && v.trim() !== '-') : Boolean(v);
  let seatSynced = false;
  if (existing && (seatPathFilled(existing.accountHome) || seatPathFilled(existing.instanceDir))) {
    const upsertFn = typeof upsertSeatEnvFn === 'function' ? upsertSeatEnvFn : upsertRosterSeatEnv;
    try {
      const up = upsertFn(projectRoot, [{
        name: roleName || existing.name,
        engine: existing.engine || member.engine,
        nativeId: found,
        accountHome: existing.accountHome,
        instanceDir: existing.instanceDir,
      }]);
      seatSynced = !(up && up.ok === false);
    } catch {
      seatSynced = false;
    }
    existing.nativeId = found;
  }

  member.nativeId = found;
  if (rosterArg && Array.isArray(rosterArg.members)) {
    const rm = rosterArg.members.find((m) => m && (m.role === roleName || m.name === roleName || m.name === member.name));
    if (rm) rm.nativeId = found;
  }
  const detail = `? → ${found}（${res.how ?? ''}）`;
  if (ledger) {
    try { ev(ledger, `${roleName} 会话编号回填`, detail); } catch { /* ignore */ }
  } else {
    try { logFn(`${roleName} 会话编号回填`, detail); } catch { /* ignore */ }
  }
  return { updated: true, nativeId: found, how: res.how ?? null, seatSynced };
}

// ---------- 092 S3 / AT4：已送达未读超时提醒（默认 30 分钟，活参数） ----------

const DEFAULT_MAIL_UNREAD_ALERT_MS = 30 * 60_000;

/** 未读提醒时限活参数：MAIL_UNREAD_ALERT_MS（测试） → [engine.mail].unreadAlertMs → 30 分钟。 */
function resolveUnreadAlertMs(engine, env = process.env) {
  const fromEnv = Number(env?.MAIL_UNREAD_ALERT_MS);
  if (Number.isFinite(fromEnv) && fromEnv > 0) return fromEnv;
  const fromMailSpec = Number(getMailSpec(engine)?.unreadAlertMs);
  if (Number.isFinite(fromMailSpec) && fromMailSpec > 0) return fromMailSpec;
  const fromRaw = Number(getEngineSpec(engine)?.mail?.unreadAlertMs);
  if (Number.isFinite(fromRaw) && fromRaw > 0) return fromRaw;
  return DEFAULT_MAIL_UNREAD_ALERT_MS;
}

/**
 * 已送达未读超时提醒（092 S3 / AT4）：遍历非 human 成员信箱，取最早 notifiedAt 作未读窗口起点
 * （搭车新信/读走旧信都不重置起点），满时限后只提醒一次：
 *   ① 提醒收件人本人；② 通知 human（watchdog 账本事件 + 既有 human 提醒链）；
 *   ③ M 模式且收件人不是 leader 时同时知会 leader（避免给卡住的 leader 自己回投）。
 * 幂等键 `${role}:${earliestNotifiedAt}` 记在 watchdog 成员 state（随账本持久化）；
 * 信箱读空（已无 notifiedAt>0 信）时清除去重键，下一轮未读重新计时。
 * state 建议直接传 L.machine.members（成员状态映射）；异常一律收在单个成员内，不中断 tick。
 */
export function checkUnreadMailAlerts(root, roster, state, {
  now = Date.now(),
  env = process.env,
  sendTyped: send = null,
  notifyHuman = null,
  ev: recordEvent = null,
  L = null,
} = {}) {
  const out = { checked: 0, alerts: [] };
  const members = Array.isArray(roster?.members) ? roster.members : [];
  const stateMap = state && typeof state === 'object' ? state : {};
  const mode = roster?.mode === 'S' ? 'S' : 'M';
  // 未显式注入时按项目根 + 模式构造投递函数：模块导入态也能自洽工作（IS_WATCHDOG_CLI=false 零全局 root）。
  const sendFn = typeof send === 'function'
    ? send
    : createSendTyped({ root, isSMode: roster?.mode === 'S' });
  const leaderExists = members.some((m) => String(m?.role ?? '') === 'leader');
  for (const member of members) {
    const role = String(member?.role ?? '');
    if (!role || role === 'human') continue;
    out.checked += 1;
    try {
      const st = (stateMap[role] ??= {});
      let letters = [];
      // 读信箱异常（权限/IO）不得当成“读空”清掉去重键，留待下一 tick；只有确实无信才清。
      try { letters = listQueue(root, role); } catch { continue; }
      const unread = letters.filter((l) => Number(l.notifiedAt) > 0 && l.state !== 'dead' && l.state !== 'delivered');
      if (unread.length === 0) {
        // 读空/retry 清 notifiedAt：清去重键，之后新信到达重新计时。
        delete st.unreadMailAlertKey;
        delete st.unreadMailAlertAt;
        continue;
      }
      const currentEarliest = Math.min(...unread.map((l) => Number(l.notifiedAt)));
      const prior = Number(st.unreadMailAlertAt) || 0;
      // 同一未读窗口只保留最早起点：搭车新信不重置，读走最早信也不提前刷新。
      const earliestNotifiedAt = prior > 0 ? Math.min(prior, currentEarliest) : currentEarliest;
      st.unreadMailAlertAt = earliestNotifiedAt;
      const unreadAlertMs = resolveUnreadAlertMs(String(member?.engine ?? ''), env);
      if (now - earliestNotifiedAt < unreadAlertMs) continue;
      const key = `${role}:${earliestNotifiedAt}`;
      if (st.unreadMailAlertKey === key) continue;
      const minutes = Math.max(1, Math.round((now - earliestNotifiedAt) / 60_000));
      const detail = `未读信 ${role} 已送达未读超过 ${minutes}min（共 ${unread.length} 封，最早 ${new Date(earliestNotifiedAt).toISOString()}）——请尽快执行 codinghub mail read`;
      const sent = [];
      const alert = (to, metric) => {
        if (typeof sendFn !== 'function') return false;
        try {
          sendFn(to, ['--type', 'watchdog_alert', '--code', 'reconcile', '--role', role, '--metric', metric]);
          return true;
        } catch { return false; }
      };
      // ① 提醒对方一次（M 模式经 send.mjs；S 模式走账本/PTY 既有链路）。
      if (alert(role, `未读信超时 ${minutes}min，请 read`)) sent.push('role');
      // ② 通知 human：先写 watchdog 账本事件；再走 human 提醒链（测试可注入 notifyHuman）。
      if (typeof recordEvent === 'function') {
        try { recordEvent(L, '未读信超时提醒', detail); } catch { /* ignore */ }
      }
      if (typeof notifyHuman === 'function') {
        try {
          notifyHuman({ role, detail, earliestNotifiedAt, unreadAlertMs, count: unread.length });
          sent.push('human');
        } catch { /* 单通道失败不阻断其它提醒 */ }
      } else if (alert('human', `${role} 未读信超时 ${minutes}min`)) {
        sent.push('human');
      }
      // ③ M 模式：非 leader 的收件人同时知会 leader；leader 自己卡住绝不回投。
      if (mode === 'M' && role !== 'leader' && leaderExists && alert('leader', `未读信超时 ${role} ${minutes}min`)) {
        sent.push('leader');
      }
      st.unreadMailAlertKey = key;
      out.alerts.push({ role, earliestNotifiedAt, unreadAlertMs, count: unread.length, sent });
    } catch { /* 单个成员异常不影响其余成员与 tick */ }
  }
  return out;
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
  // C080（S7 第 7 条）解析容错：只取值开头的时间记号，忽略其后的空白、中英文括号注释与标点
  //（心跳里常见 `2026-11-30T18:50:11Z（S7长测窗口…）；` 这类尾随注释，不再因整值不匹配而按无 waiting_until 处理）。
  // 注意：不能先把标点统一替换成空格——那会把时间里的 `:` 一并吃掉（C080 回归抓到的真缺陷）。
  const raw = m[1].trim().replace(/^[`"'~约\s]+/, '');
  if (!raw) return null;

  const rel = /^\+(\d+(?:\.\d+)?)\s*(s|sec|secs|m|min|mins|minute|minutes|h|hr|hrs|hour|hours)\b/i.exec(raw);
  if (rel) {
    const n = Number(rel[1]);
    const u = rel[2].toLowerCase();
    const mult = u.startsWith('s') ? 1000 : u.startsWith('h') ? 3600_000 : MIN;
    return Number.isFinite(n) && n > 0 ? Math.trunc(anchorMs + n * mult) : null;
  }

  // 绝对时间：只匹配开头的日期/时间记号，尾随中文括号注释、`；` 等一律不参与解析。
  // N1（C086）：ISO 毫秒与紧随其后的时区必须保留（`.123Z` 不得被截断后按本地时间解析）。
  const dt = /^(\d{4})-(\d{2})-(\d{2})(?:[T\s]+(\d{1,2}):(\d{2})(?::(\d{2})(?:\.(\d+))?)?)?(?:\s*([Zz]|[+-]\d{2}:?\d{2}))?/.exec(raw);
  if (dt && dt[4] != null) {
    const fraction = dt[7] ? `.${dt[7]}` : '';
    if (dt[8]) {
      const tz = /^[+-]\d{4}$/.test(dt[8]) ? `${dt[8].slice(0, 3)}:${dt[8].slice(3)}` : dt[8];
      const parsed = Date.parse(`${dt[1]}-${dt[2]}-${dt[3]}T${dt[4]}:${dt[5]}:${dt[6] || '00'}${fraction}${tz}`);
      return Number.isFinite(parsed) ? parsed : null;
    }
    const ms = dt[7] ? Number(dt[7].padEnd(3, '0').slice(0, 3)) : 0;
    const t = new Date(Number(dt[1]), Number(dt[2]) - 1, Number(dt[3]), Number(dt[4]), Number(dt[5]), Number(dt[6] || 0), ms).getTime();
    return Number.isFinite(t) ? t : null;
  }

  const hm = /^(\d{1,2}):(\d{2})(?!\d)/.exec(raw);
  if (hm) {
    const hh = Number(hm[1]);
    const mm = Number(hm[2]);
    if (hh > 23 || mm > 59) return null;
    const base = new Date(anchorMs || NOW);
    let t = new Date(base.getFullYear(), base.getMonth(), base.getDate(), hh, mm, 0, 0).getTime();
    if (t < (anchorMs || NOW) - MIN) t += 86_400_000;
    return t;
  }

  if (dt) {
    const parsed = Date.parse(`${dt[1]}-${dt[2]}-${dt[3]}`);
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

function readRoleActivityMs(projectRoot, role, stageDirArg = null, position = null) {
  let max = 0;
  const bump = (m) => { if (m > max) max = m; };
  const pos = position
    || memberPos(roster.members.find((m) => m.role === role || m.name === role))
    || role;
  const coordDir = join(projectRoot, 'work', 'coordination');
  if (existsSync(coordDir)) {
    const pat = pos === 'leader' ? /-(?:reply|query)\.md$/ : /-(?:request|response|notify)\.md$/;
    try {
      for (const ent of readdirSync(coordDir, { withFileTypes: true })) {
        if (ent.isFile() && pat.test(ent.name)) bump(latestMtimeMs(join(coordDir, ent.name), 0));
      }
    } catch { /* 忽略 */ }
  }
  const stageDir = stageDirArg ?? resolveActiveStageDir(projectRoot);
  if (pos === 'supervisor' && stageDir) {
    // 085 S4（D6）：按职位识别，读该成员自己的执行/提交文件（supervisor2 → *-supervisor2.md）。
    const { execFile, subFile } = supervisorStageFiles(role);
    bump(latestMtimeMs(join(stageDir, execFile), 0));
    bump(latestMtimeMs(join(stageDir, subFile), 0));
    bump(latestMtimeMs(join(stageDir, 'evidence'), 2));
  } else if (pos === 'verifier') {
    bump(latestMtimeMs(join(projectRoot, 'work', 'verification'), 1));
  } else if (pos === 'leader') {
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

// ---------- I-235：契约结案与多 supervisor 归属判定（真身已下沉 roster.mjs，此处原样再导出保持向后兼容） ----------
export { isContractClosed, isContractAssignedToSupervisor };

/**
 * I-295：检查某席位信箱（queue / delivered / dead）是否存在本阶段的 stage_dispatch 派单信。
 * 没派过本阶段绝不发「待开工契约对账提醒」，避免合同起草未派工时误催。
 */
export function hasStageDispatchMail(projectRoot, memberName, stageSlug) {
  if (!projectRoot || !memberName || !stageSlug) return false;
  const numMatch = /^(\d+)/.exec(String(stageSlug));
  const stageNum = numMatch ? numMatch[1].replace(/^0+/, '') || '0' : null;
  const stageTagRe = stageNum !== null ? new RegExp(`\\[STAGE\\s+0*${stageNum}\\]`, 'i') : null;
  const mailBase = join(projectRoot, 'work', 'mail', memberName);
  for (const box of ['queue', 'delivered', 'dead']) {
    const dir = join(mailBase, box);
    if (!existsSync(dir)) continue;
    let files;
    try {
      files = readdirSync(dir);
    } catch {
      continue;
    }
    for (const file of files) {
      if (!file.endsWith('.json')) continue;
      try {
        const msg = JSON.parse(readFileSync(join(dir, file), 'utf8'));
        if (!msg || msg.type !== 'stage_dispatch') continue;
        if (stageNum !== null && msg.stage != null) {
          const msgNum = String(msg.stage).replace(/^0+/, '') || '0';
          if (msgNum === stageNum) return true;
        }
        const text = `${typeof msg.signed === 'string' ? msg.signed : ''}\n${typeof msg.body === 'string' ? msg.body : ''}`;
        if (stageTagRe && stageTagRe.test(text)) return true;
        if (text.includes(`work/stages/${stageSlug}/`) || text.includes(`/${stageSlug}/contract.md`)) return true;
      } catch {
        /* 损坏信件忽略 */
      }
    }
  }
  return false;
}

function reconcileIdleMailbox(projectRoot, o, st, L2, lastActivityMs) {
  const graceMs = Math.min(5, Math.max(1, L2.params.suspiciousMin)) * MIN;
  const pos = memberPos(o);
  if (pos === 'leader') {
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
      const conPath = join(stageDir, 'contract.md');
      if (existsSync(conPath)) {
        const conMtime = Math.trunc(statSync(conPath).mtimeMs);
        const slug = basename(stageDir);
        let picked = null;
        // 单 supervisor 主通道优先：submission.md 的判定与文案保持逐字不变。
        const subPath = join(stageDir, 'submission.md');
        if (isEditedStageDoc(subPath)) {
          const subMtime = Math.trunc(statSync(subPath).mtimeMs);
          if (subMtime > conMtime && NOW - subMtime >= graceMs && lastActivityMs < subMtime && st.reconciledSub !== subMtime) {
            picked = { file: 'submission.md', mtime: subMtime };
          }
        }
        // 085 S4（D6）：多 supervisor 并行交付——任意 submission-*.md 新于 contract.md 也须对账。
        if (!picked) {
          try {
            const extras = readdirSync(stageDir)
              .filter((f) => /^submission-.+\.md$/.test(f))
              .sort();
            for (const file of extras) {
              const fp = join(stageDir, file);
              if (!isEditedStageDoc(fp)) continue;
              const mtime = Math.trunc(statSync(fp).mtimeMs);
              if (mtime <= conMtime || NOW - mtime < graceMs || lastActivityMs >= mtime) continue;
              if ((st.reconciledSubByFile ?? {})[file] === mtime) continue;
              picked = { file, mtime };
              break;
            }
          } catch { /* 目录读取失败不影响单 supervisor 通道 */ }
        }
        if (picked) {
          if (picked.file === 'submission.md') {
            st.reconciledSub = picked.mtime;
          } else {
            st.reconciledSubByFile ??= {};
            st.reconciledSubByFile[picked.file] = picked.mtime;
          }
          ev(L2, 'leader 待验收提交对账提醒', `${slug}/${picked.file} 新于 contract.md 且 leader 空闲——自动补发提醒`);
          sendTyped('leader', ['--type', 'watchdog_alert', '--code', 'reconcile', '--role', 'leader', '--metric', `${slug} ${picked.file} 待验收`]);
        }
      }
    }
  } else if (pos === 'supervisor') {
    const stageDir = resolveActiveStageDir(projectRoot);
    if (stageDir) {
      const conPath = join(stageDir, 'contract.md');
      const { execFile } = supervisorStageFiles(o.role);
      const exePath = join(stageDir, execFile);
      // I-235：阶段已结案（含验收结论定稿）或本合同未分配给本席（单轨多 supervisor）⇒ 不发待开工对账。
      const supervisorNames = (roster?.members ?? [])
        .filter((m) => memberPos(m) === 'supervisor')
        .map((m) => m.name ?? m.role)
        .filter(Boolean);
      const slug = basename(stageDir);
      if (isEditedStageDoc(conPath) && !isEditedStageDoc(exePath)
        && !isContractClosed(conPath)
        && isContractAssignedToSupervisor(conPath, o.role, supervisorNames)
        && hasStageDispatchMail(projectRoot, o.role, slug)) {
        const conMtime = Math.trunc(statSync(conPath).mtimeMs);
        if (NOW - conMtime >= graceMs && lastActivityMs < conMtime) {
          st.reconciledContractByRole ??= {};
          const already = o.role === 'supervisor'
            ? st.reconciledContract === conMtime
            : st.reconciledContractByRole[o.role] === conMtime;
          if (!already) {
            if (o.role === 'supervisor') st.reconciledContract = conMtime;
            st.reconciledContractByRole[o.role] = conMtime;
            ev(L2, `${o.role} 待开工契约对账提醒`, `${slug}/contract.md 已立项但 ${execFile} 仍未初始化且 ${o.role} 空闲——自动补发提醒`);
            sendTyped(o.role, ['--type', 'watchdog_alert', '--code', 'reconcile', '--role', o.role, '--metric', `${slug} contract.md 待接单`]);
          }
        }
      }
    }
  }
}

// ---------- 主逻辑 ----------
// 模块导入态（IS_WATCHDOG_CLI=false）绝不进入 tick：零 assertNotInSubcli / 零账本读写 / 零 process.exit。
if (IS_WATCHDOG_CLI) {
L = loadLedger();
L.machine.members ??= {};
readHealthProbeEvents(L);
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
  takeoverRotating(o, st, L, rotateSettings, members);
}

function tryHeal(o, L2) {
  const st = (L2.machine.members[o.role] ??= { st: 'normal', inquiryAt: null, inquiryStatusMs: null });
  if ((st.healFailures || 0) >= MAX_HEAL_FAILURES && st.st === 'down') {
    return false;
  }
  // B3-06：发起自愈前先原子落盘 healCount 意图计数，防中途被杀丢计数
  st.healCount = (st.healCount || 0) + 1;
  try { saveLedger(L2); } catch { /* 落盘失败不阻断自愈 */ }
  const res = healMember(o, {
    root,
    members,
    seatEnvs: roster.seatEnvs,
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
    if (memberPos(o) !== 'leader') {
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
      sendTyped(memberPos(o) === 'leader' ? 'human' : 'leader', ['--type', 'watchdog_alert', '--code', 'broken', '--role', o.role]);
    }
    return false;
  }
  if (res.reason === 'survivor') {
    if (st.st !== 'survivor') {
      st.st = 'survivor';
      ev(L2, `${o.role} 终端死但原生进程幸存`, res.detail);
      sendTyped(memberPos(o) === 'leader' ? 'human' : 'leader', ['--type', 'watchdog_alert', '--code', 'survivor', '--role', o.role]);
    }
    return false;
  }
  st.healFailures = (st.healFailures || 0) + 1;
  if (st.st !== 'down') {
    st.st = 'down';
    sendTyped(memberPos(o) === 'leader' ? 'human' : 'leader', ['--type', 'watchdog_alert', '--code', 'down', '--role', o.role]);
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

  // —— A6（I-114）：live agy 席每轮以前台进程 /proc/<pid>/environ 的 HOME 校准 codinghub.agy_home 标签
  //（重生/复活的无实例脚本重建以此标签为准，指针/进程死亡前后均可用）；environ 不可读不动标签。
  if (o.engine === 'agy' && g.fgPid) {
    const envHome = readProcEnvVar(g.fgPid, 'HOME', PROC_ROOT);
    const cur = (g.labels ?? {})['codinghub.agy_home'] ?? null;
    if (envHome && envHome !== cur) {
      const r = hc(['label', o.hcTerm, `codinghub.agy_home=${envHome}`], 15_000);
      if (r.status === 0) {
        g.labels = { ...(g.labels ?? {}), 'codinghub.agy_home': envHome };
        ev(L, `${o.role} agy_home 标签校准`, `${cur ?? '（无）'} → ${envHome}（前台进程 environ HOME）`);
      }
    }
  }

  // —— S7-2：live claude 席读 /proc/<pid>/environ，缺 CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION=false 时
  // 记一次 ghost_suggestion_on（每进程一次：st.ghostSuggestionPid 锚 pid；pid 变化重新记账）。
  if (o.engine === 'claude' && g.fgPid) {
    const pid = Number(g.fgPid);
    if (Number.isInteger(pid) && pid > 0 && readProcEnvVar(pid, 'HOME', PROC_ROOT)) {
      const off = readProcEnvVar(pid, 'CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION', PROC_ROOT);
      if (off !== 'false' && st.ghostSuggestionPid !== pid) {
        st.ghostSuggestionPid = pid;
        ev(L, `${o.role} ghost_suggestion_on`, `pid=${pid} 前台 claude 缺 CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION=false（提示建议未关闭；rotate/revive 拉起已自动关闭，此为面板/手工拉起路径）`);
      }
    }
  }

  // —— S3 新生联动：rotating/rotating_blocked 席不进常规状态机（接管/停手分支已前置处理） ——
  const lifeLabel = (g.labels ?? {})[LIFECYCLE_LABEL] ?? null;
  if (lifeLabel === 'rotating' || lifeLabel === 'rotating_blocked') continue;

  // —— 142 C-S3（I-339）：`?` 原生会话编号回填（严格唯一命中才写两张表；异常绝不阻断 tick） ——
  try {
    tryBackfillNativeId({
      root,
      member: o,
      live: g,
      rosterSeatEnvs: roster.seatEnvs,
      roster,
      procRoot: PROC_ROOT,
      onLog: (n, d) => ev(L, n, d),
      ledger: L,
    });
  } catch (e) {
    ev(L, `${o.role} 会话编号回填异常`, String(e?.message ?? e).slice(0, 200));
  }

  // —— S3 恢复正常态：解除阻塞告警 + 遗留 .inbox/ 队列自动补发（D-014：watchdog 补发任何遗留队列） ——
  if (st.rotateBlocked === true) {
    st.rotateBlocked = false;
    ev(L, `${o.role} 会话新生阻塞告警解除`, 'lifecycle 标签已清，恢复正常监控');
  }
  {
    // 079 S7：每轮迁移 + 唤醒（flushInboxQueue 兼容包装；信入邮局交投递员，零直投）
    const f = flushInboxQueue(root, o.role, o.hcTerm, { onLog: () => {} });
    if (f.flushed > 0 || f.corrupt > 0 || f.failed > 0) {
      ev(L, `${o.role} 旧信箱迁移入邮局`, `迁移 ${f.flushed} 封入 work/mail/${o.role}/queue${f.corrupt ? `，坏信留置 ${f.corrupt}` : ''}，已唤醒投递员`);
    }
  }

  // —— 084 D4（I-158 查）：半死屏幕识别 —— live 席读屏尾部匹配 halfDeadRules（codex 断连 / agy 额度耗尽等）。
  // 仅配置了非空规则的引擎才读屏（其余零额外开销）；读屏失败/超时按既有语义忽略，不阻塞 tick。
  // 同一命中（规则原文 + 屏尾哈希）只告警一次；屏幕不再命中即清除并记解除。绝不重启、绝不发键、不自动处置。
  // 本块位于 rotating 跳过之后、IS_S_MODE 跳过之前，S/M 模式均生效；读屏缓存供 draft_stuck 同 tick 复用。
  let screenCache = null;
  const readScreenOnce = () => {
    if (screenCache) return screenCache;
    const rd = hc(['read', '--json', o.hcTerm], 10_000);
    if (rd.status !== 0) {
      screenCache = { ok: false, text: '' };
      return screenCache;
    }
    let plain = rd.out;
    try {
      const j = JSON.parse(rd.out);
      if (j && typeof j.text === 'string') plain = j.text;
    } catch { /* 兼容非 --json 纯文本输出 */ }
    screenCache = { ok: true, text: plain };
    return screenCache;
  };
  const halfDeadRules = getHalfDeadRules(o.engine);
  if (halfDeadRules.patterns.length > 0) {
    const scr = readScreenOnce();
    if (scr.ok) {
      let hit = null;
      try { hit = matchHalfDeadScreen(o.engine, scr.text); } catch { hit = null; }
      if (hit?.matched) {
        const key = `${hit.pattern}|${hit.tailHash}`;
        if (st.halfDeadKey !== key) {
          st.halfDeadKey = key;
          st.halfDeadSummary = hit.line || hit.pattern;
          ev(L, `${o.role} 半死屏幕：${st.halfDeadSummary}`, `引擎 ${o.engine} 命中规则「${hit.pattern}」（屏尾摘要 ${hit.tailHash}）；不自动处置：未重启、未发键`);
          // protocol.mjs 的 watchdog_alert --code 为白名单，未含 half_dead；blocked 是允许值且支持 --metric 摘要。
          sendTyped(memberPos(o) === 'leader' ? 'human' : 'leader', [
            '--type', 'watchdog_alert', '--code', 'blocked', '--role', o.role, '--metric', st.halfDeadSummary.slice(0, 48),
          ]);
        }
      } else if (st.halfDeadKey != null) {
        st.halfDeadKey = null;
        st.halfDeadSummary = null;
        ev(L, `${o.role} 半死屏幕告警解除`, '屏面已恢复正常');
      }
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
        sendTyped(memberPos(o) === 'leader' ? 'human' : 'leader', [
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
      termPid: g.pid,
      fgArgv: g.fgArgv,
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
      sendTyped(memberPos(o) === 'leader' ? 'human' : 'leader', [
        '--type', 'watchdog_alert', '--code', 'blocked', '--role', o.role, '--metric', msg.slice(0, 48) || 'blocked',
      ]);
    }
    // I-118：敲门复审收口不因 herdr blocked 中断——到期仍未刷新 → 恰一次告警（敲门信因 blocked 留局时
    // 原因含 hold:blocked）；刷新 → 复审通过清零。
    settleIdlePokeReview(o, st, L);
    continue;
  }
  if (S.state !== null && S.state !== 'blocked') {
    if (st.bl === true) ev(L, `${o.role} blocked 告警解除`, `当前状态=${S.state}`);
    st.bl = false;
    st.trustTried = false;
  }
  // —— S7-2 draft_stuck（D4）：herdr 非 working/blocked 态读屏识别输入框草稿（纯文本安全回退口径），
  // 同一草稿连续 10 轮不变 → 恰告警一次（draft_stuck）；草稿变化/消失即复位，新一段重新计数。
  if (S.state !== 'working' && S.state !== 'blocked') {
    try {
      const scr = readScreenOnce(); // 同 tick 复用半死屏幕检查的读屏结果，不重复多调一次 hc read
      const plain = scr.ok ? scr.text : '';
      const rec = recognizePlainDraft(o.engine, plain);
      if (rec && rec.draftText) {
        const txt = rec.draftText;
        if (st.draftStuckText === txt) st.draftStuckRounds = (st.draftStuckRounds || 0) + 1;
        else { st.draftStuckText = txt; st.draftStuckRounds = 1; st.draftStuckAlerted = false; }
        if (st.draftStuckRounds >= DRAFT_STUCK_ROUNDS && st.draftStuckAlerted !== true) {
          st.draftStuckAlerted = true;
          ev(L, `${o.role} draft_stuck（草稿停滞告警）`, `同一草稿连续 ${st.draftStuckRounds} 轮未变（${Array.from(txt).length} 字符）——疑似未发送，请核实输入框`);
          sendTyped(memberPos(o) === 'leader' ? 'human' : 'leader', [
            '--type', 'watchdog_alert', '--code', 'false_idle', '--role', o.role, '--metric', `draft_stuck×${st.draftStuckRounds}`,
          ]);
        }
      } else if (st.draftStuckText) {
        st.draftStuckText = null; st.draftStuckRounds = 0; st.draftStuckAlerted = false;
      }
    } catch { /* 读屏失败不阻塞状态机 */ }
  }


  // S 模式：仅负责崩溃自愈、RSS 过载告警、blocked 权限/信任框处理（告警经账本直达门户横幅），跳过多角色催办与盘面对账
  if (IS_S_MODE) continue;

  const sf = readRoleStatusFile(root, o.role);
  const roleWorkMs = readRoleActivityMs(root, o.role, null, memberPos(o));
  const lastActivityMs = Math.max(sf.mtimeMs || 0, roleWorkMs || 0);
  const inWaitWindow = sf.waitingUntilMs != null && NOW < sf.waitingUntilMs;

  const hcWorkingMs = S.state === 'working' && S.statusMs ? NOW - S.statusMs : null;
  const effectiveWorkingMs = hcWorkingMs === null ? null : Math.max(0, NOW - Math.max(S.statusMs || 0, lastActivityMs));
  // 阶段 105 S2：仅 working 态才探真忙闲（其他状态零额外开销）；真 idle_watching 不触发 120min 质询。
  const effState = S.state === 'working'
    ? await resolveEffectiveStateForWatchdog(root, o, S.state, g)
    : S.state;
  const isIdleWatching = S.state === 'working' && effState === 'idle_watching';
  const suspiciousWorking = effectiveWorkingMs !== null && effectiveWorkingMs > L.params.workingTimeoutMin * MIN && !inWaitWindow && !isIdleWatching;

  if (S.state === 'working') {
    if (st.falseIdleMtimeMs != null) st.falseIdleMtimeMs = null;
    // I-118：herdr 转 working 清除假闲置敲门复审状态（working 分支照旧，不另记事件）
    st.idlePokeAt = null; st.idlePokeActivityMs = null; st.idlePokeLetterId = null; st.idlePokeAlerted = false;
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
    const responded = S.statusMs !== st.inquiryStatusMs || (S.state !== null && S.state !== 'working') || activityAdvanced || isIdleWatching;
    if (responded) {
      st.st = 'normal'; st.inquiryAt = null;
      ev(L, `${o.role} 问询后有活动`, isIdleWatching
        ? '有效状态 idle_watching：守望在岗且无在跑子任务——视为已恢复'
        : (activityAdvanced ? '心跳/交付文件已刷新' : ''));
    } else {
      if (NOW - st.inquiryAt > L.params.inquiryWindowMin * MIN) {
        st.st = 'stuck';
        ev(L, `${o.role} 判定卡死/死循环`, `问询 ${L.params.inquiryWindowMin}min 窗口内零活动（质询排队消息未被消化）`);
        sendTyped(memberPos(o) === 'leader' ? 'human' : 'leader', ['--type', 'watchdog_alert', '--code', 'stuck', '--role', o.role]);
      }
      continue;
    }
  }
  if (st.st === 'stuck') {
    const activityAdvanced = lastActivityMs > (st.inquiryActivityMs ?? st.inquiryAt ?? 0);
    if (S.statusMs !== st.inquiryStatusMs || (S.state !== null && S.state !== 'working') || activityAdvanced || isIdleWatching) {
      st.st = 'normal'; st.inquiryAt = null;
      ev(L, `${o.role} 卡死后恢复活动`, isIdleWatching
        ? '有效状态 idle_watching：守望在岗且无在跑子任务——视为已恢复'
        : '');
    } else {
      continue;
    }
  }

  if (S.state === 'working') continue;

  // —— I-005 / I-019：终端空闲/无任务态，交叉校验心跳文件状态、waiting_until 窗口与交付文件 mtime + 盘面对账 ——
  if (S.state === null || S.state === 'idle' || S.state === 'done') {
    const staleMs = sf.exists ? Math.max(0, NOW - lastActivityMs) : 0;
    const waitDefaultMin = L.params.waitDefaultMin ?? DEF.waitDefaultMin;
    const waitMtimeAgeMs = sf.exists ? Math.max(0, NOW - (sf.mtimeMs || 0)) : 0;
    const isDefaultWait = sf.waiting && sf.waitingUntilMs == null;
    const inDefaultWaitWindow = isDefaultWait && waitMtimeAgeMs < waitDefaultMin * MIN;
    const waitExpired = sf.waiting && (
      (sf.waitingUntilMs != null && NOW >= sf.waitingUntilMs && sf.mtimeMs < sf.waitingUntilMs) ||
      (isDefaultWait && waitMtimeAgeMs >= waitDefaultMin * MIN)
    );
    const effectiveBusy = sf.busy || waitExpired;
    const triggerIdleReview = isDefaultWait
      ? (waitExpired && staleMs >= waitDefaultMin * MIN)
      : (effectiveBusy && !inWaitWindow && staleMs > L.params.suspiciousMin * MIN);
    if (sf.exists && triggerIdleReview) {
      // —— I-118（079 S7 第 7 条）假闲置敲门复审：herdr 状态为主、心跳作复审凭据，不再直接告警 leader。
      // 触发（与现行相同 + 非重生中 + 非暂停）；同一段沉寂（以触发时 lastActivityMs 为键）只敲一次
      // watchdog_inquiry（入邮局 system 信），窗口（inquiryWindowMin，默认 10min）内心跳/交付刷新 →
      // 复审通过清零；到期未刷新才发 false_idle（leader 本人发 human），原因附敲门信状态（已投/留局 holdReason）；
      // 告警后同沉寂不再敲不再告警；working 分支清除复审；刷新后新一段沉寂重新走敲门 → 复审。
      const rotNow = (() => { try { return isRoleRotating(root, o.role, g.labels ?? {}); } catch { return 'rotating_blocked'; } })();
      const pausedNow = isMemberPaused(root, o);
      const ageMin = Math.round((isDefaultWait ? waitMtimeAgeMs : staleMs) / MIN);
      const thresholdMin = isDefaultWait ? waitDefaultMin : L.params.suspiciousMin;
      const shown = (sf.label || sf.firstLine).slice(0, 40);
      if (st.idlePokeAt == null) {
        if (!rotNow && !pausedNow) {
          const letterId = sendTyped(o.role, ['--type', 'watchdog_inquiry', '--role', o.role]);
          st.idlePokeAt = NOW;
          st.idlePokeActivityMs = lastActivityMs;
          st.idlePokeLetterId = letterId ?? null;
          st.idlePokeAlerted = false;
          ev(L, `${o.role} 疑似假闲置→敲门复审`, `终端=${S.state ?? 'null'}，心跳「${shown}」已 ${ageMin}min 无活动（阈值 ${thresholdMin}min）——已投 watchdog_inquiry 敲门信，${L.params.inquiryWindowMin}min 内刷新即复审通过`);
        }
      } else if (lastActivityMs > st.idlePokeActivityMs) {
        st.idlePokeAt = null; st.idlePokeActivityMs = null; st.idlePokeLetterId = null; st.idlePokeAlerted = false;
        st.falseIdleMtimeMs = null;
        ev(L, `${o.role} 假闲置复审通过`, `敲门后心跳/交付已刷新（lastActivity 推进），视为在场`);
      } else {
        // 到期未刷新 → 恰一次告警（与 blocked 分支共用收口助手，原因含敲门信状态）
        settleIdlePokeReview(o, st, L);
      }
    } else if (st.idlePokeAt != null && (lastActivityMs > (st.idlePokeActivityMs ?? 0))) {
      // 条件不再成立（含 waiting_until 进入窗口等）：若已有刷新同样按复审通过收口
      st.idlePokeAt = null; st.idlePokeActivityMs = null; st.idlePokeLetterId = null; st.idlePokeAlerted = false;
      st.falseIdleMtimeMs = null;
      ev(L, `${o.role} 假闲置复审通过`, `敲门后心跳/交付已刷新（lastActivity 推进），视为在场`);
    } else if (st.falseIdleMtimeMs != null) {
      // N2（C086）：旧账本升级路径——只有 falseIdleMtimeMs 机器标记、没有新版 idlePoke 复审状态；
      // 一旦心跳新鲜/非忙条件不再成立，必须清零并记解除（否则 D2-4 与门户「疑似假闲置」横幅永久卡住）。
      st.falseIdleMtimeMs = null;
      ev(L, `${o.role} 假闲置告警解除`, '旧账本 falseIdleMtimeMs 已清：心跳/状态不再满足假闲置条件');
    }
    if (!inWaitWindow && !inDefaultWaitWindow) {
      reconcileIdleMailbox(root, o, st, L, lastActivityMs);
    }
  }
}
// 092 S3 / AT4：已送达未读超时提醒（默认 30 分钟；同一未读窗口只提醒一次）。异常绝不阻断 tick。
try {
  checkUnreadMailAlerts(root, roster, (L.machine.members ??= {}), {
    now: NOW,
    env: process.env,
    sendTyped,
    ev,
    L,
  });
} catch (e) {
  ev(L, '未读信超时提醒异常', String(e?.message ?? e).slice(0, 200));
}
// ---------- 085 S3（D3 / AT6）：subcli 每日自动清理（持久化节流 + 账本事件，异常绝不阻断 tick） ----------
} // end IS_WATCHDOG_CLI tick body

/** 目录存在且为目录（jobs 被破坏成普通文件时不做清理，也不刷异常噪声）。 */
function isDirPath(p) {
  try { return statSync(p).isDirectory(); } catch { return false; }
}

/**
 * 每日一次 subcli 清理：存在 `<root>/work/subcli/jobs` 目录，且 NOW 距上次清理（L.machine.subcliGcAt）
 * 已满窗口才跑。成功与异常都会推进 subcliGcAt（防连续 tick 反复刷错），异常只写账本事件、绝不抛出。
 * 导出 + deps 注入（gcProject / intervalMs）便于单测直测异常分支；
 * WATCHDOG_SUBCLI_GC_INJECT_ERROR 仅供回归模拟 gcProject 抛错（AT6-4）。
 */
export function runDailySubcliGc(projectRoot, L2, rosterArg, nowMs, deps = {}) {
  const rawNow = Number(nowMs);
  const tickNow = Number.isFinite(rawNow) ? rawNow : Date.now();
  const injectedInterval = Number(deps?.intervalMs);
  const intervalMs = Number.isFinite(injectedInterval) && injectedInterval > 0
    ? injectedInterval
    : SUBCLI_GC_INTERVAL_MS;
  const record = (name, detail) => {
    try { ev(L2, name, detail); } catch { /* 账本不可写不影响看门狗其余流程 */ }
  };
  const anchor = () => {
    try {
      if (!L2 || typeof L2 !== 'object') return;
      L2.machine ??= {};
      L2.machine.subcliGcAt = tickNow;
    } catch { /* 忽略：memory 结构异常不阻断 tick */ }
  };

  try {
    if (!isDirPath(join(projectRoot, 'work', 'subcli', 'jobs'))) {
      return { skipped: true, reason: 'no_jobs_dir' };
    }
    const lastAt = Number(L2?.machine?.subcliGcAt);
    const elapsed = tickNow - lastAt;
    if (Number.isFinite(lastAt) && lastAt > 0 && elapsed >= 0 && elapsed < intervalMs) {
      return { skipped: true, reason: 'throttled', lastAt, elapsedMs: elapsed };
    }
    const cfgDays = Number(rosterArg?.subcliConfig?.gcDays);
    const gcDays = Number.isInteger(cfgDays) && cfgDays > 0 ? cfgDays : 3;
    const injectedError = String(process.env.WATCHDOG_SUBCLI_GC_INJECT_ERROR ?? '').trim();
    const gc = typeof deps?.gcProject === 'function'
      ? deps.gcProject
      : (injectedError ? () => { throw new Error(injectedError); } : gcProject);
    const res = gc(projectRoot, { days: gcDays, force: false, nowMs: tickNow, timeoutMs: 15_000 });
    if (res && res.ok === false) {
      throw new Error(res.detail || res.reason || 'gcProject 失败');
    }
    const deleted = Array.isArray(res?.deletedJobs) ? res.deletedJobs.length : 0;
    const kept = Array.isArray(res?.protectedJobs) ? res.protectedJobs.length : 0;
    let detail = `删 ${deleted} 个、保护 ${kept} 个（窗口 ${gcDays} 天）`;
    if (res?.timedOut) detail += '；已达时间上限提前结束';
    if (Array.isArray(res?.errors) && res.errors.length > 0) detail += `；错误 ${res.errors.length} 项`;
    record('subcli 每日清理', detail);
    anchor();
    return { ran: true, days: gcDays, deleted, protected: kept, result: res };
  } catch (e) {
    record('subcli 每日清理异常', String(e?.message ?? e).slice(0, 200));
    anchor();
    return { ran: true, error: true, detail: String(e?.message ?? e) };
  }
}

if (IS_WATCHDOG_CLI) {
if (existsSync(join(root, 'work', 'subcli', 'jobs'))) {
  try {
    const { reaped } = reapSubcliJobs(root, { nowMs: NOW });
    if (Array.isArray(reaped) && reaped.length > 0) {
      ev(L, 'subcli 孤儿任务回收', `已收割 ${reaped.length} 项：${reaped.map((r) => `${r.job}(${r.reason || 'runner_died'})`).join(', ')}`);
    }
  } catch (e) {
    ev(L, 'subcli reap 异常', e?.message ?? String(e));
  }
}
// 085 S3（D3 / AT6）：每日一次 subcli 自动清理（紧随 reap 之后；异常与本 tick 其余检查/落盘完全隔离）。
try {
  runDailySubcliGc(root, L, roster, NOW);
} catch (e) {
  // runDailySubcliGc 自身不抛；此处仅末端兜底，仍保证 saveLedger 落盘。
  ev(L, 'subcli 每日清理异常', String(e?.message ?? e).slice(0, 200));
  L.machine.subcliGcAt = NOW;
}
saveLedger(L);
} // end IS_WATCHDOG_CLI subcli gc / ledger save
